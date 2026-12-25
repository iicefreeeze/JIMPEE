# JIMPEE Zero-Hassle Virtual Audio Driver Installer
# Automatically checks for virtual audio endpoints and installs Authenticode-verified VB-Audio Virtual Cable if needed.

$ErrorActionPreference = 'Stop'

Write-Output "Checking existing Windows virtual audio endpoints..."
$existing = @(Get-PnpDevice -Class MEDIA -Status OK -ErrorAction SilentlyContinue |
    Where-Object { $_.FriendlyName -match 'JIMPEE|VB-Audio|Virtual Audio|Sonar' })

if ($existing.Count -gt 0) {
    Write-Output "Virtual audio driver already present: $($existing[0].FriendlyName)"
    exit 0
}

# Ensure TLS 1.2 is enabled on Windows PowerShell 5.1
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$workDir = Join-Path $env:TEMP ("jimpee_driver_setup_" + [System.IO.Path]::GetRandomFileName())
New-Item -ItemType Directory -Force -Path $workDir | Out-Null

try {
    $zipPath = Join-Path $workDir "VBCABLE_Driver_Pack.zip"
    $url = "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack43.zip"

    Write-Output "Downloading signed VB-Audio Virtual Cable driver pack..."
    Invoke-WebRequest -Uri $url -OutFile $zipPath -UseBasicParsing -TimeoutSec 60

    if (-not (Test-Path -LiteralPath $zipPath -PathType Leaf) -or (Get-Item -LiteralPath $zipPath).Length -lt 1024) {
        throw "Downloaded virtual audio driver archive is missing or truncated."
    }

    Write-Output "Extracting driver package..."
    Expand-Archive -LiteralPath $zipPath -DestinationPath $workDir -Force

    $setupExe = Join-Path $workDir "VBCABLE_Setup_x64.exe"
    if (-not (Test-Path -LiteralPath $setupExe -PathType Leaf)) {
        throw "Installer executable not found in downloaded archive."
    }

    $setupItem = Get-Item -LiteralPath $setupExe -Force
    if (($setupItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing to execute symbolic link / reparse point: $setupExe"
    }

    # Verify Authenticode digital signature and publisher BEFORE elevating
    Write-Output "Verifying VB-Audio Authenticode signature..."
    $sig = Get-AuthenticodeSignature -LiteralPath $setupExe
    if (-not $sig -or $sig.Status -ne 'Valid') {
        $sigStatus = if ($sig) { $sig.Status } else { 'Missing' }
        throw "Refusing to run virtual driver installer: invalid Authenticode signature ($sigStatus)."
    }
    $subject = if ($sig.SignerCertificate) { $sig.SignerCertificate.Subject } else { '' }
    if ($subject -notmatch 'VB-AUDIO') {
        throw "Refusing to run virtual driver installer: unexpected certificate publisher '$subject'."
    }

    Write-Output "Launching verified virtual audio driver installation (requires UAC confirmation)..."
    $proc = Start-Process -FilePath $setupExe -ArgumentList "-i", "-h" -Verb RunAs -WindowStyle Hidden -Wait -PassThru
    if (-not $proc) {
        throw "Driver installer process failed to launch."
    }
    if ($proc.ExitCode -ne 0) {
        throw "Driver installer exited with code $($proc.ExitCode)"
    }

    Write-Output "Virtual audio driver installed successfully!"
    exit 0
} finally {
    if (Test-Path -LiteralPath $workDir) {
        Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
