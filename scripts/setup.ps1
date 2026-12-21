<#
.SYNOPSIS
  Interactive setup wizard for cli-to-api and the Antigravity CLI (agy) on Windows.

.DESCRIPTION
  Displays a cli-to-api banner, walks through install/config directories, server
  settings, optional rate-limit guardrails, agy CLI setup, and Hermes Agent
  integration, then prints a summary before making any changes.
  Pass -NonInteractive to use defaults/parameters without prompting.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File .\scripts\setup.ps1
#>
[CmdletBinding()]
param(
  [string]$Version = "latest",
  [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "cli-to-api"),
  [string]$ConfigDir = (Join-Path $env:APPDATA "cli-to-api"),
  [ValidateRange(1, 65535)]
  [int]$Port = 8080,
  [switch]$NonInteractive
)

$ErrorActionPreference = "Stop"
$Repo = "Lavapitt/cli-to-api"
$Asset = "cli-to-api-windows-x64.exe"
$BindHost = "127.0.0.1"
$AllowNonLocalhost = "false"
$MaxConcurrent = 1
$RequestsPerMinute = 15
$RequestTimeoutSecs = 300

$InstallDirSet = $PSBoundParameters.ContainsKey("InstallDir")
$ConfigDirSet = $PSBoundParameters.ContainsKey("ConfigDir")
$PortSet = $PSBoundParameters.ContainsKey("Port")

function Write-Banner {
  $banner = @'
        _  _         _                                 _
   ___ | |(_)       | |_   ___           __ _  _ __   (_)
  / __|| || | _____ | __| / _ \  _____  / _` || '_ \  | |
 | (__ | || ||_____|| |_ | (_) ||_____|| (_| || |_) | | |
  \___||_||_|        \__| \___/         \__,_|| .__/  |_|
                                              |_|
'@
  Write-Host $banner -ForegroundColor Cyan
  Write-Host "  OpenAI-compatible local bridge for Antigravity CLI (agy)" -ForegroundColor DarkGray
  Write-Host ""
}

function Write-Section {
  param([string]$Title)
  Write-Host ""
  Write-Host "==> $Title" -ForegroundColor Cyan
}

function Expand-UserPath {
  param([string]$PathValue)
  if ($PathValue -eq "~") {
    return $env:USERPROFILE
  }
  if ($PathValue.StartsWith("~/") -or $PathValue.StartsWith("~\")) {
    return Join-Path $env:USERPROFILE $PathValue.Substring(2)
  }
  return $PathValue
}

function Escape-TomlString {
  param([string]$Value)
  return $Value.Replace('\', '\\').Replace('"', '\"')
}

function Test-LoopbackHost {
  param([string]$HostValue)
  $h = $HostValue.Trim().ToLowerInvariant().TrimStart('[').TrimEnd(']')
  if ($h -eq "localhost" -or $h -eq "::1" -or $h.StartsWith("127.")) {
    return $true
  }
  return $false
}

function Read-ExistingTomlValue {
  param([string]$FilePath, [string]$Key)
  if (-not (Test-Path $FilePath)) { return $null }
  $pattern = "^\s*" + [regex]::Escape($Key) + "\s*=\s*(.+?)\s*(?:#.*)?$"
  foreach ($line in (Get-Content -Path $FilePath)) {
    if ($line -match "^\s*#") { continue }
    if ($line -match $pattern) {
      $val = $Matches[1].Trim()
      if ($val.StartsWith('"') -and $val.EndsWith('"') -and $val.Length -ge 2) {
        $val = $val.Substring(1, $val.Length - 2)
      }
      return $val
    }
  }
  return $null
}

function New-RandomApiKey {
  $bytes = New-Object byte[] 16
  $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
  try {
    $rng.GetBytes($bytes)
  } finally {
    $rng.Dispose()
  }
  $hex = ($bytes | ForEach-Object { $_.ToString("x2") }) -join ""
  return "cta_$hex"
}

function Prompt-WithDefault {
  param([string]$Message, [string]$Default)
  if ($NonInteractive) { return $Default }
  $ans = Read-Host $Message
  if ([string]::IsNullOrWhiteSpace($ans)) { return $Default }
  return $ans.Trim()
}

function Prompt-YesNo {
  param([string]$Message, [bool]$DefaultYes)
  if ($NonInteractive) { return $DefaultYes }
  $suffix = if ($DefaultYes) { "[Y/n]" } else { "[y/N]" }
  while ($true) {
    $ans = Read-Host "$Message $suffix"
    if ([string]::IsNullOrWhiteSpace($ans)) { return $DefaultYes }
    switch -Regex ($ans.Trim()) {
      "^(y|yes)$" { return $true }
      "^(n|no)$"  { return $false }
      default     { Write-Host "    Please enter y or n." -ForegroundColor Yellow }
    }
  }
}

function Prompt-IntRange {
  param([string]$Message, [int]$Default, [int]$Min, [int]$Max)
  if ($NonInteractive) { return $Default }
  while ($true) {
    $ans = Read-Host "$Message [$Default]"
    if ([string]::IsNullOrWhiteSpace($ans)) { return $Default }
    $parsed = 0
    if ([int]::TryParse($ans.Trim(), [ref]$parsed) -and $parsed -ge $Min -and $parsed -le $Max) {
      return $parsed
    }
    Write-Host "    Please enter a number between $Min and $Max." -ForegroundColor Yellow
  }
}

# Detect environment
$AgyBin = $null
$AgyCmd = Get-Command agy -ErrorAction SilentlyContinue
if ($AgyCmd) {
  $AgyBin = $AgyCmd.Source
} elseif (Test-Path (Join-Path $env:LOCALAPPDATA "agy\bin\agy.exe")) {
  $AgyBin = Join-Path $env:LOCALAPPDATA "agy\bin\agy.exe"
}

$HermesHome = Join-Path $env:USERPROFILE ".hermes"
$HermesLocal = Join-Path $env:LOCALAPPDATA "hermes"
$HermesDir = if (Test-Path $HermesHome) { $HermesHome } elseif (Test-Path $HermesLocal) { $HermesLocal } else { $null }

$InstallDir = Expand-UserPath $InstallDir
$ConfigDir = Expand-UserPath $ConfigDir
$ModeLabel = if ($NonInteractive) { "non-interactive" } else { "interactive" }

Write-Banner
Write-Host "  Platform: windows/x64   Version: $Version   Mode: $ModeLabel"

# --------------------------------------------------------------------
# Step 1: Install & Config Locations
# --------------------------------------------------------------------
if (-not $NonInteractive) {
  Write-Section "Step 1/4: Install & Config Locations"
  if (-not $InstallDirSet) {
    $InstallDir = Expand-UserPath (Prompt-WithDefault "  Binary install directory [$InstallDir]" $InstallDir)
  } else {
    Write-Host "  Binary install directory: $InstallDir (from -InstallDir)"
  }
  if (-not $ConfigDirSet) {
    $ConfigDir = Expand-UserPath (Prompt-WithDefault "  Config directory [$ConfigDir]" $ConfigDir)
  } else {
    Write-Host "  Config directory: $ConfigDir (from -ConfigDir)"
  }
}

$BinPath = Join-Path $InstallDir "cli-to-api.exe"
$ConfigPath = Join-Path $ConfigDir "cli-to-api.toml"

$WriteConfig = $true
$ConfigAction = "write new"
if (Test-Path $ConfigPath) {
  if (-not $NonInteractive) {
    if (Prompt-YesNo "  Existing config found at $ConfigPath. Overwrite it?" $false) {
      $WriteConfig = $true
      $ConfigAction = "overwrite"
    } else {
      $WriteConfig = $false
      $ConfigAction = "keep existing"
    }
  } else {
    $ConfigAction = "overwrite"
  }
}

# --------------------------------------------------------------------
# Step 2: Server & Security Settings
# --------------------------------------------------------------------
$ApiKey = $null
if ($WriteConfig) {
  if (-not $NonInteractive) {
    Write-Section "Step 2/4: Server & Security Settings"
    if (-not $PortSet) {
      $Port = Prompt-IntRange "  Local HTTP port (1-65535)" $Port 1 65535
    } else {
      Write-Host "  Local HTTP port: $Port (from -Port)"
    }
  }

  $DefaultKey = New-RandomApiKey
  if (-not $NonInteractive) {
    $ApiKey = Prompt-WithDefault "  API key (press Enter to auto-generate) [auto]" $DefaultKey
  } else {
    $ApiKey = $DefaultKey
  }

  if (-not $NonInteractive) {
    if (Prompt-YesNo "  Customize host and rate-limit guardrails?" $false) {
      $BindHost = Prompt-WithDefault "  Bind host [$BindHost]" $BindHost
      if (-not (Test-LoopbackHost $BindHost)) {
        $AllowNonLocalhost = "true"
        if ([string]::IsNullOrWhiteSpace($ApiKey)) {
          $ApiKey = $DefaultKey
          Write-Host "    Non-localhost bind requires an API key; generated one automatically." -ForegroundColor Yellow
        }
        Write-Host "    Note: non-localhost host detected; allow_non_localhost = true will be enabled." -ForegroundColor Yellow
      }
      $MaxConcurrent = Prompt-IntRange "  Max concurrent requests (1-2)" $MaxConcurrent 1 2
      $RequestsPerMinute = Prompt-IntRange "  Requests per minute (1-60)" $RequestsPerMinute 1 60
      $RequestTimeoutSecs = Prompt-IntRange "  Request timeout in seconds (5-900)" $RequestTimeoutSecs 5 900
    }
  }
} else {
  $ExistingKey = Read-ExistingTomlValue $ConfigPath "api_key"
  $ExistingPort = Read-ExistingTomlValue $ConfigPath "port"
  $ExistingHost = Read-ExistingTomlValue $ConfigPath "host"
  if ($ExistingKey) { $ApiKey = $ExistingKey }
  $ParsedPort = 0
  if ($ExistingPort -and [int]::TryParse($ExistingPort, [ref]$ParsedPort)) { $Port = $ParsedPort }
  if ($ExistingHost) { $BindHost = $ExistingHost }
}

# --------------------------------------------------------------------
# Step 3: Dependencies & Integrations
# --------------------------------------------------------------------
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not $UserPath) { $UserPath = "" }
$InPath = ($UserPath -split ";") -contains $InstallDir

$AddToPath = $false
$InstallAgy = $false
$UpdateHermesEnv = $false

if (-not $NonInteractive) {
  Write-Section "Step 3/4: Dependencies & Integrations"
}

if (-not $InPath) {
  if ($NonInteractive) {
    $AddToPath = $true
  } else {
    $AddToPath = Prompt-YesNo "  Add $InstallDir to your User PATH?" $true
  }
}

if (-not $AgyBin) {
  if ($NonInteractive) {
    $InstallAgy = $true
  } else {
    $InstallAgy = Prompt-YesNo "  Antigravity CLI (agy) not found. Install official agy CLI?" $true
  }
} elseif (-not $NonInteractive) {
  Write-Host "  Found agy CLI: $AgyBin" -ForegroundColor Green
}

if ($HermesDir -and $ApiKey -and -not $NonInteractive) {
  $UpdateHermesEnv = Prompt-YesNo "  Found $HermesDir. Write CLI_TO_API_KEY into .env?" $false
}

# --------------------------------------------------------------------
# Step 4: Summary & Confirmation
# --------------------------------------------------------------------
if (-not $NonInteractive) {
  Write-Section "Step 4/4: Review & Confirm"

  $PathSummary = if ($InPath) { "already on User PATH" } elseif ($AddToPath) { "add to User PATH" } else { "skip" }
  $AgySummary = if ($AgyBin) { "use $AgyBin" } elseif ($InstallAgy) { "install official CLI" } else { "skip" }
  $KeySummary = if ($ApiKey) { $ApiKey } else { "<existing config>" }

  Write-Host ""
  Write-Host ("  {0,-18} {1}" -f "Binary path:", $BinPath)
  Write-Host ("  {0,-18} {1} ({2})" -f "Config path:", $ConfigPath, $ConfigAction)
  Write-Host ("  {0,-18} http://{1}:{2}" -f "Server endpoint:", $BindHost, $Port)
  Write-Host ("  {0,-18} {1}" -f "API key:", $KeySummary)
  if ($WriteConfig) {
    Write-Host ("  {0,-18} concurrent={1}, rpm={2}, timeout={3}s" -f "Guardrails:", $MaxConcurrent, $RequestsPerMinute, $RequestTimeoutSecs)
  }
  Write-Host ("  {0,-18} {1}" -f "PATH update:", $PathSummary)
  Write-Host ("  {0,-18} {1}" -f "agy CLI:", $AgySummary)
  if ($HermesDir) {
    $HermesSummary = if ($UpdateHermesEnv) { "update $(Join-Path $HermesDir '.env')" } else { "skip" }
    Write-Host ("  {0,-18} {1}" -f "Hermes .env:", $HermesSummary)
  }
  Write-Host ""

  if (-not (Prompt-YesNo "Proceed with installation?" $true)) {
    Write-Host "Installation cancelled. No changes were made."
    exit 0
  }
}

# --------------------------------------------------------------------
# Step 5: Execute Installation
# --------------------------------------------------------------------
if ($Version -eq "latest") {
  $DownloadUrl = "https://github.com/$Repo/releases/latest/download/$Asset"
} else {
  $DownloadUrl = "https://github.com/$Repo/releases/download/$Version/$Asset"
}

Write-Section "Installing cli-to-api"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null

Write-Host "    Downloading $Asset..."
try {
  Invoke-WebRequest -Uri $DownloadUrl -OutFile $BinPath -UseBasicParsing
} catch {
  Write-Host "error: failed to download $DownloadUrl" -ForegroundColor Red
  Write-Host "If a prebuilt binary is not published yet for '$Version', build from source:"
  Write-Host "  cargo install --git https://github.com/$Repo"
  exit 1
}
Write-Host "    Installed: $BinPath" -ForegroundColor Green

# Update User PATH if selected
if (-not $InPath) {
  if ($AddToPath) {
    $NewPath = if ($UserPath.Trim()) { "$UserPath;$InstallDir" } else { $InstallDir }
    [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    $env:Path = "$env:Path;$InstallDir"
    Write-Host "    Added $InstallDir to your User PATH (restart terminal to pick up everywhere)." -ForegroundColor Green
  } else {
    Write-Host "    Note: add $InstallDir to your User PATH so 'cli-to-api' is available everywhere." -ForegroundColor Yellow
  }
}

# Install agy CLI if requested
if (-not $AgyBin -and $InstallAgy) {
  Write-Section "Installing Antigravity CLI (agy)"
  Invoke-RestMethod -Uri "https://antigravity.google/cli/install.ps1" | Invoke-Expression
  $FallbackAgy = Join-Path $env:LOCALAPPDATA "agy\bin\agy.exe"
  if (Test-Path $FallbackAgy) {
    $AgyBin = $FallbackAgy
  } else {
    $AgyCmd = Get-Command agy -ErrorAction SilentlyContinue
    if ($AgyCmd) { $AgyBin = $AgyCmd.Source }
  }
}

if (-not $AgyBin) {
  $AgyBin = "agy"
  Write-Host "    Warning: agy not found yet. Install it later with:" -ForegroundColor Yellow
  Write-Host "      irm https://antigravity.google/cli/install.ps1 | iex"
}

# Check agy authentication
if ((Test-Path $AgyBin) -or (Get-Command $AgyBin -ErrorAction SilentlyContinue)) {
  & $AgyBin login --status *> $null
  if ($LASTEXITCODE -eq 0) {
    Write-Host "==> agy authentication: OK" -ForegroundColor Green
  } else {
    Write-Host ""
    Write-Host "==> agy is not signed in yet." -ForegroundColor Yellow
    if (-not $NonInteractive) {
      if (Prompt-YesNo "    Sign in to agy now?" $true) {
        & $AgyBin login
        if ($LASTEXITCODE -ne 0) {
          Write-Host "    Warning: login did not complete. Run '$AgyBin login' later." -ForegroundColor Yellow
        }
      }
    }
  }
}

# Write config file if selected
$Utf8NoBom = New-Object System.Text.UTF8Encoding $false
if ($WriteConfig) {
  $HostToml = Escape-TomlString $BindHost
  $KeyToml = Escape-TomlString $ApiKey
  $AgyBinToml = Escape-TomlString $AgyBin
  $ConfigContent = @"
# Generated by cli-to-api setup.ps1

[server]
host = "$HostToml"
port = $Port
allow_non_localhost = $AllowNonLocalhost
api_key = "$KeyToml"
max_body_bytes = 2097152

[limits]
max_concurrent = $MaxConcurrent
requests_per_minute = $RequestsPerMinute
requests_per_hour = 200
requests_per_day = 1000
request_timeout_secs = $RequestTimeoutSecs
max_output_bytes = 4194304

[agy]
binary = "$AgyBinToml"
models = []
extra_args = []
"@
  [System.IO.File]::WriteAllText($ConfigPath, $ConfigContent + "`r`n", $Utf8NoBom)
  Write-Host "    Wrote config: $ConfigPath" -ForegroundColor Green
} else {
  Write-Host "    Kept existing config: $ConfigPath"
}

# Update Hermes .env if requested
if ($UpdateHermesEnv -and $HermesDir -and $ApiKey) {
  $EnvFile = Join-Path $HermesDir ".env"
  $Lines = if (Test-Path $EnvFile) {
    @(Get-Content $EnvFile | Where-Object { $_ -notmatch "^CLI_TO_API_KEY=" })
  } else {
    @()
  }
  $Lines += "CLI_TO_API_KEY=$ApiKey"
  [System.IO.File]::WriteAllText($EnvFile, ($Lines -join "`r`n") + "`r`n", $Utf8NoBom)
  Write-Host "    Updated $EnvFile" -ForegroundColor Green
}

# Verify setup
Write-Section "Running cli-to-api check"
try {
  & $BinPath check --config $ConfigPath
} catch {
  Write-Host "    Check reported an error; finish agy login and re-run check." -ForegroundColor Yellow
}

$ClientHost = if ($BindHost -in @("0.0.0.0", "::", "[::]")) { "127.0.0.1" } else { $BindHost }
$DisplayKey = if ($ApiKey) { $ApiKey } else { "<your-api-key>" }

Write-Host @"

====================================================================
  Next Steps: Connect Hermes Agent (Hermes is NOT installed by this script)
====================================================================

1. Add this line to %USERPROFILE%\.hermes\.env (or %LOCALAPPDATA%\hermes\.env):

   CLI_TO_API_KEY=$DisplayKey

2. Add this provider block to config.yaml in that same Hermes folder:

   model:
     default: gemini-4-neon
     provider: custom:cli-to-api
     base_url: http://${ClientHost}:$Port/v1

   custom_providers:
     - name: cli-to-api
       base_url: http://${ClientHost}:$Port/v1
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

   "$BinPath" serve --config "$ConfigPath"

4. Test Hermes:

   hermes status
   hermes chat -q "Reply with exactly: HERMES_OK" --oneshot -Q
====================================================================
"@
