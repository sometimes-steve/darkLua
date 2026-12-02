# ==============================================================================
# MacLua - Windows uninstaller (PowerShell)
# ==============================================================================
# Disables the Steam CEF hook, removes Startup-folder launchers, stops the bridge,
# removes the binary and PATH entry. Your settings/vault in %APPDATA%\MacLua remain.
# ==============================================================================
$ErrorActionPreference = "Continue"
$InstallDir = Join-Path $env:APPDATA "MacLua\bin"
$Installed  = Join-Path $InstallDir "maclua.exe"

Write-Host "[MacLua] Uninstalling MacLua..." -ForegroundColor Yellow

if (Test-Path $Installed) {
    & $Installed steam-hook disable
    & $Installed agent remove
}

$startup = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Startup"
foreach ($f in @("dev.maclua.bridge.vbs", "com.maclua.ensure.vbs")) {
    Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $startup $f)
}

Get-Process -Name maclua -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq $Installed } | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 500
Remove-Item -Force -ErrorAction SilentlyContinue $Installed

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath) {
    $kept = ($userPath -split ";") | Where-Object { $_ -and $_ -ne $InstallDir }
    [Environment]::SetEnvironmentVariable("Path", ($kept -join ";"), "User")
}

Write-Host "[MacLua] OK  MacLua uninstalled." -ForegroundColor Green
Write-Host "Your settings/vault remain in $env:APPDATA\MacLua (remove manually if desired)."
