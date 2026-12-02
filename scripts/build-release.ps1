# Builds the Windows release package: dist\MacLua-windows-x86_64.zip (+ SHA256SUMS.txt).
# Usage: powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$Dist = Join-Path $Root "dist"
$Stage = Join-Path $Dist "stage"

& cargo build --manifest-path (Join-Path $Root "rust\Cargo.toml") --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

Remove-Item -Recurse -Force $Stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $Stage "bin") | Out-Null
Copy-Item (Join-Path $Root "rust\target\release\maclua.exe") (Join-Path $Stage "bin\maclua.exe")
foreach ($f in "install.ps1", "uninstall.ps1", "README.md", "LICENSE", "CHANGELOG.md") {
    Copy-Item (Join-Path $Root $f) $Stage
}

$zip = Join-Path $Dist "MacLua-windows-x86_64.zip"
Remove-Item -Force $zip -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $zip
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  MacLua-windows-x86_64.zip" | Set-Content (Join-Path $Dist "SHA256SUMS.txt")
Remove-Item -Recurse -Force $Stage
Write-Host "Built $zip"
Write-Host "SHA-256: $hash"
