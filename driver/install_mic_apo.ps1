param(
    [Parameter(Mandatory = $true)]
    [string]$DeviceId,
    [Parameter(Mandatory = $true)]
    [string]$DllSourcePath
)

$ErrorActionPreference = 'Stop'

# Self-elevate with a single UAC prompt if not already Administrator
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    $argsList = @(
        "-NoProfile", "-ExecutionPolicy", "Bypass",
        "-File", "`"$PSCommandPath`"",
        "-DeviceId", "`"$DeviceId`"",
        "-DllSourcePath", "`"$DllSourcePath`""
    )
    $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $argsList -Verb RunAs -WindowStyle Hidden -Wait -PassThru
    exit $proc.ExitCode
}

$CLSID = "{7E3A8B14-5C2D-4F9A-9E11-4A8F2D6B3C01}"
$InstallDir = "C:\Program Files\JIMPEE"
$ProgramDataDir = "C:\ProgramData\JIMPEE"
$InstalledDll = Join-Path $InstallDir "jimpee_apo.dll"
$IpcFile = Join-Path $ProgramDataDir "mic_dsp_ipc.bin"
$BackupFile = Join-Path $ProgramDataDir "apo_backup.json"
$TraceFile = Join-Path $ProgramDataDir "apo_trace.log"
$DiagFile = Join-Path $ProgramDataDir "apo_install_diag.log"

$diagLines = New-Object System.Collections.Generic.List[string]
function Log-Diag([string]$msg) {
    $line = ("[{0}] {1}" -f (Get-Date -Format "HH:mm:ss.fff"), $msg)
    $diagLines.Add($line) | Out-Null
    Write-Output $line
}

if ($DeviceId -match '(\{[0-9a-fA-F\-]{36}\})$') {
    $EndpointGuid = $Matches[1]
} else {
    throw "Invalid WASAPI capture device ID format: $DeviceId"
}

Log-Diag "Installing JIMPEE Direct Mic APO onto capture device $EndpointGuid..."

# 1. Copy jimpee_apo.dll to Program Files (readable by audiodg.exe LOCAL SERVICE)
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
New-Item -ItemType Directory -Force -Path $ProgramDataDir | Out-Null

if (Test-Path $InstalledDll) {
    try {
        [System.IO.File]::OpenWrite($InstalledDll).Close()
    } catch {
        Stop-Service -Name "Audiosrv" -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 700
    }
}

Copy-Item -Path $DllSourcePath -Destination $InstalledDll -Force
& icacls $InstallDir /grant "*S-1-5-19:(OI)(CI)RX" /grant "*S-1-5-32-545:(OI)(CI)RX" /Q | Out-Null

# 2. Initialize cross-session shared memory IPC files with Users + LOCAL SERVICE read/write ACL
$SbIpcFile = Join-Path $ProgramDataDir "soundboard_ipc.bin"
if (-not (Test-Path $IpcFile)) {
    [System.IO.File]::WriteAllBytes($IpcFile, (New-Object byte[] 4096))
}
if (-not (Test-Path $SbIpcFile)) {
    [System.IO.File]::WriteAllBytes($SbIpcFile, (New-Object byte[] 65600))
}
& icacls $ProgramDataDir /grant "*S-1-5-19:(OI)(CI)M" /grant "*S-1-5-32-545:(OI)(CI)M" /Q | Out-Null
& icacls $IpcFile /grant "*S-1-5-19:M" /grant "*S-1-5-32-545:M" /Q | Out-Null
& icacls $SbIpcFile /grant "*S-1-5-19:M" /grant "*S-1-5-32-545:M" /Q | Out-Null

# 3. Allow audiodg.exe to load custom user-mode APO DLLs (same standard setting as Equalizer APO)
$audioKey = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Audio"
if (Test-Path $audioKey) {
    Set-ItemProperty -Path $audioKey -Name "DisableProtectedAudioDG" -Value 1 -Type DWord
}

# 4. Register COM InprocServer32 + AudioEngine APO metadata (matches Microsoft / Equalizer APO exactly)
$clsidPath = "HKLM:\SOFTWARE\Classes\CLSID\$CLSID"
$inprocPath = "$clsidPath\InprocServer32"
New-Item -Path $inprocPath -Force | Out-Null
Set-ItemProperty -Path $clsidPath -Name "(default)" -Value "JIMPEE Mic AI DSP APO"
Set-ItemProperty -Path $inprocPath -Name "(default)" -Value $InstalledDll
Set-ItemProperty -Path $inprocPath -Name "ThreadingModel" -Value "Both"

$apoRegPath = "HKLM:\SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\$CLSID"
New-Item -Path $apoRegPath -Force | Out-Null
Set-ItemProperty -Path $apoRegPath -Name "FriendlyName" -Value "JIMPEE Mic AI DSP APO"
Set-ItemProperty -Path $apoRegPath -Name "Copyright" -Value "JIMPEE Open-Source Audio"
Set-ItemProperty -Path $apoRegPath -Name "MajorVersion" -Value 1 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "MinorVersion" -Value 0 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "Flags" -Value 15 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "MinInputConnections" -Value 1 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "MaxInputConnections" -Value 1 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "MinOutputConnections" -Value 1 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "MaxOutputConnections" -Value 1 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "MaxInstances" -Value ([uint32]::MaxValue) -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "NumAPOInterfaces" -Value 1 -Type DWord
Set-ItemProperty -Path $apoRegPath -Name "APOInterface0" -Value "{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}"
Remove-ItemProperty -Path $apoRegPath -Name "APOInterface1" -ErrorAction SilentlyContinue
Remove-ItemProperty -Path $apoRegPath -Name "APOInterface2" -ErrorAction SilentlyContinue

# 5. Take ownership of the microphone's FxProperties key (owned by TrustedInstaller by default)
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Threading;
using Microsoft.Win32;

public static class RegPrivilegeHelper {
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool OpenProcessToken(IntPtr ProcessHandle, uint DesiredAccess, out IntPtr TokenHandle);
    [DllImport("advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool LookupPrivilegeValue(string lpSystemName, string lpName, out long lpLuid);
    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool AdjustTokenPrivileges(IntPtr TokenHandle, bool DisableAllPrivileges, ref TOKEN_PRIVILEGES NewState, int BufferLength, IntPtr PreviousState, IntPtr ReturnLength);

    [StructLayout(LayoutKind.Sequential, Pack = 1)]
    struct TOKEN_PRIVILEGES { public int PrivilegeCount; public long Luid; public int Attributes; }

    public static void EnablePrivilege(string name) {
        IntPtr hToken;
        if (!OpenProcessToken(System.Diagnostics.Process.GetCurrentProcess().Handle, 0x0028, out hToken)) return;
        TOKEN_PRIVILEGES tp = new TOKEN_PRIVILEGES { PrivilegeCount = 1, Attributes = 2 };
        if (LookupPrivilegeValue(null, name, out tp.Luid)) {
            AdjustTokenPrivileges(hToken, false, ref tp, 0, IntPtr.Zero, IntPtr.Zero);
        }
    }

    public static void GrantAdminFullControl(string subKeyPath) {
        EnablePrivilege("SeTakeOwnershipPrivilege");
        EnablePrivilege("SeRestorePrivilege");
        EnablePrivilege("SeBackupPrivilege");

        var adminSid = new SecurityIdentifier(WellKnownSidType.BuiltinAdministratorsSid, null);
        using (var key = Registry.LocalMachine.OpenSubKey(subKeyPath, RegistryKeyPermissionCheck.ReadWriteSubTree, RegistryRights.TakeOwnership)) {
            if (key == null) return;
            var sec = new RegistrySecurity();
            sec.SetOwner(adminSid);
            key.SetAccessControl(sec);
        }
        using (var key = Registry.LocalMachine.OpenSubKey(subKeyPath, RegistryKeyPermissionCheck.ReadWriteSubTree, RegistryRights.ChangePermissions | RegistryRights.ReadPermissions)) {
            if (key == null) return;
            var sec = key.GetAccessControl();
            sec.AddAccessRule(new RegistryAccessRule(adminSid, RegistryRights.FullControl, InheritanceFlags.ContainerInherit | InheritanceFlags.ObjectInherit, PropagationFlags.None, AccessControlType.Allow));
            key.SetAccessControl(sec);
        }
    }
}

[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
public class ProbeMMDevEnum {}

[Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IProbeMMDevEnum {
    int EnumAudioEndpoints(int dataFlow, int stateMask, out IntPtr ppDevices);
    int GetDefaultAudioEndpoint(int dataFlow, int role, out IProbeMMDev ppEndpoint);
    int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string pwstrId, out IProbeMMDev ppDevice);
}

[Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IProbeMMDev {
    int Activate(ref Guid iid, uint dwClsCtx, IntPtr pActivationParams, [MarshalAs(UnmanagedType.IUnknown)] out object ppInterface);
    int OpenPropertyStore(uint stgmAccess, out IntPtr ppProperties);
    int GetId([MarshalAs(UnmanagedType.LPWStr)] out string ppstrId);
    int GetState(out uint pdwState);
}

[StructLayout(LayoutKind.Sequential)]
public struct ProbeAudioClientProps {
    public uint cbSize;
    public int bIsOffload;
    public int eCategory;
    public uint Options;
}

[Guid("726778CD-F60A-4eda-82DE-E47610CD78AA"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IProbeAudioClient2 {
    int Initialize(int ShareMode, uint StreamFlags, long hnsBufferDuration, long hnsPeriodicity, IntPtr pFormat, IntPtr AudioSessionGuid);
    int GetBufferSize(out uint pNumBufferFrames);
    int GetStreamLatency(out long phnsLatency);
    int GetCurrentPadding(out uint pNumPaddingFrames);
    int IsFormatSupported(int ShareMode, IntPtr pFormat, out IntPtr ppClosestMatch);
    int GetMixFormat(out IntPtr ppDeviceFormat);
    int GetDevicePeriod(out long phnsDefaultDevicePeriod, out long phnsMinimumDevicePeriod);
    int Start();
    int Stop();
    int Reset();
    int SetEventHandle(IntPtr eventHandle);
    int GetService(ref Guid riid, [MarshalAs(UnmanagedType.IUnknown)] out object ppv);
    int IsOffloadCapable(int category, out int pbOffloadCapable);
    int SetClientProperties(ref ProbeAudioClientProps pProperties);
    int GetBufferSizeLimits(IntPtr pFormat, int bEventDriven, out long phnsMinBufferDuration, out long phnsMaxBufferDuration);
}

[Guid("C8ADBD64-E71E-48a0-A4DE-185C395CD317"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IProbeCaptureClient {
    int GetBuffer(out IntPtr ppData, out uint pNumFramesToRead, out uint pdwFlags, out ulong pu64DevicePosition, out ulong pu64QPCPosition);
    int ReleaseBuffer(uint NumFramesRead);
    int GetNextPacketSize(out uint pNumFramesInNextPacket);
}

public static class ApoCaptureProbe {
    public static string PumpCapture(string deviceId) {
        try {
            var en = (IProbeMMDevEnum)(new ProbeMMDevEnum());
            IProbeMMDev dev;
            int hr = en.GetDevice(deviceId, out dev);
            if (hr != 0) return "GetDevice=0x" + hr.ToString("X8");

            string summary = "";
            int[] cats = new int[] { 0, 3 }; // Default, Communications
            foreach (int cat in cats) {
                Guid iidAc = new Guid("726778CD-F60A-4eda-82DE-E47610CD78AA");
                object acObj;
                hr = dev.Activate(ref iidAc, 23, IntPtr.Zero, out acObj);
                if (hr != 0) { summary += "cat" + cat + ":Act=0x" + hr.ToString("X8") + " "; continue; }
                var ac = (IProbeAudioClient2)acObj;
                var props = new ProbeAudioClientProps { cbSize = 16, bIsOffload = 0, eCategory = cat, Options = 0 };
                ac.SetClientProperties(ref props);
                IntPtr pFmt;
                hr = ac.GetMixFormat(out pFmt);
                if (hr != 0) { summary += "cat" + cat + ":Mix=0x" + hr.ToString("X8") + " "; continue; }
                hr = ac.Initialize(0, 0, 400000, 0, pFmt, IntPtr.Zero);
                Marshal.FreeCoTaskMem(pFmt);
                if (hr != 0) { summary += "cat" + cat + ":Init=0x" + hr.ToString("X8") + " "; continue; }
                Guid iidCap = new Guid("C8ADBD64-E71E-48a0-A4DE-185C395CD317");
                object capObj;
                ac.GetService(ref iidCap, out capObj);
                var cap = capObj as IProbeCaptureClient;
                ac.Start();
                uint framesRead = 0;
                for (int i = 0; i < 15; i++) {
                    Thread.Sleep(15);
                    if (cap != null) {
                        uint pkt = 0;
                        while (cap.GetNextPacketSize(out pkt) == 0 && pkt > 0) {
                            IntPtr data; uint n; uint fl; ulong dp, qp;
                            if (cap.GetBuffer(out data, out n, out fl, out dp, out qp) == 0) {
                                framesRead += n;
                                cap.ReleaseBuffer(n);
                            } else break;
                        }
                    }
                }
                ac.Stop();
                summary += "cat" + cat + ":frames=" + framesRead + " ";
            }
            return summary.Trim();
        } catch (Exception ex) {
            return "EX:" + ex.Message;
        }
    }
}
"@

function Read-IpcHeartbeat {
    try {
        $fs = [System.IO.File]::Open($IpcFile, 'Open', 'Read', 'ReadWrite')
        $b = New-Object byte[] 64
        [void]$fs.Read($b, 0, 64)
        $fs.Close()
        # SharedMicIpc layout: magic(0), version(4), config_seq(8), mic_muted(12), mic_volume(16), json_len(20), apo_heartbeat(24)
        return [BitConverter]::ToUInt64($b, 24)
    } catch {
        return [uint64]0
    }
}

$captureSubKey = "SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture\$EndpointGuid"
$fxSubKey = "$captureSubKey\FxProperties"
$fxRegPath = "HKLM:\$fxSubKey"

[RegPrivilegeHelper]::GrantAdminFullControl($captureSubKey)
if (-not (Test-Path $fxRegPath)) {
    New-Item -Path $fxRegPath -Force | Out-Null
}
[RegPrivilegeHelper]::GrantAdminFullControl($fxSubKey)

# Save clean backup once (without UTF-8 BOM)
if (-not (Test-Path $BackupFile)) {
    $origProps = @{}
    $existing = Get-ItemProperty -Path $fxRegPath -ErrorAction SilentlyContinue
    if ($existing) {
        foreach ($p in $existing.PSObject.Properties) {
            if ($p.Name -notlike "PS*") {
                $origProps[$p.Name] = $p.Value
            }
        }
    }
    $json = (@{
        EndpointGuid = $EndpointGuid
        DeviceId = $DeviceId
        OriginalFxProperties = $origProps
    } | ConvertTo-Json -Depth 4)
    [System.IO.File]::WriteAllText($BackupFile, $json, (New-Object System.Text.UTF8Encoding($false)))
}

function Clear-ApoFxSlots {
    $toRemove = @(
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
        "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5"
    )
    foreach ($name in $toRemove) {
        Remove-ItemProperty -Path $fxRegPath -Name $name -ErrorAction SilentlyContinue
    }
    Set-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0" -Value "{00000000-0000-0000-0000-000000000000}" -Type String
    Set-ItemProperty -Path $fxRegPath -Name "{b725f130-47ef-101a-a5f1-02608c9eebac},10" -Value "JIMPEE Mic AI Effects" -Type String
}

function Apply-Mode([string]$mode) {
    Clear-ApoFxSlots
    $modes = @(
        "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}", # DEFAULT
        "{98951333-B9CD-48B1-A0A3-FF40682D73F7}", # COMMUNICATIONS
        "{FC1CFC9B-B9D6-4CFA-B5E0-4BB2166878B2}"  # SPEECH
    )
    switch ($mode) {
        "LFX" {
            # Equalizer APO's classic LFX mode — best for WDM USB interfaces like Focusrite
            Set-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},1" -Value $CLSID -Type String
        }
        "LFX_Minimal" {
            # Exact Equalizer APO minimal LFX footprint (no PKEY_FX_Association)
            Remove-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0" -ErrorAction SilentlyContinue
            Set-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},1" -Value $CLSID -Type String
        }
        "SFX" {
            Set-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5" -Value $CLSID -Type String
            Set-ItemProperty -Path $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5" -Value $modes -Type MultiString
        }
        "MFX" {
            Set-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6" -Value $CLSID -Type String
            Set-ItemProperty -Path $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},6" -Value $modes -Type MultiString
        }
        "EFX" {
            Set-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},7" -Value $CLSID -Type String
            Set-ItemProperty -Path $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},7" -Value @("{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}") -Type MultiString
        }
        "CompositeSFX" {
            Set-ItemProperty -Path $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13" -Value @($CLSID) -Type MultiString
            Set-ItemProperty -Path $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5" -Value $modes -Type MultiString
        }
    }
}

function Restart-AudioStack {
    Stop-Service -Name "Audiosrv" -Force -ErrorAction SilentlyContinue
    Restart-Service -Name "AudioEndpointBuilder" -Force -ErrorAction SilentlyContinue
    Start-Service -Name "Audiosrv" -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 900
}

# 6. Auto-probe all Windows 11 APO attachment modes in 1 single run and lock onto the first mode that fires APOProcess live!
Remove-Item -Path $TraceFile -Force -ErrorAction SilentlyContinue
$candidateModes = @("LFX", "LFX_Minimal", "SFX", "MFX", "EFX", "CompositeSFX")
$winningMode = $null

foreach ($mode in $candidateModes) {
    Log-Diag "--- Probing mode: $mode ---"
    Apply-Mode $mode
    Restart-AudioStack

    $hbBefore = Read-IpcHeartbeat
    $probeRes = [ApoCaptureProbe]::PumpCapture($DeviceId)
    Start-Sleep -Milliseconds 120
    $hbAfter = Read-IpcHeartbeat

    $loadedInAudiodg = $false
    try {
        $adg = Get-Process -Name "audiodg" -ErrorAction SilentlyContinue
        if ($adg) {
            $mods = $adg.Modules | Where-Object { $_.FileName -like "*jimpee*" }
            if ($mods) { $loadedInAudiodg = $true }
        }
    } catch {
        Log-Diag "  (audiodg module inspection error: $($_.Exception.Message))"
    }

    Log-Diag ("  mode={0} probe=[{1}] hb={2}->{3} dll_in_audiodg={4}" -f $mode, $probeRes, $hbBefore, $hbAfter, $loadedInAudiodg)

    if ($hbAfter -gt $hbBefore) {
        $winningMode = $mode
        Log-Diag "SUCCESS: Mode $mode is LIVE inside audiodg.exe (heartbeat $hbBefore -> $hbAfter)!"
        break
    }
}

if (-not $winningMode) {
    Log-Diag "WARNING: None of the 6 modes incremented heartbeat during probe. Defaulting to LFX."
    Apply-Mode "LFX"
    Restart-AudioStack
}

# Append CodeIntegrity events if any blocked jimpee_apo.dll
try {
    $ciEvents = Get-WinEvent -LogName 'Microsoft-Windows-CodeIntegrity/Operational' -MaxEvents 10 -ErrorAction SilentlyContinue |
        Where-Object { $_.Message -match 'jimpee|audiodg' }
    foreach ($ev in $ciEvents) {
        Log-Diag ("CI Event {0} ({1}): {2}" -f $ev.Id, $ev.TimeCreated, ($ev.Message -replace "`r?`n", " "))
    }
} catch {}

[System.IO.File]::WriteAllLines($DiagFile, $diagLines, (New-Object System.Text.UTF8Encoding($false)))
& icacls $DiagFile /grant "*S-1-5-32-545:R" /Q | Out-Null

if ($winningMode) {
    Write-Output "JIMPEE Direct Mic APO LIVE in $winningMode mode on $EndpointGuid!"
} else {
    Write-Output "JIMPEE Direct Mic APO installed on $EndpointGuid (see apo_install_diag.log)."
}
exit 0
