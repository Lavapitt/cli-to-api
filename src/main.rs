use clap::{Parser, Subcommand};
use cli_to_api::config::Config;
use cli_to_api::limits::Guardrails;
use cli_to_api::provider::agy::{split_effort_suffix, AgyProvider, ModelCatalogEntry};
use cli_to_api::provider::CliProvider;
use cli_to_api::server::{build_router, AppState};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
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
    /// Emit a Hermes Agent YAML provider block built from live `agy models` output
    HermesConfig {
        /// Path to a TOML configuration file
        #[arg(short, long, env = "CLI_TO_API_CONFIG")]
        config: Option<PathBuf>,
        /// Path to the `agy` CLI binary
        #[arg(long, env = "CLI_TO_API_AGY_BINARY")]
        agy_binary: Option<String>,
        /// Override the OpenAI-compatible base URL (defaults to http://<host>:<port>/v1 from config)
        #[arg(long)]
        base_url: Option<String>,
        /// Environment variable name holding the Bearer API key
        #[arg(long, default_value = "CLI_TO_API_KEY")]
        key_env: String,
        /// Override the default model slug
        #[arg(long)]
        default_model: Option<String>,
        /// Context length declared in Hermes config
        #[arg(long, default_value_t = 128_000)]
        context_length: u64,
        /// Leading spaces added to every non-empty YAML line
        #[arg(long, default_value_t = 0)]
        indent: usize,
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
                let catalog = provider.list_model_catalog().await;
                if catalog.is_empty() {
                    println!("Models:   (none discovered; run 'agy models' to inspect)");
                } else {
                    let max_len = catalog.iter().map(|e| e.base.len()).max().unwrap_or(0);
                    println!("Models:");
                    for entry in &catalog {
                        let efforts = entry.sorted_efforts();
                        let effort_label = if efforts.is_empty() {
                            "none".to_string()
                        } else {
                            efforts.join(", ")
                        };
                        println!(
                            "  - {:width$} (efforts: {})",
                            entry.base,
                            effort_label,
                            width = max_len
                        );
                    }
                }
                Ok(())
            } else {
                Err("agy health check failed".to_string())
            }
        }
        Commands::HermesConfig {
            config,
            agy_binary,
            base_url,
            key_env,
            default_model,
            context_length,
            indent,
        } => {
            let mut cfg = Config::load(config.as_deref()).map_err(|e| e.to_string())?;
            if let Some(bin) = agy_binary {
                cfg.agy.binary = bin;
            }
            let provider = AgyProvider::new(
                &cfg.agy,
                cfg.limits.request_timeout_secs,
                cfg.limits.max_output_bytes,
            );
            let catalog = provider.list_model_catalog().await;
            if catalog.is_empty() {
                return Err(
                    "no models discovered from agy; sign in with `agy login` and retry".to_string(),
                );
            }

            let resolved_base_url = base_url.unwrap_or_else(|| {
                let host = match cfg.server.host.as_str() {
                    "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
                    other => other,
                };
                format!("http://{host}:{}/v1", cfg.server.port)
            });

            let resolved_default = default_model
                .or(cfg.agy.default_model)
                .map(|m| split_effort_suffix(m.trim()).0.to_string())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| catalog[0].base.clone());

            print!(
                "{}",
                render_hermes_config_yaml(
                    &resolved_base_url,
                    &key_env,
                    &resolved_default,
                    context_length,
                    &catalog,
                    indent,
                )
            );
            Ok(())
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

            if cfg.agy.session_cache_enabled
                && cfg.agy.session_cache_persist
                && cfg.agy.session_cache_path.is_none()
            {
                cfg.agy.session_cache_path =
                    cli_to_api::config::default_session_cache_path()
                        .map(|p| p.to_string_lossy().into_owned());
            }

            let addr: SocketAddr = format!("{}:{}", cfg.server.host, cfg.server.port)
                .parse()
                .map_err(|e| format!("invalid bind address: {e}"))?;

            let guardrails = Arc::new(Guardrails::new(&cfg.limits));
            let provider: Arc<dyn CliProvider> = Arc::new(AgyProvider::new(
                &cfg.agy,
                cfg.limits.request_timeout_secs,
                cfg.limits.max_output_bytes,
            ));

            let max_warm_workers = cfg.agy.max_warm_workers;
            let state = Arc::new(AppState::from_config(cfg, guardrails, provider));

            info!(
                host = %state.config.server.host,
                port = state.config.server.port,
                max_concurrent = state.config.limits.max_concurrent,
                rpm = state.config.limits.requests_per_minute,
                rph = state.config.limits.requests_per_hour,
                rpd = state.config.limits.requests_per_day,
                timeout_secs = state.config.limits.request_timeout_secs,
                auth_enabled = state.config.server.api_key.is_some(),
                session_cache_enabled = state.session_cache.is_some(),
                session_cache_path = ?state.config.agy.session_cache_path,
                max_warm_workers,
                "starting cli-to-api"
            );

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

fn render_hermes_config_yaml(
    base_url: &str,
    key_env: &str,
    default_model: &str,
    context_length: u64,
    catalog: &[ModelCatalogEntry],
    indent: usize,
) -> String {
    let pad = " ".repeat(indent);
    let mut lines = vec![
        "model:".to_string(),
        format!("  default: {default_model}"),
        "  provider: custom:cli-to-api".to_string(),
        format!("  base_url: {base_url}"),
        String::new(),
        "custom_providers:".to_string(),
        "  - name: cli-to-api".to_string(),
        format!("    base_url: {base_url}"),
        format!("    key_env: {key_env}"),
        "    api_mode: chat_completions".to_string(),
        format!("    model: {default_model}"),
        format!("    context_length: {context_length}"),
        "    models:".to_string(),
    ];

    for entry in catalog {
        let efforts = entry.sorted_efforts();
        let list = if efforts.is_empty() {
            "none".to_string()
        } else {
            efforts.join(", ")
        };
        lines.push(format!("      {}:", entry.base));
        lines.push(format!("        reasoning_efforts: [{list}]"));
    }

    let mut out = String::new();
    for line in lines {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&pad);
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_hermes_yaml_with_sorted_efforts_and_indent() {
        let catalog = vec![
            ModelCatalogEntry {
                base: "gemini-4-neon".to_string(),
                supported_efforts: vec![
                    "high".to_string(),
                    "xhigh".to_string(),
                    "medium".to_string(),
                    "low".to_string(),
                ],
            },
            ModelCatalogEntry {
                base: "gemini-pro-orchestrator".to_string(),
                supported_efforts: vec![],
            },
        ];

        let yaml = render_hermes_config_yaml(
            "http://127.0.0.1:8080/v1",
            "CLI_TO_API_KEY",
            "gemini-4-neon",
            128_000,
            &catalog,
            3,
        );
        assert!(yaml.contains("   model:\n"));
        assert!(yaml.contains("     default: gemini-4-neon\n"));
        assert!(yaml.contains("         gemini-4-neon:\n"));
        assert!(yaml.contains("           reasoning_efforts: [low, medium, high, xhigh]\n"));
        assert!(yaml.contains("         gemini-pro-orchestrator:\n"));
        assert!(yaml.contains("           reasoning_efforts: [none]\n"));
    }
}
