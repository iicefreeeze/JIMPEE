$ErrorActionPreference = 'Stop'
$srcDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$installDir = Join-Path $env:LOCALAPPDATA 'JIMPEE\app'
$srcExe = Join-Path $srcDir 'jimpee.exe'
$dstExe = Join-Path $installDir 'jimpee.exe'

Write-Host ""
Write-Host "  ==========================================" -ForegroundColor Cyan
Write-Host "       JIMPEE Installation (Windows 11)     " -ForegroundColor Cyan
Write-Host "  ==========================================" -ForegroundColor Cyan
Write-Host ""

if (-not (Test-Path -LiteralPath $srcExe -PathType Leaf)) {
    Write-Host "ERROR: jimpee.exe was not found next to Install-JIMPEE.ps1." -ForegroundColor Red
    Write-Host "Please extract the entire ZIP archive before running Install-JIMPEE.cmd." -ForegroundColor Yellow
    exit 1
}

# Politely wait for any running JIMPEE instance to exit (avoids forced Stop-Process AV triggers)
$running = @(Get-Process -Name jimpee -ErrorAction SilentlyContinue)
if ($running.Count -gt 0) {
    Write-Host "JIMPEE is currently running. Requesting graceful close..." -ForegroundColor Yellow
    foreach ($p in $running) {
        try { [void]$p.CloseMainWindow() } catch {}
    }
    for ($i = 0; $i -lt 15; $i++) {
        if (-not (Get-Process -Name jimpee -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Milliseconds 200
    }
}

# Retry cleanly if target jimpee.exe is still locked (e.g. minimized in system tray)
if (Test-Path -LiteralPath $dstExe -PathType Leaf) {
    $unlocked = $false
    for ($attempt = 1; $attempt -le 5; $attempt++) {
        try {
            $fs = [System.IO.File]::Open($dstExe, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
            $fs.Dispose()
            $unlocked = $true
            break
        } catch {
            Write-Host "JIMPEE is still running in the background (attempt $attempt/5)." -ForegroundColor Yellow
            Write-Host "Please right-click the JIMPEE tray icon and choose Quit, then wait..." -ForegroundColor Yellow
            Start-Sleep -Seconds 3
        }
    }
    if (-not $unlocked) {
        Write-Host "ERROR: Could not update jimpee.exe because it is still in use. Please quit JIMPEE and re-run." -ForegroundColor Red
        exit 1
    }
}

New-Item -ItemType Directory -Force -Path $installDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $installDir 'driver') | Out-Null

Write-Host "[1/3] Copying files to $installDir ..." -ForegroundColor Gray
Copy-Item -LiteralPath $srcExe -Destination $dstExe -Force
$srcDll = Join-Path $srcDir 'jimpee_apo.dll'
if (Test-Path -LiteralPath $srcDll -PathType Leaf) {
    Copy-Item -LiteralPath $srcDll -Destination (Join-Path $installDir 'jimpee_apo.dll') -Force
}
$srcDriverDir = Join-Path $srcDir 'driver'
if (Test-Path -LiteralPath $srcDriverDir -PathType Container) {
    Copy-Item -Path (Join-Path $srcDriverDir '*') -Destination (Join-Path $installDir 'driver') -Recurse -Force
}

Write-Host "[2/3] Creating Desktop and Start Menu shortcuts..." -ForegroundColor Gray
$exePath = $dstExe
$ws = New-Object -ComObject WScript.Shell
try {
    $desktopLink = Join-Path ([Environment]::GetFolderPath('Desktop')) 'JIMPEE.lnk'
    $sc1 = $ws.CreateShortcut($desktopLink)
    $sc1.TargetPath = $exePath
    $sc1.WorkingDirectory = $installDir
    $sc1.IconLocation = "$exePath,0"
    $sc1.Description = 'JIMPEE - Audio Mixer, AI Noise Cancellation, Soundboard & Studio'
    $sc1.Save()

    $startMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
    $startLink = Join-Path $startMenuDir 'JIMPEE.lnk'
    $sc2 = $ws.CreateShortcut($startLink)
    $sc2.TargetPath = $exePath
    $sc2.WorkingDirectory = $installDir
    $sc2.IconLocation = "$exePath,0"
    $sc2.Description = 'JIMPEE - Audio Mixer, AI Noise Cancellation, Soundboard & Studio'
    $sc2.Save()
} finally {
    [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($ws)
}

# Record install directory (Start with Windows is managed cleanly inside JIMPEE Settings, matching installer.nsi)
$appRegKey = 'HKCU:\Software\JIMPEE'
New-Item -Path $appRegKey -Force | Out-Null
Set-ItemProperty -LiteralPath $appRegKey -Name 'InstallDir' -Value $installDir -Type String

Write-Host "[3/3] Launching JIMPEE..." -ForegroundColor Green
Start-Process -FilePath $exePath -WorkingDirectory $installDir

Write-Host ""
Write-Host "  JIMPEE is installed! Future updates are checked automatically" -ForegroundColor Green
Write-Host "  from GitHub Releases directly inside the app." -ForegroundColor Green
Write-Host ""
Start-Sleep -Seconds 2
exit 0
