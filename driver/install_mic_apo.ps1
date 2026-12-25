param(
    [Parameter(Mandatory = $true)]
    [string]$DeviceId,
    [Parameter(Mandatory = $true)]
    [string]$DllSourcePath
)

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

# Validate untrusted arguments BEFORE self-elevation to prevent argument injection
if ([string]::IsNullOrWhiteSpace($DeviceId) -or
    $DeviceId -match '["''`\x00-\x1F\s]' -or
    $DeviceId -notmatch '^[0-9a-zA-Z\{\}\.\-_]+$' -or
    $DeviceId -notmatch '(\{[0-9a-fA-F\-]{36}\})$') {
    throw "Invalid WASAPI capture device ID format: $DeviceId"
}
$EndpointGuid = $Matches[1]

if ([string]::IsNullOrWhiteSpace($DllSourcePath) -or $DllSourcePath -match '["\x00-\x1F]') {
    throw "Invalid DLL source path."
}
if (-not (Test-Path -LiteralPath $DllSourcePath -PathType Leaf)) {
    throw "APO DLL source file not found: $DllSourcePath"
}
$ResolvedDllSource = (Resolve-Path -LiteralPath $DllSourcePath).Path
Assert-NotReparsePoint $ResolvedDllSource
if ([System.IO.Path]::GetExtension($ResolvedDllSource) -ine '.dll') {
    throw "APO source path must be a .dll file: $ResolvedDllSource"
}

if ([string]::IsNullOrWhiteSpace($PSCommandPath) -or $PSCommandPath -match '["\x00-\x1F]') {
    throw "Invalid script path."
}
Assert-NotReparsePoint $PSCommandPath

# Self-elevate with a single UAC prompt if not already Administrator
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    $argsList = @(
        "-NoProfile",
        "-ExecutionPolicy", "Bypass",
        "-File", (Quote-NativeArg $PSCommandPath),
        "-DeviceId", (Quote-NativeArg $DeviceId),
        "-DllSourcePath", (Quote-NativeArg $ResolvedDllSource)
    )
    $psExe = Join-Path $env:SystemRoot "System32\WindowsPowerShell\v1.0\powershell.exe"
    $proc = Start-Process -FilePath $psExe -ArgumentList $argsList -Verb RunAs -WindowStyle Hidden -Wait -PassThru
    if (-not $proc) {
        throw "Failed to start elevated installer process."
    }
    exit $proc.ExitCode
}

$CLSID = "{7E3A8B14-5C2D-4F9A-9E11-4A8F2D6B3C01}"
$InstallDir = Join-Path $env:ProgramFiles "JIMPEE"
$ProgramDataDir = Join-Path $env:ProgramData "JIMPEE"
$InstalledDll = Join-Path $InstallDir "jimpee_apo.dll"
$IpcFile = Join-Path $ProgramDataDir "mic_dsp_ipc.bin"
$SbIpcFile = Join-Path $ProgramDataDir "soundboard_ipc.bin"
$BackupFile = Join-Path $ProgramDataDir "apo_backup.json"
$TraceFile = Join-Path $ProgramDataDir "apo_trace.log"
$DiagFile = Join-Path $ProgramDataDir "apo_install_diag.log"
$IcaclsExe = Join-Path $env:SystemRoot "System32\icacls.exe"

$diagLines = New-Object System.Collections.Generic.List[string]
function Log-Diag([string]$msg) {
    $line = ("[{0}] {1}" -f (Get-Date -Format "HH:mm:ss.fff"), $msg)
    $diagLines.Add($line) | Out-Null
    Write-Output $line
}

function Invoke-Icacls([string[]]$IcaclsArgs) {
    & $IcaclsExe @IcaclsArgs | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "icacls failed (exit $LASTEXITCODE) for arguments: $($IcaclsArgs -join ' ')"
    }
}

Log-Diag "Installing JIMPEE Direct Mic APO onto capture device $EndpointGuid..."

# Embedded helper for TrustedInstaller registry ownership + WASAPI capture probe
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
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr hObject);

    [StructLayout(LayoutKind.Sequential, Pack = 1)]
    struct TOKEN_PRIVILEGES { public int PrivilegeCount; public long Luid; public int Attributes; }

    public static bool EnablePrivilege(string name) {
        IntPtr hToken = IntPtr.Zero;
        if (!OpenProcessToken(System.Diagnostics.Process.GetCurrentProcess().Handle, 0x0028, out hToken)) {
            return false;
        }
        try {
            TOKEN_PRIVILEGES tp = new TOKEN_PRIVILEGES { PrivilegeCount = 1, Attributes = 2 };
            if (!LookupPrivilegeValue(null, name, out tp.Luid)) {
                return false;
            }
            if (!AdjustTokenPrivileges(hToken, false, ref tp, 0, IntPtr.Zero, IntPtr.Zero)) {
                return false;
            }
            return Marshal.GetLastWin32Error() == 0;
        } finally {
            if (hToken != IntPtr.Zero) {
                CloseHandle(hToken);
            }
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
    private static void SafeRelease(object comObj) {
        if (comObj != null && Marshal.IsComObject(comObj)) {
            try { Marshal.ReleaseComObject(comObj); } catch {}
        }
    }

    public static string PumpCapture(string deviceId) {
        object enObj = null;
        IProbeMMDev dev = null;
        try {
            enObj = new ProbeMMDevEnum();
            var en = (IProbeMMDevEnum)enObj;
            int hr = en.GetDevice(deviceId, out dev);
            if (hr != 0 || dev == null) return "GetDevice=0x" + hr.ToString("X8");

            string summary = "";
            int[] cats = new int[] { 0, 3 }; // Default, Communications
            foreach (int cat in cats) {
                object acObj = null;
                object capObj = null;
                IntPtr pFmt = IntPtr.Zero;
                try {
                    Guid iidAc = new Guid("726778CD-F60A-4eda-82DE-E47610CD78AA");
                    hr = dev.Activate(ref iidAc, 23, IntPtr.Zero, out acObj);
                    if (hr != 0 || acObj == null) { summary += "cat" + cat + ":Act=0x" + hr.ToString("X8") + " "; continue; }
                    var ac = (IProbeAudioClient2)acObj;
                    var props = new ProbeAudioClientProps { cbSize = 16, bIsOffload = 0, eCategory = cat, Options = 0 };
                    int hrProps = ac.SetClientProperties(ref props);
                    if (hrProps != 0) { summary += "cat" + cat + ":Props=0x" + hrProps.ToString("X8") + " "; }

                    hr = ac.GetMixFormat(out pFmt);
                    if (hr != 0 || pFmt == IntPtr.Zero) { summary += "cat" + cat + ":Mix=0x" + hr.ToString("X8") + " "; continue; }

                    hr = ac.Initialize(0, 0, 400000, 0, pFmt, IntPtr.Zero);
                    Marshal.FreeCoTaskMem(pFmt);
                    pFmt = IntPtr.Zero;
                    if (hr != 0) { summary += "cat" + cat + ":Init=0x" + hr.ToString("X8") + " "; continue; }

                    Guid iidCap = new Guid("C8ADBD64-E71E-48a0-A4DE-185C395CD317");
                    int hrSvc = ac.GetService(ref iidCap, out capObj);
                    var cap = (hrSvc == 0) ? (capObj as IProbeCaptureClient) : null;

                    int hrStart = ac.Start();
                    if (hrStart != 0) { summary += "cat" + cat + ":Start=0x" + hrStart.ToString("X8") + " "; continue; }

                    uint framesRead = 0;
                    try {
                        for (int i = 0; i < 15; i++) {
                            Thread.Sleep(15);
                            if (cap != null) {
                                uint pkt = 0;
                                while (cap.GetNextPacketSize(out pkt) == 0 && pkt > 0) {
                                    IntPtr data; uint n; uint fl; ulong dp, qp;
                                    if (cap.GetBuffer(out data, out n, out fl, out dp, out qp) == 0) {
                                        framesRead += n;
                                        cap.ReleaseBuffer(n);
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                    } finally {
                        ac.Stop();
                    }
                    summary += "cat" + cat + ":frames=" + framesRead + " ";
                } finally {
                    if (pFmt != IntPtr.Zero) { Marshal.FreeCoTaskMem(pFmt); }
                    SafeRelease(capObj);
                    SafeRelease(acObj);
                }
            }
            return summary.Trim();
        } catch (Exception ex) {
            return "EX:" + ex.Message;
        } finally {
            SafeRelease(dev);
            SafeRelease(enObj);
        }
    }
}
"@

$FxSlotsToManage = @(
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

function Read-IpcHeartbeat {
    $fs = $null
    try {
        $fs = [System.IO.File]::Open($IpcFile, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
        $b = New-Object byte[] 64
        $read = $fs.Read($b, 0, 64)
        if ($read -lt 32) { return [uint64]0 }
        # SharedMicIpc layout: magic(0), version(4), config_seq(8), mic_muted(12), mic_volume(16), json_len(20), apo_heartbeat(24)
        return [BitConverter]::ToUInt64($b, 24)
    } catch {
        return [uint64]0
    } finally {
        if ($fs) { $fs.Dispose() }
    }
}

function Read-SingleRegistryValue([string]$SubKey, [string]$ValueName) {
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($SubKey, $false)
    if (-not $key) {
        return @{ Existed = $false; Kind = $null; Data = $null }
    }
    try {
        $names = $key.GetValueNames()
        if ($names -notcontains $ValueName) {
            return @{ Existed = $false; Kind = $null; Data = $null }
        }
        $kind = $key.GetValueKind($ValueName)
        $val = $key.GetValue($ValueName, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $serialized = switch ($kind.ToString()) {
            "Binary" { [Convert]::ToBase64String([byte[]]$val) }
            "MultiString" { @([string[]]$val) }
            "DWord" { [int]$val }
            "QWord" { [long]$val }
            default { [string]$val }
        }
        return @{ Existed = $true; Kind = $kind.ToString(); Data = $serialized }
    } finally {
        $key.Dispose()
    }
}

function Read-TypedFxProperties([string]$SubKey) {
    $result = @{}
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($SubKey, $false)
    if (-not $key) { return $result }
    try {
        foreach ($name in $key.GetValueNames()) {
            if ($name -notmatch $PropKeyRegex) { continue }
            $kind = $key.GetValueKind($name)
            $val = $key.GetValue($name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $serialized = switch ($kind.ToString()) {
                "Binary" { [Convert]::ToBase64String([byte[]]$val) }
                "MultiString" { @([string[]]$val) }
                "DWord" { [int]$val }
                "QWord" { [long]$val }
                default { [string]$val }
            }
            $result[$name] = @{
                Kind = $kind.ToString()
                Data = $serialized
            }
        }
    } finally {
        $key.Dispose()
    }
    return $result
}

function Restore-FxPropertiesFromBackup([object]$BackupObj, [string]$ClsidToStrip) {
    if (-not $BackupObj -or -not $BackupObj.EndpointGuid) { return }
    if ($BackupObj.EndpointGuid -notmatch $GuidRegex) {
        throw "Backup contains invalid EndpointGuid: $($BackupObj.EndpointGuid)"
    }
    $targetCaptureSubKey = "SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture\$($BackupObj.EndpointGuid)"
    $targetFxSubKey = "$targetCaptureSubKey\FxProperties"
    if (-not (Test-Path -LiteralPath "HKLM:\$targetFxSubKey")) { return }

    [RegPrivilegeHelper]::GrantAdminFullControl($targetCaptureSubKey)
    [RegPrivilegeHelper]::GrantAdminFullControl($targetFxSubKey)

    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($targetFxSubKey, $true)
    if (-not $key) { return }
    try {
        foreach ($slot in $FxSlotsToManage) {
            try { $key.DeleteValue($slot, $false) } catch {}
        }

        if ($BackupObj.OriginalFxProperties) {
            foreach ($p in $BackupObj.OriginalFxProperties.PSObject.Properties) {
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
                            $filtered = @($data | ForEach-Object { [string]$_ } | Where-Object { $_ -ine $ClsidToStrip })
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
                            if ($strVal -ine $ClsidToStrip) {
                                $key.SetValue($propName, $strVal, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                            }
                        }
                        default {
                            $strVal = [string]$data
                            if ($strVal -ine $ClsidToStrip) {
                                $key.SetValue($propName, $strVal, [Microsoft.Win32.RegistryValueKind]::String)
                            }
                        }
                    }
                } else {
                    # Legacy v1 backup entry fallback
                    if ($entry -is [System.Array]) {
                        $filtered = @($entry | ForEach-Object { [string]$_ } | Where-Object { $_ -ine $ClsidToStrip })
                        if ($filtered.Count -gt 0) {
                            $key.SetValue($propName, [string[]]$filtered, [Microsoft.Win32.RegistryValueKind]::MultiString)
                        }
                    } elseif ($entry -is [int] -or $entry -is [long]) {
                        $key.SetValue($propName, [int]$entry, [Microsoft.Win32.RegistryValueKind]::DWord)
                    } else {
                        $strVal = [string]$entry
                        if ($strVal -ine $ClsidToStrip) {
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

function Restore-DisableProtectedAudioDG([object]$BackupObj) {
    $audioSubKey = "SOFTWARE\Microsoft\Windows\CurrentVersion\Audio"
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($audioSubKey, $true)
    if (-not $key) { return }
    try {
        if ($BackupObj -and $BackupObj.PSObject.Properties['OriginalDisableProtectedAudioDG'] -and $BackupObj.OriginalDisableProtectedAudioDG) {
            $orig = $BackupObj.OriginalDisableProtectedAudioDG
            if ($orig.Existed) {
                $kind = [Microsoft.Win32.RegistryValueKind]::DWord
                if ($orig.Kind) {
                    $kind = [Enum]::Parse([Microsoft.Win32.RegistryValueKind], [string]$orig.Kind)
                }
                $val = switch ($kind.ToString()) {
                    "DWord" { [int]$orig.Data }
                    "QWord" { [long]$orig.Data }
                    default { [string]$orig.Data }
                }
                $key.SetValue("DisableProtectedAudioDG", $val, $kind)
            } else {
                try { $key.DeleteValue("DisableProtectedAudioDG", $false) } catch {}
            }
        } else {
            try { $key.DeleteValue("DisableProtectedAudioDG", $false) } catch {}
        }
    } finally {
        $key.Dispose()
    }
}

function Restart-AudioStack {
    Stop-Service -Name "Audiosrv" -Force -ErrorAction SilentlyContinue
    Restart-Service -Name "AudioEndpointBuilder" -Force -ErrorAction SilentlyContinue
    Start-Service -Name "Audiosrv" -ErrorAction SilentlyContinue

    $deadline = (Get-Date).AddSeconds(10)
    while ((Get-Date) -lt $deadline) {
        $svc = Get-Service -Name "Audiosrv" -ErrorAction SilentlyContinue
        if ($svc -and $svc.Status -eq [System.ServiceProcess.ServiceControllerStatus]::Running) {
            Start-Sleep -Milliseconds 600
            return
        }
        if ($svc -and $svc.Status -eq [System.ServiceProcess.ServiceControllerStatus]::Stopped) {
            Start-Service -Name "Audiosrv" -ErrorAction SilentlyContinue
        }
        Start-Sleep -Milliseconds 350
    }
    throw "Windows Audio service (Audiosrv) failed to reach Running state after restart."
}

# 1. Prepare installation and ProgramData directories with strict ACLs
Assert-NotReparsePoint $InstallDir
Assert-NotReparsePoint $ProgramDataDir
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
New-Item -ItemType Directory -Force -Path $ProgramDataDir | Out-Null
Assert-NotReparsePoint $InstallDir
Assert-NotReparsePoint $ProgramDataDir

# Harden C:\ProgramData\JIMPEE so standard Users have RX only (prevents tampering with apo_backup.json)
Invoke-Icacls @($ProgramDataDir, "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F", "*S-1-5-19:(OI)(CI)RX", "*S-1-5-32-545:(OI)(CI)RX", "/Q")

Assert-NotReparsePoint $InstalledDll
if (Test-Path -LiteralPath $InstalledDll) {
    try {
        $testFs = [System.IO.File]::OpenWrite($InstalledDll)
        $testFs.Dispose()
    } catch {
        Stop-Service -Name "Audiosrv" -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 700
    }
}

Copy-Item -LiteralPath $ResolvedDllSource -Destination $InstalledDll -Force
Invoke-Icacls @($InstallDir, "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F", "*S-1-5-19:(OI)(CI)RX", "*S-1-5-32-545:(OI)(CI)RX", "/Q")

# 2. Initialize cross-session shared memory IPC files with Modify ACL strictly on these two files
Assert-NotReparsePoint $IpcFile
Assert-NotReparsePoint $SbIpcFile
if (-not (Test-Path -LiteralPath $IpcFile)) {
    [System.IO.File]::WriteAllBytes($IpcFile, (New-Object byte[] 4096))
}
if (-not (Test-Path -LiteralPath $SbIpcFile)) {
    [System.IO.File]::WriteAllBytes($SbIpcFile, (New-Object byte[] 65600))
}
Assert-NotReparsePoint $IpcFile
Assert-NotReparsePoint $SbIpcFile
Invoke-Icacls @($IpcFile, "/inheritance:r", "/grant:r", "*S-1-5-18:F", "*S-1-5-32-544:F", "*S-1-5-19:M", "*S-1-5-32-545:M", "/Q")
Invoke-Icacls @($SbIpcFile, "/inheritance:r", "/grant:r", "*S-1-5-18:F", "*S-1-5-32-544:F", "*S-1-5-19:M", "*S-1-5-32-545:M", "/Q")

# 3. Prepare backup (handle multi-mic switching cleanly before mutating any registry key)
$captureSubKey = "SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture\$EndpointGuid"
$fxSubKey = "$captureSubKey\FxProperties"
$fxRegPath = "HKLM:\$fxSubKey"
$audioSubKey = "SOFTWARE\Microsoft\Windows\CurrentVersion\Audio"

$preservedDpa = $null
$createdFreshBackup = $false
Assert-NotReparsePoint $BackupFile
if (Test-Path -LiteralPath $BackupFile) {
    $existingBackup = Get-Content -LiteralPath $BackupFile -Raw | ConvertFrom-Json
    if ($existingBackup.EndpointGuid -and ($existingBackup.EndpointGuid -match $GuidRegex) -and ($existingBackup.EndpointGuid -ine $EndpointGuid)) {
        Log-Diag "Restoring previous microphone endpoint $($existingBackup.EndpointGuid) before switching to $EndpointGuid..."
        Restore-FxPropertiesFromBackup $existingBackup $CLSID
        if ($existingBackup.PSObject.Properties['OriginalDisableProtectedAudioDG'] -and $existingBackup.OriginalDisableProtectedAudioDG) {
            $preservedDpa = $existingBackup.OriginalDisableProtectedAudioDG
        }
        Remove-Item -LiteralPath $BackupFile -Force
    }
}

[RegPrivilegeHelper]::GrantAdminFullControl($captureSubKey)
if (-not (Test-Path -LiteralPath $fxRegPath)) {
    New-Item -Path $fxRegPath -Force | Out-Null
}
[RegPrivilegeHelper]::GrantAdminFullControl($fxSubKey)

if (-not (Test-Path -LiteralPath $BackupFile)) {
    $origProps = Read-TypedFxProperties $fxSubKey
    $origDpa = if ($preservedDpa) { $preservedDpa } else { Read-SingleRegistryValue $audioSubKey "DisableProtectedAudioDG" }
    $backupPayload = @{
        SchemaVersion = 2
        EndpointGuid = $EndpointGuid
        DeviceId = $DeviceId
        OriginalDisableProtectedAudioDG = $origDpa
        OriginalFxProperties = $origProps
    }
    $json = ($backupPayload | ConvertTo-Json -Depth 6)
    [System.IO.File]::WriteAllText($BackupFile, $json, (New-Object System.Text.UTF8Encoding($false)))
    Invoke-Icacls @($BackupFile, "/inheritance:r", "/grant:r", "*S-1-5-18:F", "*S-1-5-32-544:F", "*S-1-5-19:RX", "*S-1-5-32-545:RX", "/Q")
    $createdFreshBackup = $true
}

$activeBackup = Get-Content -LiteralPath $BackupFile -Raw | ConvertFrom-Json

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
        Remove-ItemProperty -LiteralPath $fxRegPath -Name $name -ErrorAction SilentlyContinue
    }
    Set-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0" -Value "{00000000-0000-0000-0000-000000000000}" -Type String
    Set-ItemProperty -LiteralPath $fxRegPath -Name "{b725f130-47ef-101a-a5f1-02608c9eebac},10" -Value "JIMPEE Mic AI Effects" -Type String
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
            # Equalizer APO classic LFX mode - best for WDM USB interfaces like Focusrite
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},1" -Value $CLSID -Type String
        }
        "LFX_Minimal" {
            # Exact Equalizer APO minimal LFX footprint (no PKEY_FX_Association)
            Remove-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0" -ErrorAction SilentlyContinue
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},1" -Value $CLSID -Type String
        }
        "SFX" {
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5" -Value $CLSID -Type String
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5" -Value $modes -Type MultiString
        }
        "MFX" {
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6" -Value $CLSID -Type String
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},6" -Value $modes -Type MultiString
        }
        "EFX" {
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},7" -Value $CLSID -Type String
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},7" -Value @("{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}") -Type MultiString
        }
        "CompositeSFX" {
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13" -Value @($CLSID) -Type MultiString
            Set-ItemProperty -LiteralPath $fxRegPath -Name "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5" -Value $modes -Type MultiString
        }
    }
}

function Write-DiagLog {
    try {
        $ciEvents = Get-WinEvent -LogName 'Microsoft-Windows-CodeIntegrity/Operational' -MaxEvents 10 -ErrorAction SilentlyContinue |
            Where-Object { $_.Message -match 'jimpee|audiodg' }
        foreach ($ev in $ciEvents) {
            Log-Diag ("CI Event {0} ({1}): {2}" -f $ev.Id, $ev.TimeCreated, ($ev.Message -replace "`r?`n", " "))
        }
    } catch {}

    Assert-NotReparsePoint $DiagFile
    [System.IO.File]::WriteAllLines($DiagFile, $diagLines, (New-Object System.Text.UTF8Encoding($false)))
    Invoke-Icacls @($DiagFile, "/inheritance:r", "/grant:r", "*S-1-5-18:F", "*S-1-5-32-544:F", "*S-1-5-19:RX", "*S-1-5-32-545:RX", "/Q")
}

$winningMode = $null
try {
    # 4. Allow audiodg.exe to load custom user-mode APO DLLs (same standard setting as Equalizer APO)
    $audioKey = "HKLM:\$audioSubKey"
    if (Test-Path -LiteralPath $audioKey) {
        Set-ItemProperty -LiteralPath $audioKey -Name "DisableProtectedAudioDG" -Value 1 -Type DWord
    }

    # 5. Register COM InprocServer32 + AudioEngine APO metadata
    $clsidPath = "HKLM:\SOFTWARE\Classes\CLSID\$CLSID"
    $inprocPath = "$clsidPath\InprocServer32"
    New-Item -Path $inprocPath -Force | Out-Null
    Set-ItemProperty -LiteralPath $clsidPath -Name "(default)" -Value "JIMPEE Mic AI DSP APO"
    Set-ItemProperty -LiteralPath $inprocPath -Name "(default)" -Value $InstalledDll
    Set-ItemProperty -LiteralPath $inprocPath -Name "ThreadingModel" -Value "Both"

    $apoSubKey = "SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\$CLSID"
    $apoRegPath = "HKLM:\$apoSubKey"
    New-Item -Path $apoRegPath -Force | Out-Null
    Set-ItemProperty -LiteralPath $apoRegPath -Name "FriendlyName" -Value "JIMPEE Mic AI DSP APO"
    Set-ItemProperty -LiteralPath $apoRegPath -Name "Copyright" -Value "JIMPEE Open-Source Audio"
    Set-ItemProperty -LiteralPath $apoRegPath -Name "MajorVersion" -Value 1 -Type DWord
    Set-ItemProperty -LiteralPath $apoRegPath -Name "MinorVersion" -Value 0 -Type DWord
    Set-ItemProperty -LiteralPath $apoRegPath -Name "Flags" -Value 15 -Type DWord
    Set-ItemProperty -LiteralPath $apoRegPath -Name "MinInputConnections" -Value 1 -Type DWord
    Set-ItemProperty -LiteralPath $apoRegPath -Name "MaxInputConnections" -Value 1 -Type DWord
    Set-ItemProperty -LiteralPath $apoRegPath -Name "MinOutputConnections" -Value 1 -Type DWord
    Set-ItemProperty -LiteralPath $apoRegPath -Name "MaxOutputConnections" -Value 1 -Type DWord
    $apoKeyObj = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($apoSubKey, $true)
    try {
        # 0xFFFFFFFF (-1 as signed int32) avoids PS 5.1 uint32->int32 overflow
        $apoKeyObj.SetValue("MaxInstances", -1, [Microsoft.Win32.RegistryValueKind]::DWord)
    } finally {
        if ($apoKeyObj) { $apoKeyObj.Dispose() }
    }
    Set-ItemProperty -LiteralPath $apoRegPath -Name "NumAPOInterfaces" -Value 1 -Type DWord
    Set-ItemProperty -LiteralPath $apoRegPath -Name "APOInterface0" -Value "{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}"
    Remove-ItemProperty -LiteralPath $apoRegPath -Name "APOInterface1" -ErrorAction SilentlyContinue
    Remove-ItemProperty -LiteralPath $apoRegPath -Name "APOInterface2" -ErrorAction SilentlyContinue

    # 6. Auto-probe all Windows 11 APO attachment modes and lock onto the first mode that fires APOProcess live
    Remove-Item -LiteralPath $TraceFile -Force -ErrorAction SilentlyContinue
    $candidateModes = @("LFX", "LFX_Minimal", "SFX", "MFX", "EFX", "CompositeSFX")

    foreach ($mode in $candidateModes) {
        Log-Diag "--- Probing mode: $mode ---"
        Apply-Mode $mode
        Restart-AudioStack

        $hbBefore = Read-IpcHeartbeat
        $probeRes = [ApoCaptureProbe]::PumpCapture($DeviceId)
        Start-Sleep -Milliseconds 120
        $hbAfter = Read-IpcHeartbeat

        Log-Diag ("  mode={0} probe=[{1}] hb={2}->{3}" -f $mode, $probeRes, $hbBefore, $hbAfter)

        if ($hbAfter -gt $hbBefore) {
            $winningMode = $mode
            Log-Diag "SUCCESS: Mode $mode is LIVE inside audiodg.exe (heartbeat $hbBefore -> $hbAfter)!"
            break
        }
    }

    if (-not $winningMode) {
        throw "None of the 6 APO attachment modes incremented the APOProcess heartbeat on $EndpointGuid. Rolling back changes."
    }

    Write-DiagLog
    Write-Output "JIMPEE Direct Mic APO LIVE in $winningMode mode on $EndpointGuid!"
    exit 0
} catch {
    $errMsg = $_.Exception.Message
    Log-Diag "ERROR: $errMsg"
    Log-Diag "Rolling back APO installation to restore original microphone settings..."

    try { Restore-FxPropertiesFromBackup $activeBackup $CLSID } catch { Log-Diag "Rollback FxProperties warning: $($_.Exception.Message)" }
    try { Restore-DisableProtectedAudioDG $activeBackup } catch { Log-Diag "Rollback DisableProtectedAudioDG warning: $($_.Exception.Message)" }
    Remove-Item -LiteralPath "HKLM:\SOFTWARE\Classes\CLSID\$CLSID" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath "HKLM:\SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\$CLSID" -Recurse -Force -ErrorAction SilentlyContinue
    if ($createdFreshBackup -and (Test-Path -LiteralPath $BackupFile)) {
        Remove-Item -LiteralPath $BackupFile -Force -ErrorAction SilentlyContinue
    }
    try { Restart-AudioStack } catch { Log-Diag "Rollback Restart-AudioStack warning: $($_.Exception.Message)" }
    try { Write-DiagLog } catch {}

    [Console]::Error.WriteLine("JIMPEE Direct Mic APO installation failed and was rolled back: $errMsg (see $DiagFile)")
    exit 1
}
