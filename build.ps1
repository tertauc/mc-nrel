# Build a small release binary: cargo build + UPX packing.
# Output: dist/nrel-win-<arch>.exe
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = "target\release\nrel.exe"
$upx = (Get-Command upx -ErrorAction SilentlyContinue).Source
if (-not $upx) {
    $upx = Join-Path $env:USERPROFILE ".cache\upx\upx.exe"
    if (-not (Test-Path $upx)) {
        $dir = Split-Path $upx
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $zip = Join-Path $dir "upx.zip"
        Invoke-WebRequest -Uri "https://github.com/upx/upx/releases/download/v4.2.4/upx-4.2.4-win64.zip" -OutFile $zip
        Expand-Archive -Path $zip -DestinationPath $dir -Force
        Copy-Item (Join-Path $dir "upx-4.2.4-win64\upx.exe") $upx -Force
    }
}

if ($upx) {
    & $upx --lzma -9 $exe
} else {
    Write-Warning "UPX not found, skipped (cargo profile already strips symbols)."
}

$arch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    "X64" { "x86_64" }
    "Arm64" { "arm64" }
    "X86" { "x86" }
    "Arm" { "arm" }
    default { ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture).ToString().ToLower() }
}

$name = "nrel-win-$arch.exe"
New-Item -ItemType Directory -Force -Path dist | Out-Null
$dest = Join-Path "dist" $name
Copy-Item $exe $dest -Force
$size = (Get-Item $dest).Length
Write-Host "output: $dest ($size bytes)"
