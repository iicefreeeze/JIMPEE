param(
    [string]$Version = "",
    [switch]$SkipTests,
    [switch]$RequireInstaller,
    [switch]$Locked
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $root

$cargoTomlPath = Join-Path $root 'Cargo.toml'
$cargoToml = Get-Content -LiteralPath $cargoTomlPath -Raw
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

if (-not [string]::IsNullOrWhiteSpace($Version)) {
    $cleanVer = $Version.Trim().TrimStart('v', 'V')
    if ($cleanVer -notmatch '^\d+\.\d+\.\d+$') {
        throw "Invalid version '$Version'. Expected semantic version like 0.2.0"
    }
    $pkgPattern = '(?ms)(^\[workspace\.package\][^\[]*?^version\s*=\s*")[^"]+(")'
    if (-not [regex]::IsMatch($cargoToml, $pkgPattern)) {
        throw "Could not locate [workspace.package] version in Cargo.toml"
    }
    $cargoToml = [regex]::Replace($cargoToml, $pkgPattern, ('${1}' + $cleanVer + '${2}'), 1)
    [System.IO.File]::WriteAllText($cargoTomlPath, $cargoToml, $utf8NoBom)
    Write-Host "Updated [workspace.package] version to v$cleanVer in Cargo.toml" -ForegroundColor Cyan
}

$verMatch = [regex]::Match($cargoToml, '(?ms)^\[workspace\.package\][^\[]*?^version\s*=\s*"([^"]+)"')
if (-not $verMatch.Success) { throw "Could not detect [workspace.package] version in Cargo.toml" }
$ver = $verMatch.Groups[1].Value

Write-Host ""
Write-Host "=== Packaging JIMPEE v$ver for GitHub Releases (iicefreeeze/JIMPEE) ===" -ForegroundColor Cyan

$cargoExtra = @()
if ($Locked) { $cargoExtra += "--locked" }

if (-not $SkipTests) {
    Write-Host "[1/5] Running full workspace test suite..." -ForegroundColor Yellow
    & cargo test --workspace @cargoExtra
    if ($LASTEXITCODE -ne 0) { throw "Workspace tests failed! Release aborted." }
}

Write-Host "[2/5] Building optimized release binaries (jimpee.exe + jimpee_apo.dll)..." -ForegroundColor Yellow
& cargo build --release @cargoExtra -p jimpee -p jimpee-apo
if ($LASTEXITCODE -ne 0) { throw "Release build failed!" }

# Dynamically resolve Cargo target directory (respects CARGO_TARGET_DIR and workspace metadata)
$targetDir = $null
if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    $targetDir = $env:CARGO_TARGET_DIR
} else {
    $metaJson = & cargo metadata --format-version 1 --no-deps
    if ($LASTEXITCODE -eq 0 -and $metaJson) {
        $meta = $metaJson | ConvertFrom-Json
        if ($meta.target_directory) {
            $targetDir = $meta.target_directory
        }
    }
}
if ([string]::IsNullOrWhiteSpace($targetDir)) {
    $targetDir = Join-Path $root 'target'
}
$targetRelease = Join-Path $targetDir 'release'

$exeSrc = Join-Path $targetRelease 'jimpee.exe'
$dllSrc = Join-Path $targetRelease 'jimpee_apo.dll'
if (-not (Test-Path -LiteralPath $exeSrc)) { throw "jimpee.exe not found at $exeSrc" }
if (-not (Test-Path -LiteralPath $dllSrc)) { throw "jimpee_apo.dll not found at $dllSrc" }

Write-Host "[3/5] Syncing dist/ and assembling release bundle..." -ForegroundColor Yellow
New-Item -ItemType Directory -Force -Path (Join-Path $root 'dist') | Out-Null
Copy-Item -LiteralPath $exeSrc -Destination (Join-Path $root 'dist\jimpee.exe') -Force
Copy-Item -LiteralPath $dllSrc -Destination (Join-Path $root 'dist\jimpee_apo.dll') -Force

$releaseRoot = Join-Path $root 'release'
$stageDir = Join-Path $releaseRoot 'stage'
Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path (Join-Path $stageDir 'driver') | Out-Null

$zipPath = Join-Path $releaseRoot 'JIMPEE-windows-x64.zip'
$shaPath = Join-Path $releaseRoot 'checksums.sha256'
$setupExePath = $null
$checksumLines = New-Object System.Collections.Generic.List[string]

try {
    Copy-Item -LiteralPath $exeSrc -Destination (Join-Path $stageDir 'jimpee.exe') -Force
    Copy-Item -LiteralPath $dllSrc -Destination (Join-Path $stageDir 'jimpee_apo.dll') -Force
    Copy-Item -Path (Join-Path $root 'driver\*.ps1') -Destination (Join-Path $stageDir 'driver') -Force
    Copy-Item -LiteralPath (Join-Path $root 'scripts\Install-JIMPEE.ps1') -Destination (Join-Path $stageDir 'Install-JIMPEE.ps1') -Force
    Copy-Item -LiteralPath (Join-Path $root 'scripts\Install-JIMPEE.cmd') -Destination (Join-Path $stageDir 'Install-JIMPEE.cmd') -Force

    $readme = @"
JIMPEE v$ver - Quick Install (Windows 11)
=========================================

1. Extract ALL files from this ZIP archive into a folder.
2. Double-click "Install-JIMPEE.cmd" (no admin rights required).
   (If Windows SmartScreen appears, click "More info" -> "Run anyway".)
3. JIMPEE creates Desktop & Start Menu shortcuts and launches automatically!

Automatic updates:
- On launch, JIMPEE checks for new releases at:
  https://github.com/iicefreeeze/JIMPEE/releases
- Updates verify SHA-256 checksums automatically and keep all settings & Soundboard clips.

Direct Mic APO (no virtual cable, optional):
- Open JIMPEE -> Mic tab -> click "Enable Direct Mic APO (No Cable)".
- Restart your Discord/OBS voice session: AI Noise Cancellation, Noise Gate, EQ,
  and Soundboard audio run directly on your physical microphone!
"@
    [System.IO.File]::WriteAllText((Join-Path $stageDir 'README-INSTALL.txt'), $readme, $utf8NoBom)

    Write-Host "[4/5] Creating JIMPEE-windows-x64.zip & SHA-256 checksums..." -ForegroundColor Yellow
    Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue

    $sysTar = Join-Path $env:SystemRoot 'System32\tar.exe'
    $tarOk = $false
    Push-Location $stageDir
    try {
        if (Test-Path -LiteralPath $sysTar) {
            & $sysTar -a -c -f $zipPath *
            if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $zipPath)) {
                $tarOk = $true
            }
        }
        if (-not $tarOk) {
            Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
            Compress-Archive -Path (Join-Path $stageDir '*') -DestinationPath $zipPath -Force
        }
    } finally {
        Pop-Location
    }

    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash.ToLowerInvariant()
    $checksumLines.Add("$hash  JIMPEE-windows-x64.zip") | Out-Null

    # Standalone Windows installer (.exe) via NSIS
    $makensis = $null
    $cmdNsis = Get-Command makensis.exe -ErrorAction SilentlyContinue
    if ($cmdNsis) {
        $makensis = $cmdNsis.Source
    }
    if (-not $makensis) {
        foreach ($candidate in @(
            'C:\Program Files (x86)\NSIS\makensis.exe',
            'C:\Program Files\NSIS\makensis.exe',
            (Join-Path $env:LOCALAPPDATA 'Programs\w64devkit\bin\makensis.exe')
        )) {
            if (Test-Path -LiteralPath $candidate) {
                $makensis = $candidate
                break
            }
        }
    }

    if ($makensis) {
        $nsiPath = Join-Path $root 'scripts\installer.nsi'
        $icoPath = Join-Path $root 'crates\jimpee-app\assets\jimpee.ico'
        $setupExePath = Join-Path $releaseRoot "JIMPEE-Setup-v$ver.exe"
        Write-Host "[4b/5] Building standalone Windows installer (JIMPEE-Setup-v$ver.exe)..." -ForegroundColor Yellow
        & $makensis "/DAPP_VERSION=$ver" "/DSTAGE_DIR=$stageDir" "/DICON_PATH=$icoPath" "/DOUT_FILE=$setupExePath" $nsiPath
        if ($LASTEXITCODE -ne 0) { throw "NSIS installer build failed!" }
        $setupHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $setupExePath).Hash.ToLowerInvariant()
        $checksumLines.Add("$setupHash  JIMPEE-Setup-v$ver.exe") | Out-Null
    } elseif ($RequireInstaller) {
        throw "NSIS (makensis.exe) was not found and -RequireInstaller was specified."
    } else {
        Write-Warning "NSIS (makensis.exe) not found; skipping standalone JIMPEE-Setup-v$ver.exe build."
    }

    # Write LF-terminated checksums.sha256 (compatible with Windows updater & Unix sha256sum -c)
    [System.IO.File]::WriteAllText($shaPath, (($checksumLines -join "`n") + "`n"), $utf8NoBom)
} finally {
    Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
}

$zipSizeMb = [math]::Round((Get-Item -LiteralPath $zipPath).Length / 1MB, 2)
Write-Host "[5/5] Release package ready!" -ForegroundColor Green
Write-Host ""
Write-Host "  Version : v$ver" -ForegroundColor White
Write-Host "  ZIP     : $zipPath ($zipSizeMb MB)" -ForegroundColor White
if ($setupExePath -and (Test-Path -LiteralPath $setupExePath)) {
    $setupSizeMb = [math]::Round((Get-Item -LiteralPath $setupExePath).Length / 1MB, 2)
    Write-Host "  SETUP   : $setupExePath ($setupSizeMb MB)" -ForegroundColor White
}
Write-Host "  SHA-256 : $shaPath ($hash)" -ForegroundColor White
Write-Host ""
