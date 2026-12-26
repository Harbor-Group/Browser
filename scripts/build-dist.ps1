param(
    [string]$OutputDir = "",
    [switch]$CopyCefRuntime
)

$ErrorActionPreference = "Stop"

$ClientRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$ParentRoot = Split-Path -Parent $ClientRoot

if (-not $OutputDir) {
    $ParentDist = Join-Path $ParentRoot "dist\windows"
    if (Test-Path -LiteralPath (Join-Path $ParentRoot "dist")) {
        $OutputDir = $ParentDist
    } else {
        $OutputDir = Join-Path $ClientRoot "dist\windows"
    }
} elseif (-not [IO.Path]::IsPathRooted($OutputDir)) {
    $OutputDir = Join-Path $ClientRoot $OutputDir
}

function Find-CefRuntime([string[]]$Roots) {
    foreach ($Root in $Roots) {
        if (-not $Root -or -not (Test-Path -LiteralPath $Root -PathType Container)) { continue }
        foreach ($Archive in (Get-ChildItem -LiteralPath $Root -Filter archive.json -File -Recurse -ErrorAction SilentlyContinue)) {
            $Dir = $Archive.DirectoryName
            if ((Test-Path -LiteralPath (Join-Path $Dir "libcef.lib")) -and
                (Test-Path -LiteralPath (Join-Path $Dir "libcef.dll"))) {
                return $Dir
            }
        }
    }
    return $null
}

$OriginalCefPath = $env:CEF_PATH
$CefRoots = @(
    $OriginalCefPath,
    (Join-Path $ClientRoot "cef_binaries"),
    (Join-Path $ParentRoot "cef_binaries")
)
$CefRuntime = Find-CefRuntime $CefRoots
if ($CefRuntime) {
    Write-Host "Using CEF runtime: $CefRuntime" -ForegroundColor Cyan
} else {
    $FallbackCache = Join-Path $ClientRoot "cef_binaries"
    New-Item -ItemType Directory -Force -Path $FallbackCache | Out-Null
    Write-Host "CEF runtime not found locally; cef-dll-sys will download into $FallbackCache" -ForegroundColor Yellow
}

Push-Location $ClientRoot
try {
    $env:CEF_PATH = if ($CefRuntime) { $CefRuntime } else { Join-Path $ClientRoot "cef_binaries" }

    Write-Host "Building harbor.dll (release, cef-runtime)..." -ForegroundColor Cyan
    cargo build --lib --release --features cef-runtime
    if ($LASTEXITCODE -ne 0) { throw "cargo build --lib failed with exit code $LASTEXITCODE" }

    Write-Host "Building harbor.exe (release)..." -ForegroundColor Cyan
    cargo build --bin harbor --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build --bin harbor failed with exit code $LASTEXITCODE" }

    if (-not $CefRuntime) {
        $CefRuntime = Find-CefRuntime @((Join-Path $ClientRoot "cef_binaries"))
    }
} finally {
    $env:CEF_PATH = $OriginalCefPath
    Pop-Location
}

$ReleaseDir = Join-Path $ClientRoot "target\release"
$HarborDll = Join-Path $ReleaseDir "harbor.dll"
$HarborLauncherExe = Join-Path $ReleaseDir "harbor.exe"
$HarborIco = Join-Path $ClientRoot "harbor.ico"

if (-not (Test-Path -LiteralPath $HarborDll)) {
    throw "Expected harbor.dll not found in $ReleaseDir"
}

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
Copy-Item -LiteralPath $HarborDll -Destination $OutputDir -Force
if (Test-Path -LiteralPath $HarborIco) {
    Copy-Item -LiteralPath $HarborIco -Destination $OutputDir -Force
}

$BootstrapExe = if ($CefRuntime) { Join-Path $CefRuntime "bootstrap.exe" } else { $null }
if ($BootstrapExe -and (Test-Path -LiteralPath $BootstrapExe)) {
    $OutExe = Join-Path $OutputDir "harbor.exe"
    Copy-Item -LiteralPath $BootstrapExe -Destination $OutExe -Force
    $IconScript = Join-Path $ParentRoot "scripts\set-launcher-icon.ps1"
    if ((Test-Path -LiteralPath $IconScript) -and (Test-Path -LiteralPath $HarborIco)) {
        & $IconScript -ExePath $OutExe -IconPath $HarborIco
    }
} elseif (Test-Path -LiteralPath $HarborLauncherExe) {
    Copy-Item -LiteralPath $HarborLauncherExe -Destination $OutputDir -Force
} else {
    throw "Neither CEF bootstrap.exe nor harbor.exe launcher was found."
}

$NeedsCefCopy = $CopyCefRuntime -or -not (Test-Path -LiteralPath (Join-Path $OutputDir "libcef.dll"))
if ($NeedsCefCopy -and $CefRuntime) {
    Write-Host "Copying CEF runtime files to $OutputDir..." -ForegroundColor Cyan
    Get-ChildItem -LiteralPath $CefRuntime -File | Where-Object {
        $_.Extension -in @(".dll", ".bin", ".json", ".pak", ".dat") -or $_.Name -eq "CREDITS.html"
    } | Copy-Item -Destination $OutputDir -Force
    Copy-Item -LiteralPath (Join-Path $CefRuntime "locales") -Destination $OutputDir -Recurse -Force
}

Write-Host "Built Harbor Windows bundle to: $OutputDir" -ForegroundColor Green
