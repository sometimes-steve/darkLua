# Builds the Windows release package: dist\DarkLua-windows-x86_64.zip (+ SHA256SUMS.txt).
# Usage: powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$Dist = Join-Path $Root "dist"
$Stage = Join-Path $Dist "stage"

& cargo build --manifest-path (Join-Path $Root "rust\Cargo.toml") --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

Remove-Item -Recurse -Force $Stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $Stage "bin") | Out-Null
foreach ($b in "darklua.exe", "darklua-gui.exe") {
    Copy-Item (Join-Path $Root "rust\target\release\$b") (Join-Path $Stage "bin\$b")
}
foreach ($f in "install.ps1", "uninstall.ps1") {
    Copy-Item (Join-Path $Root $f) $Stage
}

$zip = Join-Path $Dist "DarkLua-windows-x86_64.zip"
Remove-Item -Force $zip -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $zip
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  DarkLua-windows-x86_64.zip" | Set-Content (Join-Path $Dist "SHA256SUMS.txt")
Remove-Item -Recurse -Force $Stage
Write-Host "Built $zip"
Write-Host "SHA-256: $hash"
