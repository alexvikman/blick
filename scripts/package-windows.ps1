<#
.SYNOPSIS
    Package Blick for Windows (portable folder, optional WiX MSI installer, and blick:// URL scheme).

.EXAMPLE
    .\scripts\package-windows.ps1
    .\scripts\package-windows.ps1 -BuildMsi -MsiVersion 0.1.0 -MsiOut dist\Blick-0.1.0-windows-x86_64.msi
    .\scripts\package-windows.ps1 -RegisterUrlScheme
#>
param(
    [switch]$DebugBuild,
    [switch]$RegisterUrlScheme,
    [switch]$BuildMsi,
    [string]$MsiVersion = "",
    [string]$MsiOut = ""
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

if ($BuildMsi) {
    if ([string]::IsNullOrWhiteSpace($MsiVersion)) {
        $CargoToml = Get-Content (Join-Path $RootDir "Cargo.toml") -Raw
        if ($CargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
            $MsiVersion = $Matches[1]
        } else {
            $MsiVersion = "0.1.0"
        }
    }
    if ([string]::IsNullOrWhiteSpace($MsiOut)) {
        $MsiOut = Join-Path $RootDir "dist\Blick-$MsiVersion-windows-x86_64.msi"
    }
    $MsiParent = Split-Path -Parent $MsiOut
    if (-not [string]::IsNullOrWhiteSpace($MsiParent)) {
        New-Item -ItemType Directory -Force -Path $MsiParent | Out-Null
    }

    $IconPath = Join-Path $RootDir "dist\Blick.ico"
    Write-Host "==> Generating Windows installer icon: $IconPath..."
    python (Join-Path $RootDir "scripts\generate-ico.py") $IconPath
    if ($LASTEXITCODE -ne 0) {
        throw "generate-ico.py failed with exit code $LASTEXITCODE"
    }

    Write-Host "==> Building Windows MSI installer ($MsiVersion): $MsiOut..."
    wix build (Join-Path $RootDir "wix\blick.wxs") `
        -arch x64 `
        -ext WixToolset.UI.wixext `
        -ext WixToolset.Util.wixext `
        -d "Version=$MsiVersion" `
        -d "ExePath=$ExeDest" `
        -d "IconPath=$IconPath" `
        -d "LicensePath=$(Join-Path $RootDir 'LICENSE')" `
        -d "ReadmePath=$(Join-Path $RootDir 'README.md')" `
        -o $MsiOut
    if ($LASTEXITCODE -ne 0) {
        throw "wix build failed with exit code $LASTEXITCODE"
    }
    Write-Host "==> Built Windows MSI installer: $MsiOut"
}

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
