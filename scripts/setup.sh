#!/usr/bin/env bash
set -euo pipefail

REPO="Lavapitt/cli-to-api"
VERSION="latest"
INSTALL_DIR="${HOME}/.local/bin"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/cli-to-api"
NON_INTERACTIVE=0

usage() {
  cat <<'EOF'
Usage: setup.sh [options]

Downloads cli-to-api, installs required dependencies (agy CLI, excluding Hermes),
generates a local config with an API key, and guides you through connecting Hermes Agent.

Options:
  --version <tag>       Release tag to download (default: latest)
  --install-dir <dir>   Where to place the cli-to-api binary (default: ~/.local/bin)
  --config-dir <dir>    Where to write cli-to-api.toml (default: ~/.config/cli-to-api)
  --non-interactive     Use defaults without prompting (auto-generates API key)
  -h, --help            Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      shift 2
      ;;
    --install-dir)
      INSTALL_DIR="${2:-}"
      shift 2
      ;;
    --config-dir)
      CONFIG_DIR="${2:-}"
      shift 2
      ;;
    --non-interactive)
      NON_INTERACTIVE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

# Helper for prompting even if run via `curl ... | bash`
prompt_read() {
  local prompt="$1"
  local default="${2:-}"
  local reply=""
  if [[ "$NON_INTERACTIVE" -eq 1 ]]; then
    printf '%s' "$default"
    return
  fi
  if [[ -r /dev/tty ]]; then
    printf '%s' "$prompt" >/dev/tty
    IFS= read -r reply </dev/tty || true
  else
    printf '%s' "$default"
    return
  fi
  if [[ -z "$reply" ]]; then
    printf '%s' "$default"
  else
    printf '%s' "$reply"
  fi
}

generate_key() {
  if command -v openssl >/dev/null 2>&1; then
    printf 'cta_%s' "$(openssl rand -hex 16)"
  elif [[ -r /dev/urandom ]]; then
    printf 'cta_%s' "$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
  else
    printf 'cta_%s%s' "$(date +%s)" "$$"
  fi
}

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command '$1' not found. Please install it first." >&2
    exit 1
  fi
}

need_cmd curl
need_cmd uname

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)  OS_KEY="linux" ;;
  Darwin) OS_KEY="macos" ;;
  *)
    echo "error: unsupported OS '$OS'. Use scripts/setup.ps1 on Windows." >&2
    exit 1
    ;;
esac

case "$ARCH" in
  x86_64|amd64)  ARCH_KEY="x64" ;;
  aarch64|arm64) ARCH_KEY="arm64" ;;
  *)
    echo "error: unsupported architecture '$ARCH'." >&2
    exit 1
    ;;
esac

ASSET="cli-to-api-${OS_KEY}-${ARCH_KEY}"
if [[ "$VERSION" == "latest" ]]; then
  DOWNLOAD_URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
else
  DOWNLOAD_URL="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET}"
fi

echo "==> cli-to-api setup (${OS_KEY}/${ARCH_KEY}, version: ${VERSION})"
mkdir -p "$INSTALL_DIR" "$CONFIG_DIR"

BIN_PATH="${INSTALL_DIR}/cli-to-api"
echo "==> Downloading ${ASSET}..."
if ! curl -fSL --progress-bar "$DOWNLOAD_URL" -o "${BIN_PATH}.tmp"; then
  rm -f "${BIN_PATH}.tmp"
  echo "" >&2
  echo "error: failed to download ${DOWNLOAD_URL}" >&2
  echo "If a prebuilt binary for ${OS_KEY}/${ARCH_KEY} is not published yet for '${VERSION}', build from source:" >&2
  echo "  cargo install --git https://github.com/${REPO}" >&2
  exit 1
fi
chmod +x "${BIN_PATH}.tmp"
mv "${BIN_PATH}.tmp" "$BIN_PATH"
echo "    Installed: ${BIN_PATH}"

# Check for PATH inclusion
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "    Note: add ${INSTALL_DIR} to your PATH, e.g.:"
    echo "      export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac

# Step 2: Check / install agy CLI
AGY_BIN=""
if command -v agy >/dev/null 2>&1; then
  AGY_BIN="$(command -v agy)"
elif [[ -x "${HOME}/.local/bin/agy" ]]; then
  AGY_BIN="${HOME}/.local/bin/agy"
fi

if [[ -z "$AGY_BIN" ]]; then
  echo ""
  echo "==> Antigravity CLI (agy) is not installed."
  ans="$(prompt_read "Install official agy CLI now? [Y/n]: " "Y")"
  if [[ "$ans" =~ ^[Yy]?$ ]]; then
    curl -fsSL https://antigravity.google/cli/install.sh | bash
    if [[ -x "${HOME}/.local/bin/agy" ]]; then
      AGY_BIN="${HOME}/.local/bin/agy"
    elif command -v agy >/dev/null 2>&1; then
      AGY_BIN="$(command -v agy)"
    fi
  fi
else
  echo "==> Found agy CLI: ${AGY_BIN}"
fi

if [[ -z "$AGY_BIN" ]]; then
  AGY_BIN="agy"
  echo "    Warning: agy not found yet. Install it later with:"
  echo "      curl -fsSL https://antigravity.google/cli/install.sh | bash"
fi

# Step 3: Check agy authentication
if [[ -x "$AGY_BIN" ]] || command -v "$AGY_BIN" >/dev/null 2>&1; then
  if "$AGY_BIN" login --status >/dev/null 2>&1; then
    echo "==> agy authentication: OK"
  else
    echo ""
    echo "==> agy is not signed in yet."
    if [[ -z "${DISPLAY:-}" ]]; then
      echo "    Headless environment detected (e.g. SSH / Raspberry Pi)."
      echo "    Use: ${AGY_BIN} login --no-browser"
      LOGIN_CMD=("$AGY_BIN" login --no-browser)
    else
      LOGIN_CMD=("$AGY_BIN" login)
    fi
    if [[ "$NON_INTERACTIVE" -eq 0 ]]; then
      ans="$(prompt_read "Sign in to agy now? [Y/n]: " "Y")"
      if [[ "$ans" =~ ^[Yy]?$ ]]; then
        "${LOGIN_CMD[@]}" || echo "    Warning: login did not complete. Run '${LOGIN_CMD[*]}' later."
      fi
    fi
  fi
fi

# Step 4: Configure API key & write cli-to-api.toml
DEFAULT_KEY="$(generate_key)"
echo ""
echo "==> Configuring cli-to-api local API key"
if [[ "$NON_INTERACTIVE" -eq 1 ]]; then
  API_KEY="$DEFAULT_KEY"
else
  API_KEY="$(prompt_read "Enter API key for cli-to-api (press Enter to auto-generate): " "$DEFAULT_KEY")"
fi

CONFIG_PATH="${CONFIG_DIR}/cli-to-api.toml"
cat > "$CONFIG_PATH" <<EOF
# Generated by cli-to-api setup.sh

[server]
host = "127.0.0.1"
port = 8080
allow_non_localhost = false
api_key = "${API_KEY}"
max_body_bytes = 2097152

[limits]
max_concurrent = 1
requests_per_minute = 15
requests_per_hour = 200
requests_per_day = 1000
request_timeout_secs = 300
max_output_bytes = 4194304

[agy]
binary = "${AGY_BIN}"
models = []
extra_args = []
EOF
chmod 600 "$CONFIG_PATH"
echo "    Wrote config: ${CONFIG_PATH}"

# Step 5: Verify setup
echo ""
echo "==> Running cli-to-api check..."
"$BIN_PATH" check --config "$CONFIG_PATH" || true

# Step 6: Guided Hermes Agent setup (does NOT install Hermes)
HERMES_DIR="${HOME}/.hermes"
if [[ -d "$HERMES_DIR" && "$NON_INTERACTIVE" -eq 0 ]]; then
  echo ""
  ans="$(prompt_read "Found ~/.hermes. Write CLI_TO_API_KEY into ~/.hermes/.env now? [y/N]: " "N")"
  if [[ "$ans" =~ ^[Yy]$ ]]; then
    ENV_FILE="${HERMES_DIR}/.env"
    touch "$ENV_FILE"
    chmod 600 "$ENV_FILE"
    if grep -q '^CLI_TO_API_KEY=' "$ENV_FILE" 2>/dev/null; then
      # Replace existing line portably (no GNU/BSD sed -i incompatibility)
      grep -v '^CLI_TO_API_KEY=' "$ENV_FILE" > "${ENV_FILE}.tmp" || true
      printf 'CLI_TO_API_KEY=%s\n' "$API_KEY" >> "${ENV_FILE}.tmp"
      mv "${ENV_FILE}.tmp" "$ENV_FILE"
    else
      printf '\nCLI_TO_API_KEY=%s\n' "$API_KEY" >> "$ENV_FILE"
    fi
    chmod 600 "$ENV_FILE"
    echo "    Updated ${ENV_FILE}"
  fi
fi

cat <<EOF

====================================================================
  Next Steps: Connect Hermes Agent (Hermes is NOT installed by this script)
====================================================================

1. Add this line to ~/.hermes/.env:

   CLI_TO_API_KEY=${API_KEY}

2. Add this provider block to ~/.hermes/config.yaml:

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

3. Start cli-to-api:

   ${BIN_PATH} serve --config "${CONFIG_PATH}"

   (Optional on Raspberry Pi / Linux — run via systemd --user in the background.)

4. Test Hermes:

   hermes status
   hermes chat -q "Reply with exactly: HERMES_OK" --oneshot -Q
====================================================================
EOF
