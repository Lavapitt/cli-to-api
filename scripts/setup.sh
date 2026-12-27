#!/usr/bin/env bash
set -euo pipefail

REPO="Lavapitt/cli-to-api"
VERSION="latest"
DEFAULT_INSTALL_DIR="${HOME}/.local/bin"
DEFAULT_CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/cli-to-api"
INSTALL_DIR="$DEFAULT_INSTALL_DIR"
CONFIG_DIR="$DEFAULT_CONFIG_DIR"
PORT=8080
HOST="127.0.0.1"
ALLOW_NON_LOCALHOST="false"
MAX_CONCURRENT=1
REQUESTS_PER_MINUTE=15
REQUEST_TIMEOUT_SECS=300
INSTALL_DIR_SET=0
CONFIG_DIR_SET=0
PORT_SET=0
NON_INTERACTIVE=0

# Colors (enabled only when stdout is a TTY and NO_COLOR is unset)
if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
  C_RESET=$'\033[0m'
  C_BOLD=$'\033[1m'
  C_DIM=$'\033[2m'
  C_CYAN=$'\033[36m'
  C_BCYAN=$'\033[1;36m'
  C_GREEN=$'\033[32m'
  C_YELLOW=$'\033[33m'
  C_RED=$'\033[31m'
else
  C_RESET=""
  C_BOLD=""
  C_DIM=""
  C_CYAN=""
  C_BCYAN=""
  C_GREEN=""
  C_YELLOW=""
  C_RED=""
fi

usage() {
  cat <<'EOF'
Usage: setup.sh [options]

Interactive setup wizard for cli-to-api. By default, runs interactively:
displays a banner, prompts for install/config directories, server settings,
optional rate-limit guardrails, agy CLI setup, and Hermes Agent integration,
then shows a summary before making any changes.

Options:
  --version <tag>       Release tag to download (default: latest)
  --install-dir <dir>   Where to place the cli-to-api binary (default: ~/.local/bin)
  --config-dir <dir>    Where to write cli-to-api.toml (default: ~/.config/cli-to-api)
  --port <port>         Local HTTP port, 1-65535 (default: 8080)
  --non-interactive     Use defaults/flags without prompting (auto-generates API key)
  -h, --help            Show this help message
EOF
}

is_valid_int_range() {
  local val="$1"
  local min="$2"
  local max="$3"
  [[ "$val" =~ ^[0-9]+$ ]] && (( val >= min && val <= max ))
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "error: --version requires a value" >&2
        exit 1
      fi
      VERSION="$2"
      shift 2
      ;;
    --install-dir)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "error: --install-dir requires a value" >&2
        exit 1
      fi
      INSTALL_DIR="$2"
      INSTALL_DIR_SET=1
      shift 2
      ;;
    --config-dir)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "error: --config-dir requires a value" >&2
        exit 1
      fi
      CONFIG_DIR="$2"
      CONFIG_DIR_SET=1
      shift 2
      ;;
    --port)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "error: --port requires a value" >&2
        exit 1
      fi
      if ! is_valid_int_range "$2" 1 65535; then
        echo "error: --port must be an integer between 1 and 65535" >&2
        exit 1
      fi
      PORT="$2"
      PORT_SET=1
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

expand_path() {
  local p="$1"
  case "$p" in
    "~")   printf '%s' "$HOME" ;;
    "~/"*) printf '%s/%s' "$HOME" "${p#~/}" ;;
    *)     printf '%s' "$p" ;;
  esac
}

toml_escape() {
  local s="$1"
  s="${s//\\/\\\\}"
  s="${s//\"/\\\"}"
  printf '%s' "$s"
}

is_loopback_host() {
  local h
  h="$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]')"
  h="${h#[}"
  h="${h%]}"
  case "$h" in
    localhost|127.*|::1) return 0 ;;
    *) return 1 ;;
  esac
}

detect_shell_rc() {
  local shell_name=""
  shell_name="$(basename "${SHELL:-}")"
  case "$shell_name" in
    zsh)
      printf '%s/.zshrc' "$HOME"
      ;;
    bash)
      if [[ "$OS_KEY" == "macos" && ! -f "${HOME}/.bashrc" ]]; then
        printf '%s/.bash_profile' "$HOME"
      else
        printf '%s/.bashrc' "$HOME"
      fi
      ;;
    *)
      printf '%s/.profile' "$HOME"
      ;;
  esac
}

parse_existing_config_value() {
  local file="$1"
  local key="$2"
  [[ -f "$file" ]] || return 0
  awk -v k="$key" '
    /^[[:space:]]*#/ { next }
    {
      line = $0
      sub(/[[:space:]]+#.*$/, "", line)
      if (match(line, "^[[:space:]]*" k "[[:space:]]*=")) {
        val = substr(line, RLENGTH + 1)
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", val)
        if (val ~ /^".*"$/) {
          val = substr(val, 2, length(val) - 2)
        }
        print val
        exit
      }
    }
  ' "$file"
}

# Interactive prompt helpers (read from /dev/tty so `curl ... | bash` works)
CAN_PROMPT=0
if [[ "$NON_INTERACTIVE" -eq 0 ]] && ( : </dev/tty ) 2>/dev/null; then
  CAN_PROMPT=1
fi

prompt_read() {
  local prompt="$1"
  local default="${2:-}"
  local reply=""
  if [[ "$CAN_PROMPT" -eq 0 ]]; then
    printf '%s' "$default"
    return
  fi
  printf '%s' "$prompt" >/dev/tty
  if ! IFS= read -r reply </dev/tty; then
    printf '\n' >/dev/tty
    printf '%s' "$default"
    return
  fi
  if [[ -z "$reply" ]]; then
    printf '%s' "$default"
  else
    printf '%s' "$reply"
  fi
}

prompt_yes_no() {
  local prompt="$1"
  local default="$2"
  local suffix="[Y/n]"
  if [[ "$default" == "N" || "$default" == "n" ]]; then
    suffix="[y/N]"
  fi
  if [[ "$CAN_PROMPT" -eq 0 ]]; then
    if [[ "$default" == "Y" || "$default" == "y" ]]; then
      return 0
    else
      return 1
    fi
  fi
  while true; do
    printf '%s %s: ' "$prompt" "$suffix" >/dev/tty
    local reply=""
    if ! IFS= read -r reply </dev/tty; then
      printf '\n' >/dev/tty
      [[ "$default" == "Y" || "$default" == "y" ]] && return 0 || return 1
    fi
    if [[ -z "$reply" ]]; then
      [[ "$default" == "Y" || "$default" == "y" ]] && return 0 || return 1
    fi
    case "$reply" in
      [Yy]|[Yy][Ee][Ss]) return 0 ;;
      [Nn]|[Nn][Oo])     return 1 ;;
      *) printf '%s\n' "${C_YELLOW}    Please enter y or n.${C_RESET}" >/dev/tty ;;
    esac
  done
}

prompt_int_range() {
  local prompt="$1"
  local default="$2"
  local min="$3"
  local max="$4"
  if [[ "$CAN_PROMPT" -eq 0 ]]; then
    printf '%s' "$default"
    return
  fi
  while true; do
    printf '%s [%s]: ' "$prompt" "$default" >/dev/tty
    local reply=""
    if ! IFS= read -r reply </dev/tty; then
      printf '\n' >/dev/tty
      printf '%s' "$default"
      return
    fi
    if [[ -z "$reply" ]]; then
      printf '%s' "$default"
      return
    fi
    if is_valid_int_range "$reply" "$min" "$max"; then
      printf '%s' "$reply"
      return
    fi
    printf '%s\n' "${C_YELLOW}    Please enter a number between ${min} and ${max}.${C_RESET}" >/dev/tty
  done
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
    echo "${C_RED}error: required command '$1' not found. Please install it first.${C_RESET}" >&2
    exit 1
  fi
}

print_banner() {
  printf '%s' "$C_BCYAN"
  cat <<'EOF'
        _  _         _                                 _
   ___ | |(_)       | |_   ___           __ _  _ __   (_)
  / __|| || | _____ | __| / _ \  _____  / _` || '_ \  | |
 | (__ | || ||_____|| |_ | (_) ||_____|| (_| || |_) | | |
  \___||_||_|        \__| \___/         \__,_|| .__/  |_|
                                              |_|
EOF
  printf '%s' "$C_RESET"
  printf '%s\n' "${C_DIM}  OpenAI-compatible local bridge for Antigravity CLI (agy)${C_RESET}"
  echo ""
}

section() {
  echo ""
  printf '%s\n' "${C_BOLD}${C_CYAN}==> $1${C_RESET}"
}

need_cmd curl
need_cmd uname

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux)  OS_KEY="linux" ;;
  Darwin) OS_KEY="macos" ;;
  *)
    echo "${C_RED}error: unsupported OS '$OS'. Use scripts/setup.ps1 on Windows.${C_RESET}" >&2
    exit 1
    ;;
esac

case "$ARCH" in
  x86_64|amd64)  ARCH_KEY="x64" ;;
  aarch64|arm64) ARCH_KEY="arm64" ;;
  *)
    echo "${C_RED}error: unsupported architecture '$ARCH'.${C_RESET}" >&2
    exit 1
    ;;
esac

AGY_BIN=""
if command -v agy >/dev/null 2>&1; then
  AGY_BIN="$(command -v agy)"
elif [[ -x "${HOME}/.local/bin/agy" ]]; then
  AGY_BIN="${HOME}/.local/bin/agy"
fi

HERMES_DIR="${HOME}/.hermes"
SHELL_RC="$(detect_shell_rc)"

INSTALL_DIR="$(expand_path "$INSTALL_DIR")"
CONFIG_DIR="$(expand_path "$CONFIG_DIR")"

MODE_LABEL="non-interactive"
if [[ "$CAN_PROMPT" -eq 1 ]]; then
  MODE_LABEL="interactive"
fi

print_banner
printf '  %sPlatform:%s %s/%s   %sVersion:%s %s   %sMode:%s %s\n' \
  "$C_BOLD" "$C_RESET" "$OS_KEY" "$ARCH_KEY" \
  "$C_BOLD" "$C_RESET" "$VERSION" \
  "$C_BOLD" "$C_RESET" "$MODE_LABEL"

if [[ "$NON_INTERACTIVE" -eq 0 && "$CAN_PROMPT" -eq 0 ]]; then
  printf '%s\n' "${C_YELLOW}  Note: no interactive terminal (/dev/tty) detected; continuing with defaults.${C_RESET}"
fi

# --------------------------------------------------------------------
# Step 1: Install & Config Locations
# --------------------------------------------------------------------
if [[ "$CAN_PROMPT" -eq 1 ]]; then
  section "Step 1/4: Install & Config Locations"
  if [[ "$INSTALL_DIR_SET" -eq 0 ]]; then
    INSTALL_DIR="$(expand_path "$(prompt_read "  Binary install directory [${INSTALL_DIR}]: " "$INSTALL_DIR")")"
  else
    printf '  Binary install directory: %s (from --install-dir)\n' "$INSTALL_DIR"
  fi
  if [[ "$CONFIG_DIR_SET" -eq 0 ]]; then
    CONFIG_DIR="$(expand_path "$(prompt_read "  Config directory [${CONFIG_DIR}]: " "$CONFIG_DIR")")"
  else
    printf '  Config directory: %s (from --config-dir)\n' "$CONFIG_DIR"
  fi
fi

BIN_PATH="${INSTALL_DIR}/cli-to-api"
CONFIG_PATH="${CONFIG_DIR}/cli-to-api.toml"

WRITE_CONFIG=1
CONFIG_ACTION="write new"
if [[ -f "$CONFIG_PATH" ]]; then
  if [[ "$CAN_PROMPT" -eq 1 ]]; then
    if prompt_yes_no "  Existing config found at ${CONFIG_PATH}. Overwrite it?" "N"; then
      WRITE_CONFIG=1
      CONFIG_ACTION="overwrite"
    else
      WRITE_CONFIG=0
      CONFIG_ACTION="keep existing"
    fi
  else
    CONFIG_ACTION="overwrite"
  fi
fi

# --------------------------------------------------------------------
# Step 2: Server & Security Settings
# --------------------------------------------------------------------
API_KEY=""
if [[ "$WRITE_CONFIG" -eq 1 ]]; then
  if [[ "$CAN_PROMPT" -eq 1 ]]; then
    section "Step 2/4: Server & Security Settings"
    if [[ "$PORT_SET" -eq 0 ]]; then
      PORT="$(prompt_int_range "  Local HTTP port (1-65535)" "$PORT" 1 65535)"
    else
      printf '  Local HTTP port: %s (from --port)\n' "$PORT"
    fi
  fi

  DEFAULT_KEY="$(generate_key)"
  if [[ "$CAN_PROMPT" -eq 1 ]]; then
    API_KEY="$(prompt_read "  API key (press Enter to auto-generate) [auto]: " "$DEFAULT_KEY")"
  else
    API_KEY="$DEFAULT_KEY"
  fi

  if [[ "$CAN_PROMPT" -eq 1 ]]; then
    if prompt_yes_no "  Customize host and rate-limit guardrails?" "N"; then
      HOST="$(prompt_read "  Bind host [${HOST}]: " "$HOST")"
      if ! is_loopback_host "$HOST"; then
        ALLOW_NON_LOCALHOST="true"
        if [[ -z "$(printf '%s' "$API_KEY" | tr -d '[:space:]')" ]]; then
          API_KEY="$DEFAULT_KEY"
          printf '%s\n' "${C_YELLOW}    Non-localhost bind requires an API key; generated one automatically.${C_RESET}"
        fi
        printf '%s\n' "${C_YELLOW}    Note: non-localhost host detected; allow_non_localhost = true will be enabled.${C_RESET}"
      fi
      MAX_CONCURRENT="$(prompt_int_range "  Max concurrent requests (1-2)" "$MAX_CONCURRENT" 1 2)"
      REQUESTS_PER_MINUTE="$(prompt_int_range "  Requests per minute (1-60)" "$REQUESTS_PER_MINUTE" 1 60)"
      REQUEST_TIMEOUT_SECS="$(prompt_int_range "  Request timeout in seconds (5-900)" "$REQUEST_TIMEOUT_SECS" 5 900)"
    fi
  fi
else
  EXISTING_KEY="$(parse_existing_config_value "$CONFIG_PATH" "api_key")"
  EXISTING_PORT="$(parse_existing_config_value "$CONFIG_PATH" "port")"
  EXISTING_HOST="$(parse_existing_config_value "$CONFIG_PATH" "host")"
  if [[ -n "$EXISTING_KEY" ]]; then
    API_KEY="$EXISTING_KEY"
  fi
  if [[ -n "$EXISTING_PORT" ]]; then
    PORT="$EXISTING_PORT"
  fi
  if [[ -n "$EXISTING_HOST" ]]; then
    HOST="$EXISTING_HOST"
  fi
fi

# --------------------------------------------------------------------
# Step 3: Dependencies & Integrations
# --------------------------------------------------------------------
IN_PATH=0
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) IN_PATH=1 ;;
esac

ADD_TO_PATH=0
INSTALL_AGY=0
UPDATE_HERMES_ENV=0

if [[ "$CAN_PROMPT" -eq 1 ]]; then
  section "Step 3/4: Dependencies & Integrations"
fi

if [[ "$IN_PATH" -eq 0 ]]; then
  if [[ "$CAN_PROMPT" -eq 1 ]]; then
    if prompt_yes_no "  Add ${INSTALL_DIR} to ${SHELL_RC}?" "Y"; then
      ADD_TO_PATH=1
    fi
  fi
fi

if [[ -z "$AGY_BIN" ]]; then
  if [[ "$CAN_PROMPT" -eq 1 ]]; then
    if prompt_yes_no "  Antigravity CLI (agy) not found. Install official agy CLI?" "Y"; then
      INSTALL_AGY=1
    fi
  else
    INSTALL_AGY=1
  fi
elif [[ "$CAN_PROMPT" -eq 1 ]]; then
  printf '  %sFound agy CLI:%s %s\n' "$C_GREEN" "$C_RESET" "$AGY_BIN"
fi

if [[ -d "$HERMES_DIR" && -n "$API_KEY" && "$CAN_PROMPT" -eq 1 ]]; then
  if prompt_yes_no "  Found ~/.hermes. Write CLI_TO_API_KEY into ~/.hermes/.env?" "N"; then
    UPDATE_HERMES_ENV=1
  fi
fi

# --------------------------------------------------------------------
# Step 4: Summary & Confirmation
# --------------------------------------------------------------------
if [[ "$CAN_PROMPT" -eq 1 ]]; then
  section "Step 4/4: Review & Confirm"

  if [[ "$IN_PATH" -eq 1 ]]; then
    PATH_SUMMARY="already on PATH"
  elif [[ "$ADD_TO_PATH" -eq 1 ]]; then
    PATH_SUMMARY="add to ${SHELL_RC}"
  else
    PATH_SUMMARY="skip"
  fi

  if [[ -n "$AGY_BIN" ]]; then
    AGY_SUMMARY="use ${AGY_BIN}"
  elif [[ "$INSTALL_AGY" -eq 1 ]]; then
    AGY_SUMMARY="install official CLI"
  else
    AGY_SUMMARY="skip"
  fi

  if [[ -n "$API_KEY" ]]; then
    KEY_SUMMARY="$API_KEY"
  else
    KEY_SUMMARY="<existing config>"
  fi

  echo ""
  printf '  %-18s %s\n' "Binary path:" "$BIN_PATH"
  printf '  %-18s %s (%s)\n' "Config path:" "$CONFIG_PATH" "$CONFIG_ACTION"
  printf '  %-18s http://%s:%s\n' "Server endpoint:" "$HOST" "$PORT"
  printf '  %-18s %s\n' "API key:" "$KEY_SUMMARY"
  if [[ "$WRITE_CONFIG" -eq 1 ]]; then
    printf '  %-18s concurrent=%s, rpm=%s, timeout=%ss\n' "Guardrails:" "$MAX_CONCURRENT" "$REQUESTS_PER_MINUTE" "$REQUEST_TIMEOUT_SECS"
  fi
  printf '  %-18s %s\n' "PATH update:" "$PATH_SUMMARY"
  printf '  %-18s %s\n' "agy CLI:" "$AGY_SUMMARY"
  if [[ -d "$HERMES_DIR" ]]; then
    if [[ "$UPDATE_HERMES_ENV" -eq 1 ]]; then
      printf '  %-18s %s\n' "Hermes .env:" "update ~/.hermes/.env"
    else
      printf '  %-18s %s\n' "Hermes .env:" "skip"
    fi
  fi
  echo ""

  if ! prompt_yes_no "Proceed with installation?" "Y"; then
    echo "Installation cancelled. No changes were made."
    exit 0
  fi
fi

# --------------------------------------------------------------------
# Step 5: Execute Installation
# --------------------------------------------------------------------
ASSET="cli-to-api-${OS_KEY}-${ARCH_KEY}"
if [[ "$VERSION" == "latest" ]]; then
  DOWNLOAD_URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
else
  DOWNLOAD_URL="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET}"
fi

section "Installing cli-to-api"
mkdir -p "$INSTALL_DIR" "$CONFIG_DIR"

echo "    Downloading ${ASSET}..."
if ! curl -fSL --progress-bar "$DOWNLOAD_URL" -o "${BIN_PATH}.tmp"; then
  rm -f "${BIN_PATH}.tmp"
  echo "" >&2
  echo "${C_RED}error: failed to download ${DOWNLOAD_URL}${C_RESET}" >&2
  echo "If a prebuilt binary for ${OS_KEY}/${ARCH_KEY} is not published yet for '${VERSION}', build from source:" >&2
  echo "  cargo install --git https://github.com/${REPO}" >&2
  exit 1
fi
chmod +x "${BIN_PATH}.tmp"
mv "${BIN_PATH}.tmp" "$BIN_PATH"
printf '    %sInstalled:%s %s\n' "$C_GREEN" "$C_RESET" "$BIN_PATH"

# Update PATH if requested
if [[ "$IN_PATH" -eq 0 ]]; then
  if [[ "$ADD_TO_PATH" -eq 1 ]]; then
    if [[ ! -f "$SHELL_RC" ]] || ! grep -Fq "$INSTALL_DIR" "$SHELL_RC"; then
      printf '\n# Added by cli-to-api setup\nexport PATH="%s:$PATH"\n' "$INSTALL_DIR" >> "$SHELL_RC"
      printf '    %sUpdated PATH in %s%s\n' "$C_GREEN" "$SHELL_RC" "$C_RESET"
    else
      printf '    PATH already references %s in %s\n' "$INSTALL_DIR" "$SHELL_RC"
    fi
    export PATH="${INSTALL_DIR}:${PATH}"
  else
    printf '    %sNote:%s add %s to your PATH, e.g.:\n' "$C_YELLOW" "$C_RESET" "$INSTALL_DIR"
    echo "      export PATH=\"${INSTALL_DIR}:\$PATH\""
  fi
fi

# Install agy CLI if requested
if [[ -z "$AGY_BIN" && "$INSTALL_AGY" -eq 1 ]]; then
  section "Installing Antigravity CLI (agy)"
  curl -fsSL https://antigravity.google/cli/install.sh | bash
  if [[ -x "${HOME}/.local/bin/agy" ]]; then
    AGY_BIN="${HOME}/.local/bin/agy"
  elif command -v agy >/dev/null 2>&1; then
    AGY_BIN="$(command -v agy)"
  fi
fi

if [[ -z "$AGY_BIN" ]]; then
  AGY_BIN="agy"
  printf '    %sWarning:%s agy not found yet. Install it later with:\n' "$C_YELLOW" "$C_RESET"
  echo "      curl -fsSL https://antigravity.google/cli/install.sh | bash"
fi

# Check agy authentication
if [[ -x "$AGY_BIN" ]] || command -v "$AGY_BIN" >/dev/null 2>&1; then
  if "$AGY_BIN" login --status >/dev/null 2>&1; then
    printf '%s\n' "${C_GREEN}==> agy authentication: OK${C_RESET}"
  else
    echo ""
    printf '%s\n' "${C_YELLOW}==> agy is not signed in yet.${C_RESET}"
    IS_HEADLESS=0
    if [[ "$OS_KEY" == "macos" ]]; then
      if [[ -n "${SSH_CONNECTION:-}" ]]; then
        IS_HEADLESS=1
      fi
    else
      if [[ -n "${SSH_CONNECTION:-}" || ( -z "${DISPLAY:-}" && -z "${WAYLAND_DISPLAY:-}" ) ]]; then
        IS_HEADLESS=1
      fi
    fi
    if [[ "$IS_HEADLESS" -eq 1 ]]; then
      echo "    Headless environment detected (e.g. SSH / Raspberry Pi)."
      echo "    Use: ${AGY_BIN} login --no-browser"
      LOGIN_CMD=("$AGY_BIN" login --no-browser)
    else
      LOGIN_CMD=("$AGY_BIN" login)
    fi
    if [[ "$CAN_PROMPT" -eq 1 ]]; then
      if prompt_yes_no "    Sign in to agy now?" "Y"; then
        "${LOGIN_CMD[@]}" </dev/tty || printf '    %sWarning:%s login did not complete. Run '\''%s'\'' later.\n' "$C_YELLOW" "$C_RESET" "${LOGIN_CMD[*]}"
      fi
    fi
  fi
fi

# Write config file if selected
if [[ "$WRITE_CONFIG" -eq 1 ]]; then
  HOST_TOML="$(toml_escape "$HOST")"
  KEY_TOML="$(toml_escape "$API_KEY")"
  AGY_TOML="$(toml_escape "$AGY_BIN")"
  cat > "$CONFIG_PATH" <<EOF
# Generated by cli-to-api setup.sh

[server]
host = "${HOST_TOML}"
port = ${PORT}
allow_non_localhost = ${ALLOW_NON_LOCALHOST}
api_key = "${KEY_TOML}"
max_body_bytes = 2097152

[limits]
max_concurrent = ${MAX_CONCURRENT}
requests_per_minute = ${REQUESTS_PER_MINUTE}
requests_per_hour = 200
requests_per_day = 1000
request_timeout_secs = ${REQUEST_TIMEOUT_SECS}
max_output_bytes = 4194304

[agy]
binary = "${AGY_TOML}"
models = []
extra_args = []
EOF
  chmod 600 "$CONFIG_PATH"
  printf '    %sWrote config:%s %s\n' "$C_GREEN" "$C_RESET" "$CONFIG_PATH"
else
  printf '    Kept existing config: %s\n' "$CONFIG_PATH"
fi

# Update Hermes .env if requested
if [[ "$UPDATE_HERMES_ENV" -eq 1 ]]; then
  ENV_FILE="${HERMES_DIR}/.env"
  touch "$ENV_FILE"
  chmod 600 "$ENV_FILE"
  if grep -q '^CLI_TO_API_KEY=' "$ENV_FILE" 2>/dev/null; then
    grep -v '^CLI_TO_API_KEY=' "$ENV_FILE" > "${ENV_FILE}.tmp" || true
    printf 'CLI_TO_API_KEY=%s\n' "$API_KEY" >> "${ENV_FILE}.tmp"
    mv "${ENV_FILE}.tmp" "$ENV_FILE"
  else
    printf '\nCLI_TO_API_KEY=%s\n' "$API_KEY" >> "$ENV_FILE"
  fi
  chmod 600 "$ENV_FILE"
  printf '    %sUpdated:%s %s\n' "$C_GREEN" "$C_RESET" "$ENV_FILE"
fi

# Verify setup
section "Running cli-to-api check"
"$BIN_PATH" check --config "$CONFIG_PATH" || true

generate_hermes_yaml_from_agy() {
  local agy_cmd="$1"
  local base_url="$2"
  local raw=""
  raw="$("$agy_cmd" models 2>/dev/null || true)"
  [[ -n "$raw" ]] || return 1

  printf '%s\n' "$raw" | awk -v base_url="$base_url" '
    function rank_of(e) {
      if (e == "minimal") return 1
      if (e == "low")     return 2
      if (e == "medium")  return 3
      if (e == "high")    return 4
      if (e == "xhigh")   return 5
      if (e == "max")     return 6
      if (e == "ultra")   return 7
      return 0
    }
    {
      # Strip carriage-return spinner prefixes by keeping text after the last \r
      n = split($0, cr_parts, "\r")
      line = cr_parts[n]
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", line)
      if (line == "" || tolower(line) ~ /^available models/ || line ~ /^---/) next
      sub(/^[-*][[:space:]]+/, "", line)
      if (index(line, "\t") > 0) {
        split(line, tab_parts, "\t")
        slug = tab_parts[1]
      } else {
        slug = line
      }
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", slug)
      if (slug == "") next

      base = slug
      eff = ""
      suffixes[1] = "minimal"; suffixes[2] = "xhigh"; suffixes[3] = "medium"
      suffixes[4] = "ultra";   suffixes[5] = "high";  suffixes[6] = "low"; suffixes[7] = "max"
      for (i = 1; i <= 7; i++) {
        sfx = "-" suffixes[i]
        if (length(slug) > length(sfx) && substr(slug, length(slug) - length(sfx) + 1) == sfx) {
          base = substr(slug, 1, length(slug) - length(sfx))
          eff = suffixes[i]
          break
        }
      }

      if (!(base in seen_base)) {
        seen_base[base] = 1
        order[++n_models] = base
      }
      if (eff != "") {
        key = base SUBSEP eff
        if (!(key in seen_eff)) {
          seen_eff[key] = 1
          has_eff[base, rank_of(eff)] = eff
        }
      }
    }
    END {
      if (n_models == 0) exit 1
      def_model = order[1]
      print "   model:"
      print "     default: " def_model
      print "     provider: custom:cli-to-api"
      print "     base_url: " base_url
      print ""
      print "   custom_providers:"
      print "     - name: cli-to-api"
      print "       base_url: " base_url
      print "       key_env: CLI_TO_API_KEY"
      print "       api_mode: chat_completions"
      print "       model: " def_model
      print "       context_length: 128000"
      print "       models:"
      for (i = 1; i <= n_models; i++) {
        m = order[i]
        list = ""
        for (r = 1; r <= 7; r++) {
          if ((m, r) in has_eff) {
            list = (list == "" ? has_eff[m, r] : list ", " has_eff[m, r])
          }
        }
        if (list == "") list = "none"
        print "         " m ":"
        print "           reasoning_efforts: [" list "]"
      }
    }
  '
}

CLIENT_HOST="$HOST"
case "$HOST" in
  0.0.0.0|::|"[::]") CLIENT_HOST="127.0.0.1" ;;
esac
BASE_URL="http://${CLIENT_HOST}:${PORT}/v1"
DISPLAY_KEY="${API_KEY:-<your-api-key>}"

HERMES_YAML=""
if HERMES_YAML="$("$BIN_PATH" hermes-config --config "$CONFIG_PATH" --base-url "$BASE_URL" --indent 3 2>/dev/null)" && [[ -n "$HERMES_YAML" ]]; then
  :
elif [[ -x "$AGY_BIN" ]] || command -v "$AGY_BIN" >/dev/null 2>&1; then
  HERMES_YAML="$(generate_hermes_yaml_from_agy "$AGY_BIN" "$BASE_URL" || true)"
fi

if [[ -n "$HERMES_YAML" ]]; then
  STEP2_BLOCK="2. Add this provider block to ~/.hermes/config.yaml (auto-detected from live agy models):

${HERMES_YAML}"
else
  STEP2_BLOCK="2. No models were discovered yet (agy may not be signed in).
   After running \`${AGY_BIN} login\`, generate your live Hermes config block with:

   ${BIN_PATH} hermes-config --config \"${CONFIG_PATH}\" --base-url \"${BASE_URL}\""
fi

cat <<EOF

====================================================================
  Next Steps: Connect Hermes Agent (Hermes is NOT installed by this script)
====================================================================

1. Add this line to ~/.hermes/.env:

   CLI_TO_API_KEY=${DISPLAY_KEY}

${STEP2_BLOCK}

3. Start cli-to-api:

   ${BIN_PATH} serve --config "${CONFIG_PATH}"

   (Optional on Raspberry Pi / Linux — run via systemd --user in the background.)

4. Test Hermes:

   hermes status
   hermes chat -q "Reply with exactly: HERMES_OK" --oneshot -Q
====================================================================
EOF
