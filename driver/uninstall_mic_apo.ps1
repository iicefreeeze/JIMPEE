$ErrorActionPreference = 'Stop'

$GuidRegex = '^\{[0-9a-fA-F\-]{36}\}$'
$PropKeyRegex = '^\{[0-9a-fA-F\-]{36}\},\d+$'

function Quote-NativeArg([string]$Arg) {
    if ($null -eq $Arg) { return '""' }
    $escaped = $Arg -replace '(\\*)"', '$1$1\"'
    $escaped = $escaped -replace '(\\+)$', '$1$1'
    return '"' + $escaped + '"'
}

function Assert-NotReparsePoint([string]$Path) {
    if (Test-Path -LiteralPath $Path) {
        $item = Get-Item -LiteralPath $Path -Force
        if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing to operate on reparse point / symbolic link: $Path"
        }
    }
}

if ([string]::IsNullOrWhiteSpace($PSCommandPath) -or $PSCommandPath -match '["\x00-\x1F]') {
    throw "Invalid script path."
}
Assert-NotReparsePoint $PSCommandPath

# Self-elevate if not already Administrator
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    $argsList = @(
        "-NoProfile",
        "-ExecutionPolicy", "Bypass",
        "-File", (Quote-NativeArg $PSCommandPath)
    )
    $psExe = Join-Path $env:SystemRoot "System32\WindowsPowerShell\v1.0\powershell.exe"
    $proc = Start-Process -FilePath $psExe -ArgumentList $argsList -Verb RunAs -WindowStyle Hidden -Wait -PassThru
    if (-not $proc) {
        throw "Failed to start elevated uninstaller process."
    }
    exit $proc.ExitCode
}

$CLSID = "{7E3A8B14-5C2D-4F9A-9E11-4A8F2D6B3C01}"
$InstallDir = Join-Path $env:ProgramFiles "JIMPEE"
$ProgramDataDir = Join-Path $env:ProgramData "JIMPEE"
$InstalledDll = Join-Path $InstallDir "jimpee_apo.dll"
$BackupFile = Join-Path $ProgramDataDir "apo_backup.json"

$FxSlotsToClear = @(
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
    "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5",
    "{b725f130-47ef-101a-a5f1-02608c9eebac},10"
)

Write-Output "Removing JIMPEE Direct Mic APO..."

$backup = $null
Assert-NotReparsePoint $BackupFile
if (Test-Path -LiteralPath $BackupFile) {
    $backup = Get-Content -LiteralPath $BackupFile -Raw | ConvertFrom-Json

    if (-not $backup.EndpointGuid -or ($backup.EndpointGuid -notmatch $GuidRegex)) {
        throw "Refusing to restore FxProperties: invalid EndpointGuid in apo_backup.json."
    }

    $fxSubKey = "SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture\$($backup.EndpointGuid)\FxProperties"
    if (Test-Path -LiteralPath "HKLM:\$fxSubKey") {
        $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($fxSubKey, $true)
        if ($key) {
            try {
                foreach ($propName in $FxSlotsToClear) {
                    try { $key.DeleteValue($propName, $false) } catch {}
                }

                if ($backup.OriginalFxProperties) {
                    foreach ($p in $backup.OriginalFxProperties.PSObject.Properties) {
                        $propName = $p.Name
                        if ($propName -notmatch $PropKeyRegex) { continue }
                        $entry = $p.Value
                        if ($null -eq $entry) { continue }

                        if ($entry -is [PSCustomObject] -and $entry.PSObject.Properties['Kind']) {
                            $kindStr = [string]$entry.Kind
                            $data = $entry.Data
                            switch ($kindStr) {
                                "Binary" {
                                    $bytes = if ([string]::IsNullOrEmpty([string]$data)) { New-Object byte[] 0 } else { [Convert]::FromBase64String([string]$data) }
                                    $key.SetValue($propName, $bytes, [Microsoft.Win32.RegistryValueKind]::Binary)
                                }
                                "MultiString" {
                                    $filtered = @($data | ForEach-Object { [string]$_ } | Where-Object { $_ -ine $CLSID })
                                    if ($filtered.Count -gt 0) {
                                        $key.SetValue($propName, [string[]]$filtered, [Microsoft.Win32.RegistryValueKind]::MultiString)
                                    }
                                }
                                "DWord" {
                                    $key.SetValue($propName, [int]$data, [Microsoft.Win32.RegistryValueKind]::DWord)
                                }
                                "QWord" {
                                    $key.SetValue($propName, [long]$data, [Microsoft.Win32.RegistryValueKind]::QWord)
                                }
                                "ExpandString" {
                                    $strVal = [string]$data
                                    if ($strVal -ine $CLSID) {
                                        $key.SetValue($propName, $strVal, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                                    }
                                }
                                default {
                                    $strVal = [string]$data
                                    if ($strVal -ine $CLSID) {
                                        $key.SetValue($propName, $strVal, [Microsoft.Win32.RegistryValueKind]::String)
                                    }
                                }
                            }
                        } else {
                            # Legacy v1 backup compatibility
                            if ($entry -is [System.Array]) {
                                $filtered = @($entry | ForEach-Object { [string]$_ } | Where-Object { $_ -ine $CLSID })
                                if ($filtered.Count -gt 0) {
                                    $key.SetValue($propName, [string[]]$filtered, [Microsoft.Win32.RegistryValueKind]::MultiString)
                                }
                            } elseif ($entry -is [int] -or $entry -is [long]) {
                                $key.SetValue($propName, [int]$entry, [Microsoft.Win32.RegistryValueKind]::DWord)
                            } else {
                                $strVal = [string]$entry
                                if ($strVal -ine $CLSID) {
                                    $key.SetValue($propName, $strVal, [Microsoft.Win32.RegistryValueKind]::String)
                                }
                            }
                        }
                    }
                }
            } finally {
                $key.Dispose()
            }
        }
    }
    Remove-Item -LiteralPath $BackupFile -Force -ErrorAction SilentlyContinue
}

# Restore DisableProtectedAudioDG only if JIMPEE enabled it (preserves third-party APO tools like Equalizer APO)
$audioSubKey = "SOFTWARE\Microsoft\Windows\CurrentVersion\Audio"
$audioKey = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($audioSubKey, $true)
if ($audioKey) {
    try {
        if ($backup -and $backup.PSObject.Properties['OriginalDisableProtectedAudioDG'] -and $backup.OriginalDisableProtectedAudioDG) {
            $origDpa = $backup.OriginalDisableProtectedAudioDG
            if ($origDpa.Existed) {
                $kind = [Microsoft.Win32.RegistryValueKind]::DWord
                if ($origDpa.Kind) {
                    $kind = [Enum]::Parse([Microsoft.Win32.RegistryValueKind], [string]$origDpa.Kind)
                }
                $val = switch ($kind.ToString()) {
                    "DWord" { [int]$origDpa.Data }
                    "QWord" { [long]$origDpa.Data }
                    default { [string]$origDpa.Data }
                }
                $audioKey.SetValue("DisableProtectedAudioDG", $val, $kind)
            } else {
                try { $audioKey.DeleteValue("DisableProtectedAudioDG", $false) } catch {}
            }
        } else {
            try { $audioKey.DeleteValue("DisableProtectedAudioDG", $false) } catch {}
        }
    } finally {
        $audioKey.Dispose()
    }
}

Remove-Item -LiteralPath "HKLM:\SOFTWARE\Classes\CLSID\$CLSID" -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath "HKLM:\SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\$CLSID" -Recurse -Force -ErrorAction SilentlyContinue

# Restart AudioEndpointBuilder + Audiosrv and wait until Audiosrv is Running
Stop-Service -Name "Audiosrv" -Force -ErrorAction SilentlyContinue
Restart-Service -Name "AudioEndpointBuilder" -Force -ErrorAction SilentlyContinue
Start-Service -Name "Audiosrv" -ErrorAction SilentlyContinue

$deadline = (Get-Date).AddSeconds(10)
$audioRunning = $false
while ((Get-Date) -lt $deadline) {
    $svc = Get-Service -Name "Audiosrv" -ErrorAction SilentlyContinue
    if ($svc -and $svc.Status -eq [System.ServiceProcess.ServiceControllerStatus]::Running) {
        $audioRunning = $true
        break
    }
    if ($svc -and $svc.Status -eq [System.ServiceProcess.ServiceControllerStatus]::Stopped) {
        Start-Service -Name "Audiosrv" -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 350
}
if (-not $audioRunning) {
    Write-Warning "Audiosrv did not reach Running state within 10 seconds."
}

# Retry deleting jimpee_apo.dll while audiodg.exe releases its handle
Assert-NotReparsePoint $InstalledDll
if (Test-Path -LiteralPath $InstalledDll) {
    $removed = $false
    for ($attempt = 0; $attempt -lt 10; $attempt++) {
        try {
            Remove-Item -LiteralPath $InstalledDll -Force
            $removed = $true
            break
        } catch {
            Start-Sleep -Milliseconds 300
        }
    }
    if (-not $removed) {
        Write-Warning "jimpee_apo.dll is still locked by Windows Audio; it will be removable after reboot."
    }
}

Write-Output "JIMPEE Direct Mic APO uninstalled cleanly!"
exit 0
