<#
.SYNOPSIS
    Package Blick for Windows (portable folder and optional blick:// URL scheme).

.EXAMPLE
    .\scripts\package-windows.ps1
    .\scripts\package-windows.ps1 -RegisterUrlScheme
#>
param(
    [switch]$DebugBuild,
    [switch]$RegisterUrlScheme
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$Profile = if ($DebugBuild) { "debug" } else { "release" }

Write-Host "==> Building blick-app ($Profile)..."
if ($DebugBuild) {
    cargo build --locked -p blick-app --manifest-path "$RootDir\Cargo.toml"
    $BinPath = Join-Path $RootDir "target\debug\blick-app.exe"
} else {
    cargo build --locked --release -p blick-app --manifest-path "$RootDir\Cargo.toml"
    $BinPath = Join-Path $RootDir "target\release\blick-app.exe"
}
if ($LASTEXITCODE -ne 0) {
    throw "cargo build failed with exit code $LASTEXITCODE"
}

$OutDir = Join-Path $RootDir "dist\Blick-Windows"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$ExeDest = Join-Path $OutDir "blick.exe"
Copy-Item -Force $BinPath $ExeDest
Copy-Item -Force (Join-Path $RootDir "README.md") (Join-Path $OutDir "README.md")
Copy-Item -Force (Join-Path $RootDir "LICENSE") (Join-Path $OutDir "LICENSE")

Write-Host "==> Packaged Windows bundle: $OutDir"

if ($RegisterUrlScheme) {
    Write-Host "==> Registering per-user blick:// URL scheme (HKCU)..."
    $BaseKey = "HKCU:\Software\Classes\blick"
    New-Item -Path $BaseKey -Force | Out-Null
    Set-ItemProperty -Path $BaseKey -Name "(Default)" -Value "URL:Blick Remote Desktop Protocol"
    Set-ItemProperty -Path $BaseKey -Name "URL Protocol" -Value ""

    $CmdKey = Join-Path $BaseKey "shell\open\command"
    New-Item -Path $CmdKey -Force | Out-Null
    Set-ItemProperty -Path $CmdKey -Name "(Default)" -Value "`"$ExeDest`" `"%1`""
    Write-Host "==> Registered blick:// -> $ExeDest"
}
