# ==============================================================================
# darkLua - Windows uninstaller (PowerShell)
# ==============================================================================
# Disables the Steam CEF hook, removes Startup-folder launchers, stops the bridge,
# removes the binary and PATH entry. Your settings/vault in %APPDATA%\darkLua remain.
# ==============================================================================
$ErrorActionPreference = "Continue"
$InstallDir = Join-Path $env:APPDATA "darkLua\bin"
$Installed  = Join-Path $InstallDir "darklua.exe"

Write-Host "[darkLua] Uninstalling darkLua..." -ForegroundColor Yellow

if (Test-Path $Installed) {
    & $Installed steam-hook disable
    & $Installed agent remove
}

$startup = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Startup"
foreach ($f in @("darklua-bridge.vbs", "darklua-ensure.vbs")) {
    Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $startup $f)
}

Get-Process -Name darklua, darklua-gui -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -like "$InstallDir*" } | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 500
Remove-Item -Force -ErrorAction SilentlyContinue $Installed, (Join-Path $InstallDir "darklua-gui.exe")

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath) {
    $kept = ($userPath -split ";") | Where-Object { $_ -and $_ -ne $InstallDir }
    [Environment]::SetEnvironmentVariable("Path", ($kept -join ";"), "User")
}

Write-Host "[darkLua] OK  darkLua uninstalled." -ForegroundColor Green
Write-Host "Your settings/vault remain in $env:APPDATA\darkLua (remove manually if desired)."
