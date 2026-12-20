# JIMPEE Zero-Hassle Virtual Audio Driver Installer
# Automatically checks for virtual audio endpoints and installs signed VB-Audio Virtual Cable if needed.

$ErrorActionPreference = 'Stop'

Write-Output "Checking existing Windows virtual audio endpoints..."
$existing = Get-PnpDevice -Class MEDIA -Status OK -ErrorAction SilentlyContinue |
    Where-Object { $_.FriendlyName -match 'JIMPEE|VB-Audio|Virtual Audio|Sonar' }

if ($existing) {
    Write-Output "Virtual audio driver already present: $($existing[0].FriendlyName)"
    exit 0
}

$workDir = Join-Path $env:TEMP "jimpee_driver_setup"
New-Item -ItemType Directory -Force -Path $workDir | Out-Null

$zipPath = Join-Path $workDir "VBCABLE_Driver_Pack.zip"
$url = "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack43.zip"

Write-Output "Downloading signed VB-Audio Virtual Cable driver pack..."
Invoke-WebRequest -Uri $url -OutFile $zipPath -UseBasicParsing

Write-Output "Extracting driver package..."
Expand-Archive -Path $zipPath -DestinationPath $workDir -Force

$setupExe = Join-Path $workDir "VBCABLE_Setup_x64.exe"
if (-not (Test-Path $setupExe)) {
    throw "Installer executable not found in downloaded archive."
}

Write-Output "Launching signed virtual audio driver installation (requires UAC confirmation)..."
$proc = Start-Process -FilePath $setupExe -ArgumentList "-i", "-h" -Verb RunAs -WindowStyle Hidden -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    throw "Driver installer exited with code $($proc.ExitCode)"
}

Write-Output "Virtual audio driver installed successfully!"
exit 0
