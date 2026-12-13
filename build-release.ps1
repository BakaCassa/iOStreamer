$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$winDir = Join-Path $root 'windows'
$distDir = Join-Path $root 'dist'

Write-Host "Building iOStreamer Release binaries..." -ForegroundColor Cyan
Push-Location $winDir
try {
    cargo build --release --all-targets
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

New-Item -ItemType Directory -Force -Path $distDir | Out-Null
Copy-Item -Force (Join-Path $winDir 'target\release\iostreamer.exe') (Join-Path $distDir 'iOStreamer.exe')
Copy-Item -Force (Join-Path $winDir 'target\release\demo_sender.exe') (Join-Path $distDir 'demo_sender.exe')

Write-Host "Done! Double-click to launch:" -ForegroundColor Green
Write-Host "  $distDir\iOStreamer.exe"
