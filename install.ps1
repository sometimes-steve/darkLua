# ==============================================================================
# DarkLua - Windows installer (PowerShell)
# ==============================================================================
# Installs the native Rust binary to %APPDATA%\DarkLua\bin\darklua.exe, adds it to the
# user PATH, enables the Steam CEF hook + background bridge, and runs diagnostics.
#
# Usage:   powershell -ExecutionPolicy Bypass -File .\install.ps1 [-FromSource] [-Binary <path>]
# ==============================================================================
[CmdletBinding()]
param(
    [switch]$FromSource,
    [string]$Binary = ""
)
$ErrorActionPreference = "Stop"

function Info($m)    { Write-Host "[DarkLua] $m" -ForegroundColor Cyan }
function Ok($m)      { Write-Host "[DarkLua] OK  $m" -ForegroundColor Green }
function Warn($m)    { Write-Host "[DarkLua] !   $m" -ForegroundColor Yellow }
function Fail($m)    { Write-Host "[DarkLua] ERR $m" -ForegroundColor Red; exit 1 }

$InstallDir = Join-Path $env:APPDATA "DarkLua\bin"
$Installed  = Join-Path $InstallDir "darklua.exe"
$ScriptDir  = Split-Path -Parent $MyInvocation.MyCommand.Path

Info "Checking Steam installation..."
$steam = $null
try { $steam = (Get-ItemProperty "HKCU:\Software\Valve\Steam" -ErrorAction Stop).SteamPath } catch {}
if (-not $steam) { $steam = Join-Path ${env:ProgramFiles(x86)} "Steam" }
if (Test-Path (Join-Path $steam "steam.exe")) { Ok "Steam detected: $steam" }
else { Warn "Steam was not found (looked in $steam)." }

# 1. Resolve the binary: explicit path, prebuilt next to the script, or build from source.
$Source = $null
if ($Binary -and (Test-Path $Binary)) { $Source = (Resolve-Path $Binary).Path }
if (-not $Source -and -not $FromSource) {
    foreach ($c in @("bin\darklua.exe", "darklua.exe")) {
        $p = Join-Path $ScriptDir $c
        if (Test-Path $p) { $Source = $p; Ok "Using prebuilt binary: $p"; break }
    }
}
if (-not $Source) {
    $manifest = Join-Path $ScriptDir "rust\Cargo.toml"
    if (-not (Test-Path $manifest)) { Fail "No binary found and no Rust source tree next to this script." }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
        if (Test-Path (Join-Path $cargoBin "cargo.exe")) { $env:PATH = "$cargoBin;$env:PATH" }
        else { Fail "Rust is required to build from source. Install it from https://rustup.rs (needs the MSVC C++ Build Tools)." }
    }
    Info "Building release binary with cargo..."
    & cargo build --manifest-path $manifest --release
    if ($LASTEXITCODE -ne 0) { Fail "cargo build failed." }
    $Source = Join-Path $ScriptDir "rust\target\release\darklua.exe"
    if (-not (Test-Path $Source)) { Fail "Build succeeded but $Source is missing." }
    Ok "Built $Source"
}

# 2. Stop a running bridge so the binary can be replaced.
if (Test-Path $Installed) {
    Info "Stopping any running DarkLua process before upgrading..."
    Get-Process -Name darklua -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $Installed } | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 500
}

# 3. Install.
New-Item -ItemType Directory -Force $InstallDir | Out-Null
Copy-Item -Force $Source $Installed
Unblock-File $Installed -ErrorAction SilentlyContinue
$GuiSource = Join-Path (Split-Path -Parent $Source) "darklua-gui.exe"
if (Test-Path $GuiSource) {
    Copy-Item -Force $GuiSource (Join-Path $InstallDir "darklua-gui.exe")
    Ok "Installed control panel: $(Join-Path $InstallDir 'darklua-gui.exe')"
}
Ok "Installed: $Installed"

# 4. Add to the user PATH (no admin needed).
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (($userPath -split ";") -notcontains $InstallDir) {
    [Environment]::SetEnvironmentVariable("Path", ($userPath.TrimEnd(";") + ";" + $InstallDir), "User")
    Ok "Added $InstallDir to your user PATH (open a new terminal to use 'darklua')."
}

# 5. Enable the Steam hook, start the bridge, reconcile licenses.
Info "Enabling Steam CEF hook and background bridge..."
& $Installed steam-hook enable
& $Installed ensure
Ok "Steam hook enabled; bridge will also start at login."

Info "Running diagnostics..."
& $Installed doctor
Write-Host ""
Ok (& $Installed --version)
Write-Host "Commands: darklua doctor | search <game> | status | config show | steam-hook restart"

if ([Environment]::UserInteractive -and $Host.Name -eq "ConsoleHost") {
    $r = Read-Host "Restart Steam now to activate the in-client UI? [y/N]"
    if ($r -match '^[Yy]') { & $Installed steam-hook restart; Ok "Steam restarted." }
}
