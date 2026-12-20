$ErrorActionPreference = 'Stop'

# Self-elevate if not already Administrator
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    $argsList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"")
    $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $argsList -Verb RunAs -WindowStyle Hidden -Wait -PassThru
    exit $proc.ExitCode
}

$CLSID = "{7E3A8B14-5C2D-4F9A-9E11-4A8F2D6B3C01}"
$InstallDir = "C:\Program Files\JIMPEE"
$ProgramDataDir = "C:\ProgramData\JIMPEE"
$BackupFile = Join-Path $ProgramDataDir "apo_backup.json"

Write-Output "Removing JIMPEE Direct Mic APO..."

if (Test-Path $BackupFile) {
    $backup = Get-Content -Path $BackupFile -Raw | ConvertFrom-Json
    $fxRegPath = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture\$($backup.EndpointGuid)\FxProperties"
    if (Test-Path $fxRegPath) {
        foreach ($propName in @(
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},1",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},2",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},3",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},7",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},14",
            "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},15",
            "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5",
            "{d3993a3f-99c2-4402-b5ec-a92a0367664b},6",
            "{d3993a3f-99c2-4402-b5ec-a92a0367664b},7",
            "{b725f130-47ef-101a-a5f1-02608c9eebac},10"
        )) {
            Remove-ItemProperty -Path $fxRegPath -Name $propName -ErrorAction SilentlyContinue
        }
        if ($backup.OriginalFxProperties) {
            foreach ($p in $backup.OriginalFxProperties.PSObject.Properties) {
                if ($p.Value -ne $CLSID) {
                    if ($p.Value -is [System.Array]) {
                        Set-ItemProperty -Path $fxRegPath -Name $p.Name -Value $p.Value -Type MultiString -ErrorAction SilentlyContinue
                    } elseif ($p.Value -is [int] -or $p.Value -is [long]) {
                        Set-ItemProperty -Path $fxRegPath -Name $p.Name -Value ([int]$p.Value) -Type DWord -ErrorAction SilentlyContinue
                    } else {
                        Set-ItemProperty -Path $fxRegPath -Name $p.Name -Value ([string]$p.Value) -Type String -ErrorAction SilentlyContinue
                    }
                }
            }
        }
    }
    Remove-Item $BackupFile -Force -ErrorAction SilentlyContinue
}

Remove-ItemProperty -Path "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Audio" -Name "DisableProtectedAudioDG" -ErrorAction SilentlyContinue
Remove-Item -Path "HKLM:\SOFTWARE\Classes\CLSID\$CLSID" -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -Path "HKLM:\SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\$CLSID" -Recurse -Force -ErrorAction SilentlyContinue

Restart-Service -Name "Audiosrv" -Force
Start-Sleep -Milliseconds 700

Remove-Item -Path (Join-Path $InstallDir "jimpee_apo.dll") -Force -ErrorAction SilentlyContinue
Write-Output "JIMPEE Direct Mic APO uninstalled cleanly!"
exit 0
