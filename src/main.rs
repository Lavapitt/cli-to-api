use clap::{Parser, Subcommand};
use cli_to_api::config::Config;
use cli_to_api::limits::Guardrails;
use cli_to_api::provider::agy::AgyProvider;
use cli_to_api::provider::CliProvider;
use cli_to_api::server::{build_router, AppState};
use cli_to_api::session_cache::SessionCache;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

#[derive(Debug, Parser)]
#[command(
    name = "cli-to-api",
    version,
    about = "Cross-platform OpenAI-compatible HTTP wrapper for the Antigravity CLI (agy)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start the OpenAI-compatible HTTP server
    Serve {
        /// Path to a TOML configuration file
        #[arg(short, long, env = "CLI_TO_API_CONFIG")]
        config: Option<PathBuf>,
        /// Host address to bind (defaults to 127.0.0.1)
        #[arg(long, env = "CLI_TO_API_HOST")]
        host: Option<String>,
        /// Port to bind (defaults to 8080)
        #[arg(short, long, env = "CLI_TO_API_PORT")]
        port: Option<u16>,
        /// Explicitly allow binding to a non-localhost address (requires --api-key)
        #[arg(long)]
        allow_non_localhost: bool,
        /// Optional Bearer API key required on /v1/* routes
        #[arg(long, env = "CLI_TO_API_API_KEY")]
        api_key: Option<String>,
        /// Path to the `agy` CLI binary
        #[arg(long, env = "CLI_TO_API_AGY_BINARY")]
        agy_binary: Option<String>,
        /// Default model slug passed to `agy --model`
        #[arg(long, env = "CLI_TO_API_DEFAULT_MODEL")]
        default_model: Option<String>,
    },
    /// Write a starter cli-to-api.toml configuration file
    Init {
        /// Output path for the config file
        #[arg(short, long, default_value = "cli-to-api.toml")]
        output: PathBuf,
        /// Overwrite an existing file
        #[arg(short, long)]
        force: bool,
    },
    /// Check that the configured `agy` CLI is installed and authenticated
    Check {
        /// Path to a TOML configuration file
        #[arg(short, long, env = "CLI_TO_API_CONFIG")]
        config: Option<PathBuf>,
        /// Path to the `agy` CLI binary
        #[arg(long, env = "CLI_TO_API_AGY_BINARY")]
        agy_binary: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let exit_code = match run(cli).await {
        Ok(()) => 0,
        Err(msg) => {
            error!("{msg}");
            eprintln!("error: {msg}");
            1
        }
    };
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Commands::Init { output, force } => {
            if output.exists() && !force {
                return Err(format!(
                    "{} already exists (pass --force to overwrite)",
                    output.display()
                ));
            }
            std::fs::write(&output, Config::default_toml_template())
                .map_err(|e| format!("failed to write {}: {e}", output.display()))?;
            println!("Wrote default config to {}", output.display());
            Ok(())
        }
        Commands::Check { config, agy_binary } => {
            let mut cfg = Config::load(config.as_deref()).map_err(|e| e.to_string())?;
            if let Some(bin) = agy_binary {
                cfg.agy.binary = bin;
            }
            let provider = AgyProvider::new(
                &cfg.agy,
                cfg.limits.request_timeout_secs,
                cfg.limits.max_output_bytes,
            );
            let health = provider.check().await;
            println!("Provider: {}", health.provider);
            println!("Binary:   {}", health.binary);
            if let Some(v) = &health.version {
                println!("Version:  {v}");
            }
            if let Some(auth) = health.authenticated {
                println!("Auth:     {}", if auth { "ok" } else { "not signed in" });
            }
            if let Some(details) = &health.details {
                println!("Details:  {details}");
            }
            if health.ok {
                let models = provider.list_models().await;
                println!("Models:   {}", models.join(", "));
                Ok(())
            } else {
                Err("agy health check failed".to_string())
            }
        }
        Commands::Serve {
            config,
            host,
            port,
            allow_non_localhost,
            api_key,
            agy_binary,
            default_model,
        } => {
            let mut cfg = Config::load(config.as_deref()).map_err(|e| e.to_string())?;
            if let Some(h) = host {
                cfg.server.host = h;
            }
            if let Some(p) = port {
                cfg.server.port = p;
            }
            if allow_non_localhost {
                cfg.server.allow_non_localhost = true;
            }
            if let Some(k) = api_key {
                cfg.server.api_key = Some(k);
            }
            if let Some(b) = agy_binary {
                cfg.agy.binary = b;
            }
            if let Some(m) = default_model {
                cfg.agy.default_model = Some(m);
            }

            cfg.validate().map_err(|e| e.to_string())?;

            let addr: SocketAddr = format!("{}:{}", cfg.server.host, cfg.server.port)
                .parse()
                .map_err(|e| format!("invalid bind address: {e}"))?;

            let guardrails = Arc::new(Guardrails::new(&cfg.limits));
            let provider: Arc<dyn CliProvider> = Arc::new(AgyProvider::new(
                &cfg.agy,
                cfg.limits.request_timeout_secs,
                cfg.limits.max_output_bytes,
            ));

            let session_cache = if cfg.agy.session_cache_enabled
                && cfg.agy.session_cache_max_entries > 0
                && cfg.agy.session_cache_ttl_secs > 0
            {
                Some(Arc::new(SessionCache::new(
                    cfg.agy.session_cache_max_entries,
                    Duration::from_secs(cfg.agy.session_cache_ttl_secs),
                )))
            } else {
                None
            };

            info!(
                host = %cfg.server.host,
                port = cfg.server.port,
                max_concurrent = cfg.limits.max_concurrent,
                rpm = cfg.limits.requests_per_minute,
                rph = cfg.limits.requests_per_hour,
                rpd = cfg.limits.requests_per_day,
                timeout_secs = cfg.limits.request_timeout_secs,
                auth_enabled = cfg.server.api_key.is_some(),
                session_cache_enabled = session_cache.is_some(),
                max_warm_workers = cfg.agy.max_warm_workers,
                "starting cli-to-api"
            );

            let state = Arc::new(AppState {
                config: cfg,
                guardrails,
                provider,
                session_cache,
            });
            let router = build_router(state);

            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|e| format!("failed to bind {addr}: {e}"))?;
            info!("listening on http://{addr}");

            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown_signal())
                .await
                .map_err(|e| format!("server error: {e}"))?;
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    info!("shutdown signal received, stopping server");
}
