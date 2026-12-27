# cli-to-api

A cross-platform, single-binary, OpenAI-compatible HTTP wrapper for the **Antigravity CLI (`agy`)**, designed for single-user local harnesses such as **Hermes Agent** with built-in software guardrails.

> **Responsible use & Terms of Service:** `cli-to-api` only invokes the official, documented `agy -p` headless CLI mode. It does **not** extract OAuth tokens, spoof headers, pool accounts, or rotate credentials. You are responsible for complying with your AI provider's Terms of Service. Keep this single-user and local.

## Features

- **Single self-contained binary** (`cli-to-api` on macOS/Linux, `cli-to-api.exe` on Windows) — zero runtime dependencies.
- **OpenAI-compatible API**:
  - `GET /health`
  - `GET /v1/models`
  - `POST /v1/chat/completions` (non-streaming, SSE streaming, `response_format: { type: "json_schema" }`, and `reasoning_effort`).
- **Hermes Agent tool-calling compatibility**: Translates OpenAI `tools`, `tool_choice`, assistant `tool_calls`, and `role: "tool"` messages into a single-turn compact JSON envelope (`prompt_tool_calling = true`, avoiding `agy --json-schema`'s extra validation turn) and returns standard `choices[0].message.tool_calls` (both streaming SSE and non-streaming). Set `prompt_tool_calling = false` to use legacy `--json-schema` enforcement.
- **Minimal token overhead & live prompt-cache preservation**: Runs `agy` inside a persistent isolated temporary directory (cleaned up on exit) with `--disable-slash-commands`, a static `--settings` file (`agentMode: ""`, `toolPermission: "strict"`, and explicit `permissions.deny` rules covering `read_file(*)`, `write_file(*)`, `read_url(*)`, `execute_url(*)`, `download_url(*)`, `command(*)`, and `mcp(*)`), a minimal `--agent chat-only` definition (`excludeDefaultComponents: true`, `tools: []`) when no `--json-schema` is active, and `.agents/plugins.json` excluding global installed plugins. Reports `usage.prompt_tokens_details.cached_tokens` and `usage.completion_tokens_details.reasoning_tokens` from `agy` usage telemetry.
- **Stdin prompt delivery (`--input-format stream-json`)**: Sends prompts as NDJSON over `stdin` instead of command-line arguments, avoiding OS `ARG_MAX` / Linux's 128 KiB `MAX_ARG_STRLEN` (`E2BIG`) ceiling on long conversations.
- **Prefix-matched session caching & warm workers**: Caches resolved `(model, effort, tools, schema, messages_prefix_hash) -> conversation_id` in memory (bounded LRU + TTL) and persists hash-only mappings to disk (no chat text stored) so chats resume the same `agy` conversation across restarts. Canonicalizes tool-call arguments before hashing, preserves live `conversation_id` across leading system-prompt updates via `[SYSTEM UPDATE]` deltas (`allow_system_prompt_drift = true`), and keeps a bounded pool of warm `agy --input-format stream-json` workers alive between turns (preferring to evict single-turn workers before active multi-turn chats). Matching follow-ups send only the newly appended delta messages without cold-starting `agy` (falling back cleanly to `--resume` or a full stateless prompt whenever history is edited, branched, or a session expires).
- **Cross-platform safe**: Passes `--settings` and `--json-schema` as cached file paths (avoiding Windows shell quote stripping) and uses `kill_on_drop(true)` so disconnected clients immediately stop child CLI processes.

## Quickstart

### One-Line Setup (Linux / Raspberry Pi 5 / macOS & Windows)

Launches an interactive setup wizard that lets you customize install/config directories, port, API key, optional host/rate-limit guardrails, official `agy` CLI installation (excluding Hermes), and Hermes `.env` integration — with a summary before making changes:

**Linux / Raspberry Pi 5 (ARM64) / macOS:**

```bash
curl -fsSL https://raw.githubusercontent.com/Lavapitt/cli-to-api/main/scripts/setup.sh | bash
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/Lavapitt/cli-to-api/main/scripts/setup.ps1 | iex
```

For unattended installs with defaults, pass `--non-interactive` (Bash) or `-NonInteractive` (PowerShell).

*(Note: very lightweight — the scripts are a few KB and do not compile anything. `cli-to-api` itself is a ~3 MB single binary with minimal idle RAM/CPU, so it runs comfortably on a Raspberry Pi 5 alongside Hermes.)*

### Manual Setup

#### 1. Prerequisites

- Install and sign in to the official Antigravity CLI (`agy`).
- Verify it works:
  ```bash
  cli-to-api check
  ```

### 2. Run the server (zero config)

```bash
cli-to-api serve
```

By default it listens on `http://127.0.0.1:8080`.

### 3. Optional config file

Generate a starter config:

```bash
cli-to-api init
cli-to-api serve --config cli-to-api.toml
```

### Build from source

```bash
cargo build --release
# Binary is at ./target/release/cli-to-api (or .exe on Windows)
```

## Hermes Agent Setup

Tested with **Hermes Agent v1.0.8**.

1. Start `cli-to-api` with a local API key:

   ```bash
   cli-to-api serve --api-key local-cli-to-api
   ```

2. Add the matching key in `~/.hermes/.env`:

   ```env
   CLI_TO_API_KEY=local-cli-to-api
   ```

3. Configure the custom provider in `~/.hermes/config.yaml` (tip: run `cli-to-api hermes-config` to generate this block automatically from your account's live `agy models` and supported reasoning efforts):

   ```yaml
   model:
     default: gemini-4-neon
     provider: custom:cli-to-api
     base_url: http://127.0.0.1:8080/v1

   custom_providers:
     - name: cli-to-api
       base_url: http://127.0.0.1:8080/v1
       key_env: CLI_TO_API_KEY
       api_mode: chat_completions
       model: gemini-4-neon
       context_length: 128000
       # Optional: declare exact supported effort levels so Hermes hides unsupported ones
       models:
         gemini-4-neon:
           reasoning_efforts: [low, medium, high, xhigh]
         gemini-4-carbon:
           reasoning_efforts: [low, medium, high]
         gemini-helium:
           reasoning_efforts: [low, medium, high, xhigh]
         gemini-4-hydrogen:
           reasoning_efforts: [low, medium, high, xhigh]
         gemini-pro-orchestrator-neon:
           reasoning_efforts: [none]
         gemini-pro-orchestrator:
           reasoning_efforts: [none]
         claude-opus-5-5:
           reasoning_efforts: [low, medium, high]
         claude-sonnet-5-5:
           reasoning_efforts: [low, medium, high]
   ```

4. Verify:

   ```bash
   hermes status
   hermes chat -q "Reply with exactly: HERMES_OK" --oneshot -Q
   ```

## Built-In Software Guardrails

Hard ceilings are enforced in code so the wrapper cannot accidentally flood your CLI or expose it publicly:

| Guardrail | Default | Hard Ceiling |
| --- | --- | --- |
| Bind host | `127.0.0.1` | Off-loopback requires both `allow_non_localhost = true` and non-empty `api_key` |
| `limits.max_concurrent` | `1` | `2` |
| `limits.requests_per_minute` | `15` | `60` |
| `limits.requests_per_hour` | `200` | `600` |
| `limits.requests_per_day` | `1000` | `3000` |
| `limits.request_timeout_secs` | `300` | `5..=900` |
| `limits.max_output_bytes` | `4 MiB` | `32 MiB` |
| `server.max_body_bytes` | `2 MiB` | `16 MiB` |
| `agy.session_cache_enabled` | `true` | `bool` |
| `agy.session_cache_max_entries` | `32` | `128` |
| `agy.session_cache_ttl_secs` | `604800` (7 days) | `2592000` (30 days) |
| `agy.session_cache_persist` | `true` | `bool` (stores hashes & IDs only, no chat text) |
| `agy.session_cache_path` | OS cache dir (`sessions.json`) | custom file path |
| `agy.max_warm_workers` | `2` | `4` (`0` disables) |
| `agy.warm_worker_ttl_secs` | `300` | `3600` |
| `agy.minimal_agent` | `true` | `bool` |
| `agy.exclude_global_plugins` | `true` | `bool` |
| `agy.prompt_tool_calling` | `true` | `bool` |
| `agy.allow_system_prompt_drift` | `true` | `bool` |
| `agy.max_effort` | unset | `minimal\|low\|medium\|high\|xhigh\|max\|ultra` |

When a rate or concurrency limit is hit, the server responds with `429 Too Many Requests`, an OpenAI-formatted error JSON body, and a `Retry-After` header.

## CLI Commands

| Command | Description |
| --- | --- |
| `cli-to-api serve` | Start the OpenAI-compatible HTTP server (`--config`, `--host`, `--port`, `--api-key`, `--allow-non-localhost`, `--agy-binary`, `--default-model`) |
| `cli-to-api init` | Write a starter `cli-to-api.toml` (`--output`, `--force`) |
| `cli-to-api check` | Verify `agy` is executable, authenticated, and list live models with their supported reasoning efforts |
| `cli-to-api hermes-config` | Emit a ready-to-paste Hermes Agent YAML provider block generated from live `agy models` output (`--config`, `--agy-binary`, `--base-url`, `--key-env`, `--default-model`, `--context-length`, `--indent`) |

## Terms of Service & Disclaimer

- **Independent open-source project:** `cli-to-api` is unofficial and is **not** affiliated with, endorsed by, or sponsored by Google, Antigravity, Anthropic, OpenAI, or Nous Research.
- **Your responsibility:** Before using this tool, review and comply with the Terms of Service and Acceptable Use Policy of every AI CLI and provider you connect—including any restrictions on automating consumer/OAuth subscription plans versus API-key or pay-as-you-go billing.
- **Compliant-by-design boundaries:** `cli-to-api` is built as a single-user, localhost-first bridge with hard-capped concurrency and rate limits. It invokes only the official, documented `agy -p` headless CLI flags. It does **not** extract or replay OAuth tokens, spoof client headers, pool or rotate accounts, share access across multiple users, or bypass provider rate limits.
- **No warranty:** This software is provided **"AS IS"**, without warranty of any kind. The authors accept no liability for account restrictions, billing charges, quota exhaustion, or any other consequences of its use. Use it at your own risk.

## License

MIT — see [LICENSE](LICENSE).
