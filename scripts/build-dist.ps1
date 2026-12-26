param(
    [string]$OutputDir = "",
    [string]$SignThumbprint = "",
    [switch]$DevSign,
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

function Find-SignTool {
    $Cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($Cmd) { return $Cmd.Source }
    $KitsBin = "C:\Program Files (x86)\Windows Kits\10\bin"
    if (Test-Path -LiteralPath $KitsBin) {
        $Found = Get-ChildItem -LiteralPath $KitsBin -Filter signtool.exe -Recurse -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -like "*\x64\*" } |
            Sort-Object FullName |
            Select-Object -Last 1
        if ($Found) { return $Found.FullName }
    }
    return $null
}

function Ensure-StoreTrusted([System.Security.Cryptography.X509Certificates.X509Certificate2]$Cert, [string]$StoreName) {
    $Store = New-Object System.Security.Cryptography.X509Certificates.X509Store($StoreName, "CurrentUser")
    $Store.Open("ReadWrite")
    try {
        $Existing = $Store.Certificates.Find("FindByThumbprint", $Cert.Thumbprint, $false)
        if ($Existing.Count -eq 0) {
            $Store.Add($Cert)
        }
    } finally {
        $Store.Close()
    }
}

function Ensure-DevCodeSignCert {
    $Now = Get-Date
    $Cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert -ErrorAction SilentlyContinue |
        Where-Object { $_.Subject -eq "CN=Harbor Browser Development" -and $_.NotAfter -gt $Now.AddDays(7) } |
        Sort-Object NotAfter -Descending |
        Select-Object -First 1
    if (-not $Cert) {
        Write-Host "Creating local dev code-signing cert (CN=Harbor Browser Development)..." -ForegroundColor Cyan
        $Cert = New-SelfSignedCertificate `
            -Type CodeSigningCert `
            -Subject "CN=Harbor Browser Development" `
            -FriendlyName "Harbor Browser Development" `
            -CertStoreLocation "Cert:\CurrentUser\My" `
            -NotAfter $Now.AddYears(3)
    }
    Ensure-StoreTrusted $Cert "Root"
    Ensure-StoreTrusted $Cert "TrustedPublisher"
    return $Cert.Thumbprint
}

if ($DevSign -and -not $SignThumbprint) {
    $SignThumbprint = Ensure-DevCodeSignCert
}

if ($SignThumbprint) {
    $SignTool = Find-SignTool
    if (-not $SignTool) { throw "signtool.exe not found. Install Windows 10/11 SDK." }
    # CEF bootstrap.exe requires harbor.exe, harbor.dll, chrome_elf.dll, and libcef.dll to share the same signer.
    $Targets = Get-ChildItem -LiteralPath $OutputDir -File | Where-Object { $_.Extension -in @(".exe", ".dll") }
    foreach ($Target in $Targets) {
        $TargetPath = $Target.FullName
        Write-Host "Signing $($Target.Name) ($SignThumbprint)..." -ForegroundColor Cyan
        & $SignTool sign /sha1 $SignThumbprint /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 $TargetPath | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "Timestamp server failed for $($Target.Name); signing without timestamp for local dev."
            & $SignTool sign /sha1 $SignThumbprint /fd SHA256 $TargetPath | Out-Null
            if ($LASTEXITCODE -ne 0) { throw "signtool failed for $($Target.Name) with exit code $LASTEXITCODE" }
        }
    }

    if ($CefRuntime) {
        $ArchiveJsonPath = Join-Path $CefRuntime "archive.json"
        $CefVer = "156.0.31"
        if (Test-Path -LiteralPath $ArchiveJsonPath) {
            $ArchiveMeta = Get-Content -LiteralPath $ArchiveJsonPath -Raw | ConvertFrom-Json
            if ($ArchiveMeta.name -match '^cef_binary_([^+]+)\+') {
                $CefVer = $Matches[1]
            }
        }
        $Hashes = @{}
        Get-ChildItem -LiteralPath $CefRuntime -File | Where-Object {
            $_.Extension -in @(".dll", ".bin", ".pak", ".dat") -or $_.Name -eq "vk_swiftshader_icd.json"
        } | ForEach-Object {
            $OutFile = Join-Path $OutputDir $_.Name
            if (Test-Path -LiteralPath $OutFile) {
                $Hashes[$_.Name] = (Get-FileHash -LiteralPath $OutFile -Algorithm SHA256).Hash.ToLowerInvariant()
            }
        }
        $Manifest = @{
            cef_version = $CefVer
            files = $Hashes
            expected_signer_thumbprint = $SignThumbprint
        } | ConvertTo-Json -Depth 4
        [IO.File]::WriteAllText((Join-Path $OutputDir "cef_integrity.json"), $Manifest, (New-Object Text.UTF8Encoding($false)))
        Write-Host "Updated cef_integrity.json with signed file hashes." -ForegroundColor Cyan
    }
}

Write-Host "Built Harbor Windows bundle to: $OutputDir" -ForegroundColor Green
