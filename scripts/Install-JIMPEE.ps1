$ErrorActionPreference = 'Stop'
$srcDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$installDir = Join-Path $env:LOCALAPPDATA 'JIMPEE\app'

Write-Host ""
Write-Host "  ==========================================" -ForegroundColor Cyan
Write-Host "       Installation de JIMPEE (Windows 11)  " -ForegroundColor Cyan
Write-Host "  ==========================================" -ForegroundColor Cyan
Write-Host ""

# Stop any running JIMPEE instance before updating files
Get-Process -Name jimpee -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 400

New-Item -ItemType Directory -Force -Path $installDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $installDir 'driver') | Out-Null

Write-Host "[1/3] Copie des fichiers dans $installDir ..." -ForegroundColor Gray
Copy-Item (Join-Path $srcDir 'jimpee.exe') (Join-Path $installDir 'jimpee.exe') -Force
if (Test-Path (Join-Path $srcDir 'jimpee_apo.dll')) {
    Copy-Item (Join-Path $srcDir 'jimpee_apo.dll') (Join-Path $installDir 'jimpee_apo.dll') -Force
}
if (Test-Path (Join-Path $srcDir 'driver')) {
    Copy-Item (Join-Path $srcDir 'driver\*') (Join-Path $installDir 'driver') -Recurse -Force
}

Write-Host "[2/3] Creation des raccourcis Bureau et Menu Demarrer ..." -ForegroundColor Gray
$exePath = Join-Path $installDir 'jimpee.exe'
$ws = New-Object -ComObject WScript.Shell

$desktopLink = Join-Path ([Environment]::GetFolderPath('Desktop')) 'JIMPEE.lnk'
$sc1 = $ws.CreateShortcut($desktopLink)
$sc1.TargetPath = $exePath
$sc1.WorkingDirectory = $installDir
$sc1.IconLocation = "$exePath,0"
$sc1.Description = 'JIMPEE — Audio Mixer, AI Noise Cancellation, Soundboard & Studio'
$sc1.Save()

$startMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
$startLink = Join-Path $startMenuDir 'JIMPEE.lnk'
$sc2 = $ws.CreateShortcut($startLink)
$sc2.TargetPath = $exePath
$sc2.WorkingDirectory = $installDir
$sc2.IconLocation = "$exePath,0"
$sc2.Description = 'JIMPEE — Audio Mixer, AI Noise Cancellation, Soundboard & Studio'
$sc2.Save()

# Always enable launch on Windows startup (per-user, no admin required)
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
New-ItemProperty -Path $runKey -Name 'JIMPEE' -Value "`"$exePath`"" -PropertyType String -Force | Out-Null

Write-Host "[3/3] Lancement de JIMPEE ..." -ForegroundColor Green
Start-Process explorer.exe -ArgumentList $exePath

Write-Host ""
Write-Host "  JIMPEE est installe ! Les futures mises a jour arriveront" -ForegroundColor Green
Write-Host "  automatiquement depuis GitHub directement dans l'application." -ForegroundColor Green
Write-Host ""
Start-Sleep -Seconds 2
