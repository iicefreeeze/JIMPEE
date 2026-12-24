param(
    [string]$Version = "",
    [switch]$SkipTests
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $root

# GNU windres splits paths on spaces: build outside the project when its path contains one.
if (-not $env:CARGO_TARGET_DIR -and $root.Contains(' ')) {
    $env:CARGO_TARGET_DIR = Join-Path $env:LOCALAPPDATA 'jimpee-target'
}
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }

$cargoTomlPath = Join-Path $root 'Cargo.toml'
$cargoToml = Get-Content $cargoTomlPath -Raw

if (-not [string]::IsNullOrWhiteSpace($Version)) {
    $cleanVer = $Version.Trim().TrimStart('v', 'V')
    if ($cleanVer -notmatch '^\d+\.\d+\.\d+$') {
        throw "Invalid version '$Version'. Expected semantic version like 0.2.0"
    }
    $cargoToml = [regex]::Replace($cargoToml, '(?m)^version\s*=\s*"[^"]+"', "version = `"$cleanVer`"", 1)
    Set-Content -Path $cargoTomlPath -Value $cargoToml -NoNewline
    Write-Host "Updated workspace version to v$cleanVer in Cargo.toml" -ForegroundColor Cyan
}

$verMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
if (-not $verMatch.Success) { throw "Could not detect workspace version in Cargo.toml" }
$ver = $verMatch.Groups[1].Value

Write-Host ""
Write-Host "=== Packaging JIMPEE v$ver for GitHub Releases (iicefreeeze/JIMPEE) ===" -ForegroundColor Cyan

if (-not $SkipTests) {
    Write-Host "[1/5] Running full workspace test suite..." -ForegroundColor Yellow
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { throw "Workspace tests failed! Release aborted." }
}

Write-Host "[2/5] Building optimized release binaries (jimpee.exe + jimpee_apo.dll)..." -ForegroundColor Yellow
cargo build --release -p jimpee -p jimpee-apo
if ($LASTEXITCODE -ne 0) { throw "Release build failed!" }

$targetRelease = Join-Path $targetDir 'release'

$exeSrc = Join-Path $targetRelease 'jimpee.exe'
$dllSrc = Join-Path $targetRelease 'jimpee_apo.dll'
if (-not (Test-Path $exeSrc)) { throw "jimpee.exe not found at $exeSrc" }
if (-not (Test-Path $dllSrc)) { throw "jimpee_apo.dll not found at $dllSrc" }

Write-Host "[3/5] Syncing dist/ and assembling release bundle..." -ForegroundColor Yellow
New-Item -ItemType Directory -Force -Path (Join-Path $root 'dist') | Out-Null
Copy-Item $exeSrc (Join-Path $root 'dist\jimpee.exe') -Force
Copy-Item $dllSrc (Join-Path $root 'dist\jimpee_apo.dll') -Force

$releaseRoot = Join-Path $root 'release'
$stageDir = Join-Path $releaseRoot 'stage'
Remove-Item $stageDir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path (Join-Path $stageDir 'driver') | Out-Null

Copy-Item $exeSrc (Join-Path $stageDir 'jimpee.exe') -Force
Copy-Item $dllSrc (Join-Path $stageDir 'jimpee_apo.dll') -Force
Copy-Item (Join-Path $root 'driver\*.ps1') (Join-Path $stageDir 'driver') -Force
Copy-Item (Join-Path $root 'scripts\Install-JIMPEE.ps1') (Join-Path $stageDir 'Install-JIMPEE.ps1') -Force
Copy-Item (Join-Path $root 'scripts\Install-JIMPEE.cmd') (Join-Path $stageDir 'Install-JIMPEE.cmd') -Force

$readme = @"
JIMPEE v$ver — Installation rapide (Windows 11)
==============================================

1. Extrais tout le contenu de ce dossier ZIP.
2. Double-clique sur "Install-JIMPEE.cmd" (aucun droit admin requis).
   (Si Windows affiche "Windows a protege votre PC", clique sur
   "Informations complementaires" -> "Executer quand meme".)
3. JIMPEE cree ton raccourci Bureau et se lance automatiquement !

Mises a jour automatiques :
- A chaque ouverture, JIMPEE verifie automatiquement les nouvelles versions sur
  https://github.com/iicefreeeze/JIMPEE/releases
- En 1 clic, il se met a jour et redemarre sans jamais perdre tes reglages ni ta Soundboard.

Micro IA sans cable virtuel (optionnel) :
- Dans JIMPEE -> onglet Mic -> clique sur "Enable Direct Mic APO (No Cable)".
- Redemarre ton appel Discord : ton annulation de bruit IA, Noise Gate et Soundboard
  passent directement dans ton micro !
"@
Set-Content -Path (Join-Path $stageDir 'LISEZ-MOI.txt') -Value $readme -Encoding UTF8

Write-Host "[4/5] Creating JIMPEE-windows-x64.zip & SHA-256 checksum..." -ForegroundColor Yellow
$zipPath = Join-Path $releaseRoot 'JIMPEE-windows-x64.zip'
$shaPath = Join-Path $releaseRoot 'checksums.sha256'
Remove-Item $zipPath -Force -ErrorAction SilentlyContinue

Push-Location $stageDir
try {
    & tar.exe -a -c -f $zipPath *
    if ($LASTEXITCODE -ne 0) {
        Compress-Archive -Path (Join-Path $stageDir '*') -DestinationPath $zipPath -Force
    }
} finally {
    Pop-Location
}

$hash = (Get-FileHash -Algorithm SHA256 -Path $zipPath).Hash.ToLower()
Set-Content -Path $shaPath -Value "$hash  JIMPEE-windows-x64.zip" -Encoding Ascii

# Optional standalone Windows installer (.exe) via NSIS (if available)
$setupExePath = $null
$makensis = Get-Command makensis.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source
if (-not $makensis) {
    $w64Nsis = Join-Path $env:LOCALAPPDATA 'Programs\w64devkit\bin\makensis.exe'
    if (Test-Path $w64Nsis) { $makensis = $w64Nsis }
}
if ($makensis) {
    $nsiPath = Join-Path $root 'scripts\installer.nsi'
    $icoPath = Join-Path $root 'crates\jimpee-app\assets\jimpee.ico'
    $setupExePath = Join-Path $releaseRoot "JIMPEE-Setup-v$ver.exe"
    Write-Host "[4b/5] Building standalone Windows installer (JIMPEE-Setup-v$ver.exe)..." -ForegroundColor Yellow
    & $makensis "/DAPP_VERSION=$ver" "/DSTAGE_DIR=$stageDir" "/DICON_PATH=$icoPath" "/DOUT_FILE=$setupExePath" $nsiPath
    if ($LASTEXITCODE -ne 0) { throw "NSIS installer build failed!" }
    $setupHash = (Get-FileHash -Algorithm SHA256 -Path $setupExePath).Hash.ToLower()
    Add-Content -Path $shaPath -Value "$setupHash  JIMPEE-Setup-v$ver.exe" -Encoding Ascii
}

Remove-Item $stageDir -Recurse -Force -ErrorAction SilentlyContinue

$zipSizeMb = [math]::Round((Get-Item $zipPath).Length / 1MB, 2)
Write-Host "[5/5] Release package ready!" -ForegroundColor Green
Write-Host ""
Write-Host "  Version : v$ver" -ForegroundColor White
Write-Host "  ZIP     : $zipPath ($zipSizeMb MB)" -ForegroundColor White
if ($setupExePath -and (Test-Path $setupExePath)) {
    $setupSizeMb = [math]::Round((Get-Item $setupExePath).Length / 1MB, 2)
    Write-Host "  SETUP   : $setupExePath ($setupSizeMb MB)" -ForegroundColor White
}
Write-Host "  SHA-256 : $shaPath ($hash)" -ForegroundColor White
Write-Host ""
Write-Host "  Pour publier a tes amis :" -ForegroundColor Cyan
Write-Host "  1. Ouvre : https://github.com/iicefreeeze/JIMPEE/releases/new?tag=v$ver&title=JIMPEE+v$ver" -ForegroundColor Cyan
Write-Host "  2. Glisse-depose ces fichiers dans la zone 'Attach binaries' :" -ForegroundColor Cyan
Write-Host "       - JIMPEE-windows-x64.zip" -ForegroundColor Yellow
if ($setupExePath -and (Test-Path $setupExePath)) {
    Write-Host "       - JIMPEE-Setup-v$ver.exe" -ForegroundColor Yellow
}
Write-Host "       - checksums.sha256" -ForegroundColor Yellow
Write-Host "  3. Clique sur 'Publish release' !" -ForegroundColor Cyan
Write-Host ""
