//! Cross-session (User Session 1 <-> audiodg.exe Session 0 LOCAL SERVICE) zero-copy shared memory IPC.
//!
//! Uses file-backed memory maps under `C:\ProgramData\JIMPEE\` so non-admin `jimpee.exe` and
//! `LOCAL SERVICE` `audiodg.exe` share the exact same physical RAM pages without requiring
//! `SeCreateGlobalPrivilege` or any per-frame syscalls.
//!
//! All shared-memory fields are strictly atomic (`AtomicU32` / `AtomicU64`), avoiding any
//! non-atomic data races or Rust aliasing UB, and config updates use a fixed-size binary wire
//! representation so `APOProcess` performs zero heap allocations and zero JSON parsing.

use audio_dsp::{
    AiNoiseCancelConfig, AiNoiseModel, BiquadParams, CompressorConfig, DeEsserConfig, FilterType,
    LimiterConfig, MicDspConfig, MicTelemetry, NoiseGateConfig, NoiseReductionConfig,
    ParametricEqConfig, EQ_BAND_COUNT,
};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const IPC_MAGIC: u32 = 0x4A49_4D50; // "JIMP"
const IPC_MAGIC_INIT: u32 = 0x494E_4954; // "INIT" (3-state atomic init sentinel)
pub const IPC_VERSION: u32 = 2;
pub const IPC_FILE_PATH: &str = r"C:\ProgramData\JIMPEE\mic_dsp_ipc.bin";
/// Legacy constant retained for API compatibility; wire config uses `CONFIG_WIRE_WORDS`.
pub const JSON_BUF_CAP: usize = 3072;
/// Fixed number of 32-bit words in `MicDspWireConfig`.
pub const CONFIG_WIRE_WORDS: usize = 81;

#[inline]
fn sanitize_f32(v: f32, default: f32, min: f32, max: f32) -> f32 {
    if v.is_finite() {
        v.clamp(min, max)
    } else {
        default
    }
}

#[inline]
fn sanitize_sample(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn sanitize_unit(v: f32, default: f32) -> f32 {
    sanitize_f32(v, default, 0.0, 1.0)
}

#[inline]
fn filter_type_to_u32(ft: FilterType) -> u32 {
    match ft {
        FilterType::Peak => 0,
        FilterType::LowShelf => 1,
        FilterType::HighShelf => 2,
        FilterType::LowPass => 3,
        FilterType::HighPass => 4,
    }
}

#[inline]
fn filter_type_from_u32(v: u32) -> FilterType {
    match v {
        0 => FilterType::Peak,
        1 => FilterType::LowShelf,
        2 => FilterType::HighShelf,
        3 => FilterType::LowPass,
        4 => FilterType::HighPass,
        _ => FilterType::Peak,
    }
}

#[inline]
fn ai_model_to_u32(m: AiNoiseModel) -> u32 {
    match m {
        AiNoiseModel::RnNoise => 0,
        AiNoiseModel::DeepFilterNet3 => 1,
    }
}

#[inline]
fn ai_model_from_u32(v: u32) -> AiNoiseModel {
    match v {
        1 => AiNoiseModel::DeepFilterNet3,
        _ => AiNoiseModel::RnNoise,
    }
}

/// Fixed-layout, zero-allocation binary wire representation of `MicDspConfig`.
///
/// Every field is stored as a `u32` (bools as `0`/`1`, enums as discriminants, floats as IEEE-754
/// bit patterns) with zero padding bytes so it transfers losslessly and deterministically across
/// `[AtomicU32; CONFIG_WIRE_WORDS]`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicDspWireConfig {
    pub high_pass_enabled: u32,

    pub ai_nc_enabled: u32,
    pub ai_nc_strength_bits: u32,
    pub ai_nc_model: u32,

    pub nr_bg_enabled: u32,
    pub nr_bg_amount_bits: u32,
    pub nr_impact_enabled: u32,
    pub nr_impact_amount_bits: u32,

    pub gate_enabled: u32,
    pub gate_threshold_db_bits: u32,
    pub gate_auto_threshold: u32,
    pub gate_hysteresis_db_bits: u32,
    pub gate_attack_ms_bits: u32,
    pub gate_hold_ms_bits: u32,
    pub gate_release_ms_bits: u32,

    pub eq_enabled: u32,
    /// Per-band `[enabled, filter_type, freq_hz_bits, gain_db_bits, q_bits]`.
    pub eq_bands: [[u32; 5]; EQ_BAND_COUNT],

    pub de_esser_enabled: u32,
    pub de_esser_amount_bits: u32,
    pub de_esser_freq_hz_bits: u32,

    pub comp_enabled: u32,
    pub comp_threshold_db_bits: u32,
    pub comp_ratio_bits: u32,
    pub comp_knee_db_bits: u32,
    pub comp_attack_ms_bits: u32,
    pub comp_release_ms_bits: u32,
    pub comp_makeup_gain_db_bits: u32,

    pub limiter_enabled: u32,
    pub limiter_ceiling_db_bits: u32,
    pub limiter_release_ms_bits: u32,

    pub sidetone_enabled: u32,
    pub sidetone_volume_bits: u32,
}

const _: () = assert!(std::mem::size_of::<MicDspWireConfig>() == CONFIG_WIRE_WORDS * 4);

impl MicDspWireConfig {
    /// Converts a `MicDspConfig` into its sanitized wire representation.
    pub fn from_config(cfg: &MicDspConfig) -> Self {
        let mut eq_bands = [[0u32; 5]; EQ_BAND_COUNT];
        for (dst, band) in eq_bands.iter_mut().zip(cfg.eq.bands.iter()) {
            *dst = [
                u32::from(band.enabled),
                filter_type_to_u32(band.filter_type),
                sanitize_f32(band.freq_hz, 1000.0, 16.0, 24_000.0).to_bits(),
                sanitize_f32(band.gain_db, 0.0, -24.0, 24.0).to_bits(),
                sanitize_f32(band.q, 1.0, 0.1, 18.0).to_bits(),
            ];
        }

        Self {
            high_pass_enabled: u32::from(cfg.high_pass_enabled),
            ai_nc_enabled: u32::from(cfg.ai_noise_cancel.enabled),
            ai_nc_strength_bits: sanitize_unit(cfg.ai_noise_cancel.strength, 0.80).to_bits(),
            ai_nc_model: ai_model_to_u32(cfg.ai_noise_cancel.model),
            nr_bg_enabled: u32::from(cfg.noise_reduction.background_enabled),
            nr_bg_amount_bits: sanitize_unit(cfg.noise_reduction.background_amount, 0.0).to_bits(),
            nr_impact_enabled: u32::from(cfg.noise_reduction.impact_enabled),
            nr_impact_amount_bits: sanitize_unit(cfg.noise_reduction.impact_amount, 0.0).to_bits(),
            gate_enabled: u32::from(cfg.noise_gate.enabled),
            gate_threshold_db_bits: sanitize_f32(cfg.noise_gate.threshold_db, -42.0, -96.0, 0.0)
                .to_bits(),
            gate_auto_threshold: u32::from(cfg.noise_gate.auto_threshold),
            gate_hysteresis_db_bits: sanitize_f32(cfg.noise_gate.hysteresis_db, 5.0, 0.0, 24.0)
                .to_bits(),
            gate_attack_ms_bits: sanitize_f32(cfg.noise_gate.attack_ms, 4.0, 0.1, 500.0).to_bits(),
            gate_hold_ms_bits: sanitize_f32(cfg.noise_gate.hold_ms, 180.0, 0.0, 2000.0).to_bits(),
            gate_release_ms_bits: sanitize_f32(cfg.noise_gate.release_ms, 160.0, 1.0, 2000.0)
                .to_bits(),
            eq_enabled: u32::from(cfg.eq.enabled),
            eq_bands,
            de_esser_enabled: u32::from(cfg.de_esser.enabled),
            de_esser_amount_bits: sanitize_unit(cfg.de_esser.amount, 0.45).to_bits(),
            de_esser_freq_hz_bits: sanitize_f32(cfg.de_esser.freq_hz, 6200.0, 3500.0, 10_000.0)
                .to_bits(),
            comp_enabled: u32::from(cfg.compressor.enabled),
            comp_threshold_db_bits: sanitize_f32(cfg.compressor.threshold_db, -20.0, -60.0, 0.0)
                .to_bits(),
            comp_ratio_bits: sanitize_f32(cfg.compressor.ratio, 3.5, 1.0, 20.0).to_bits(),
            comp_knee_db_bits: sanitize_f32(cfg.compressor.knee_db, 6.0, 0.0, 24.0).to_bits(),
            comp_attack_ms_bits: sanitize_f32(cfg.compressor.attack_ms, 8.0, 0.1, 500.0).to_bits(),
            comp_release_ms_bits: sanitize_f32(cfg.compressor.release_ms, 120.0, 1.0, 2000.0)
                .to_bits(),
            comp_makeup_gain_db_bits: sanitize_f32(cfg.compressor.makeup_gain_db, 3.0, -12.0, 24.0)
                .to_bits(),
            limiter_enabled: u32::from(cfg.limiter.enabled),
            limiter_ceiling_db_bits: sanitize_f32(cfg.limiter.ceiling_db, -0.5, -12.0, 0.0)
                .to_bits(),
            limiter_release_ms_bits: sanitize_f32(cfg.limiter.release_ms, 50.0, 1.0, 1000.0)
                .to_bits(),
            sidetone_enabled: u32::from(cfg.sidetone_enabled),
            sidetone_volume_bits: sanitize_unit(cfg.sidetone_volume, 0.35).to_bits(),
        }
    }

    /// Converts wire representation back into a validated, sanitized `MicDspConfig` with zero allocations.
    pub fn to_config(self) -> MicDspConfig {
        let mut bands = [BiquadParams::default(); EQ_BAND_COUNT];
        for (dst, raw) in bands.iter_mut().zip(self.eq_bands.iter()) {
            *dst = BiquadParams {
                enabled: raw[0] != 0,
                filter_type: filter_type_from_u32(raw[1]),
                freq_hz: sanitize_f32(f32::from_bits(raw[2]), 1000.0, 16.0, 24_000.0),
                gain_db: sanitize_f32(f32::from_bits(raw[3]), 0.0, -24.0, 24.0),
                q: sanitize_f32(f32::from_bits(raw[4]), 1.0, 0.1, 18.0),
            };
        }

        MicDspConfig {
            high_pass_enabled: self.high_pass_enabled != 0,
            ai_noise_cancel: AiNoiseCancelConfig {
                enabled: self.ai_nc_enabled != 0,
                strength: sanitize_unit(f32::from_bits(self.ai_nc_strength_bits), 0.80),
                model: ai_model_from_u32(self.ai_nc_model),
            },
            noise_reduction: NoiseReductionConfig {
                background_enabled: self.nr_bg_enabled != 0,
                background_amount: sanitize_unit(f32::from_bits(self.nr_bg_amount_bits), 0.0),
                impact_enabled: self.nr_impact_enabled != 0,
                impact_amount: sanitize_unit(f32::from_bits(self.nr_impact_amount_bits), 0.0),
            },
            noise_gate: NoiseGateConfig {
                enabled: self.gate_enabled != 0,
                threshold_db: sanitize_f32(
                    f32::from_bits(self.gate_threshold_db_bits),
                    -42.0,
                    -96.0,
                    0.0,
                ),
                auto_threshold: self.gate_auto_threshold != 0,
                hysteresis_db: sanitize_f32(
                    f32::from_bits(self.gate_hysteresis_db_bits),
                    5.0,
                    0.0,
                    24.0,
                ),
                attack_ms: sanitize_f32(f32::from_bits(self.gate_attack_ms_bits), 4.0, 0.1, 500.0),
                hold_ms: sanitize_f32(f32::from_bits(self.gate_hold_ms_bits), 180.0, 0.0, 2000.0),
                release_ms: sanitize_f32(
                    f32::from_bits(self.gate_release_ms_bits),
                    160.0,
                    1.0,
                    2000.0,
                ),
            },
            eq: ParametricEqConfig {
                enabled: self.eq_enabled != 0,
                bands,
            },
            de_esser: DeEsserConfig {
                enabled: self.de_esser_enabled != 0,
                amount: sanitize_unit(f32::from_bits(self.de_esser_amount_bits), 0.45),
                freq_hz: sanitize_f32(
                    f32::from_bits(self.de_esser_freq_hz_bits),
                    6200.0,
                    3500.0,
                    10_000.0,
                ),
            },
            compressor: CompressorConfig {
                enabled: self.comp_enabled != 0,
                threshold_db: sanitize_f32(
                    f32::from_bits(self.comp_threshold_db_bits),
                    -20.0,
                    -60.0,
                    0.0,
                ),
                ratio: sanitize_f32(f32::from_bits(self.comp_ratio_bits), 3.5, 1.0, 20.0),
                knee_db: sanitize_f32(f32::from_bits(self.comp_knee_db_bits), 6.0, 0.0, 24.0),
                attack_ms: sanitize_f32(f32::from_bits(self.comp_attack_ms_bits), 8.0, 0.1, 500.0),
                release_ms: sanitize_f32(
                    f32::from_bits(self.comp_release_ms_bits),
                    120.0,
                    1.0,
                    2000.0,
                ),
                makeup_gain_db: sanitize_f32(
                    f32::from_bits(self.comp_makeup_gain_db_bits),
                    3.0,
                    -12.0,
                    24.0,
                ),
            },
            limiter: LimiterConfig {
                enabled: self.limiter_enabled != 0,
                ceiling_db: sanitize_f32(
                    f32::from_bits(self.limiter_ceiling_db_bits),
                    -0.5,
                    -12.0,
                    0.0,
                ),
                release_ms: sanitize_f32(
                    f32::from_bits(self.limiter_release_ms_bits),
                    50.0,
                    1.0,
                    1000.0,
                ),
            },
            sidetone_enabled: self.sidetone_enabled != 0,
            sidetone_volume: sanitize_unit(f32::from_bits(self.sidetone_volume_bits), 0.35),
        }
    }

    /// Serializes wire fields into a flat word array (100% safe, zero-alloc).
    pub fn to_words(&self) -> [u32; CONFIG_WIRE_WORDS] {
        let mut w = [0u32; CONFIG_WIRE_WORDS];
        let mut i = 0usize;
        let mut push = |val: u32| {
            w[i] = val;
            i += 1;
        };

        push(self.high_pass_enabled);
        push(self.ai_nc_enabled);
        push(self.ai_nc_strength_bits);
        push(self.ai_nc_model);
        push(self.nr_bg_enabled);
        push(self.nr_bg_amount_bits);
        push(self.nr_impact_enabled);
        push(self.nr_impact_amount_bits);
        push(self.gate_enabled);
        push(self.gate_threshold_db_bits);
        push(self.gate_auto_threshold);
        push(self.gate_hysteresis_db_bits);
        push(self.gate_attack_ms_bits);
        push(self.gate_hold_ms_bits);
        push(self.gate_release_ms_bits);
        push(self.eq_enabled);
        for band in &self.eq_bands {
            for &word in band {
                push(word);
            }
        }
        push(self.de_esser_enabled);
        push(self.de_esser_amount_bits);
        push(self.de_esser_freq_hz_bits);
        push(self.comp_enabled);
        push(self.comp_threshold_db_bits);
        push(self.comp_ratio_bits);
        push(self.comp_knee_db_bits);
        push(self.comp_attack_ms_bits);
        push(self.comp_release_ms_bits);
        push(self.comp_makeup_gain_db_bits);
        push(self.limiter_enabled);
        push(self.limiter_ceiling_db_bits);
        push(self.limiter_release_ms_bits);
        push(self.sidetone_enabled);
        push(self.sidetone_volume_bits);

        debug_assert_eq!(i, CONFIG_WIRE_WORDS);
        w
    }

    /// Reconstructs wire fields from a flat word array (100% safe, zero-alloc).
    pub fn from_words(w: &[u32; CONFIG_WIRE_WORDS]) -> Self {
        let mut i = 0usize;
        let mut next = || -> u32 {
            let v = w[i];
            i += 1;
            v
        };

        let high_pass_enabled = next();
        let ai_nc_enabled = next();
        let ai_nc_strength_bits = next();
        let ai_nc_model = next();
        let nr_bg_enabled = next();
        let nr_bg_amount_bits = next();
        let nr_impact_enabled = next();
        let nr_impact_amount_bits = next();
        let gate_enabled = next();
        let gate_threshold_db_bits = next();
        let gate_auto_threshold = next();
        let gate_hysteresis_db_bits = next();
        let gate_attack_ms_bits = next();
        let gate_hold_ms_bits = next();
        let gate_release_ms_bits = next();
        let eq_enabled = next();

        let mut eq_bands = [[0u32; 5]; EQ_BAND_COUNT];
        for band in &mut eq_bands {
            for slot in band.iter_mut() {
                *slot = next();
            }
        }

        let de_esser_enabled = next();
        let de_esser_amount_bits = next();
        let de_esser_freq_hz_bits = next();
        let comp_enabled = next();
        let comp_threshold_db_bits = next();
        let comp_ratio_bits = next();
        let comp_knee_db_bits = next();
        let comp_attack_ms_bits = next();
        let comp_release_ms_bits = next();
        let comp_makeup_gain_db_bits = next();
        let limiter_enabled = next();
        let limiter_ceiling_db_bits = next();
        let limiter_release_ms_bits = next();
        let sidetone_enabled = next();
        let sidetone_volume_bits = next();

        debug_assert_eq!(i, CONFIG_WIRE_WORDS);

        Self {
            high_pass_enabled,
            ai_nc_enabled,
            ai_nc_strength_bits,
            ai_nc_model,
            nr_bg_enabled,
            nr_bg_amount_bits,
            nr_impact_enabled,
            nr_impact_amount_bits,
            gate_enabled,
            gate_threshold_db_bits,
            gate_auto_threshold,
            gate_hysteresis_db_bits,
            gate_attack_ms_bits,
            gate_hold_ms_bits,
            gate_release_ms_bits,
            eq_enabled,
            eq_bands,
            de_esser_enabled,
            de_esser_amount_bits,
            de_esser_freq_hz_bits,
            comp_enabled,
            comp_threshold_db_bits,
            comp_ratio_bits,
            comp_knee_db_bits,
            comp_attack_ms_bits,
            comp_release_ms_bits,
            comp_makeup_gain_db_bits,
            limiter_enabled,
            limiter_ceiling_db_bits,
            limiter_release_ms_bits,
            sidetone_enabled,
            sidetone_volume_bits,
        }
    }
}

/// Fixed-layout shared memory block (`<= 4096` bytes) shared between `jimpee.exe` and `jimpee_apo.dll`.
///
/// Installer-compatible header offsets (`magic=0`, `config_seq=8`, `apo_heartbeat=24`,
/// `apo_sample_rate=32`, `apo_channels=36`) are strictly preserved.
#[repr(C)]
pub struct SharedMicIpc {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    /// Seqlock counter: odd while writer is updating `config_words`, even when stable (never 0 once written).
    pub config_seq: AtomicU32,
    pub mic_muted: AtomicU32,
    pub mic_volume_bits: AtomicU32,
    pub config_word_count: AtomicU32,

    /// Written by `jimpee_apo.dll` inside `APOProcess` (offset 24 — read by `install_mic_apo.ps1`).
    pub apo_heartbeat: AtomicU64,
    pub apo_sample_rate: AtomicU32,
    pub apo_channels: AtomicU32,
    pub peak_bits: AtomicU32,
    pub rms_bits: AtomicU32,
    pub vad_bits: AtomicU32,
    pub gate_open: AtomicU32,
    pub eff_gate_db_bits: AtomicU32,
    pub comp_gr_bits: AtomicU32,
    pub waveform_bits: [AtomicU32; 32],

    /// Monotonic heartbeat pulsed by host (`jimpee.exe`). Zero means host heartbeat is disabled.
    pub host_heartbeat: AtomicU64,
    /// Atomic wire-format `MicDspConfig` words guarded by `config_seq`.
    pub config_words: [AtomicU32; CONFIG_WIRE_WORDS],
    /// Seqlock counter guarding live telemetry & waveform snapshots written by `jimpee_apo.dll`.
    pub telemetry_seq: AtomicU32,
}

pub const SHARED_IPC_SIZE: usize = std::mem::size_of::<SharedMicIpc>();

const _: () = assert!(SHARED_IPC_SIZE <= 4096);
const _: () = assert!(std::mem::offset_of!(SharedMicIpc, magic) == 0);
const _: () = assert!(std::mem::offset_of!(SharedMicIpc, config_seq) == 8);
const _: () = assert!(std::mem::offset_of!(SharedMicIpc, apo_heartbeat) == 24);
const _: () = assert!(std::mem::offset_of!(SharedMicIpc, apo_sample_rate) == 32);
const _: () = assert!(std::mem::offset_of!(SharedMicIpc, apo_channels) == 36);

#[derive(Debug, Clone)]
pub struct ApoLiveTelemetry {
    pub heartbeat: u64,
    pub sample_rate: u32,
    pub channels: u32,
    pub telemetry: MicTelemetry,
    pub waveform: Vec<f32>,
}

/// Hardened Windows file + view mapping helper shared by both IPC structures.
#[cfg(windows)]
mod win_map {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE};
    use windows::Win32::Security::{
        AddAccessAllowedAce, AllocateAndInitializeSid, FreeSid, InitializeAcl,
        InitializeSecurityDescriptor, SetSecurityDescriptorDacl, ACL, ACL_REVISION,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_CREATOR_SID_AUTHORITY,
        SECURITY_DESCRIPTOR, SECURITY_NT_AUTHORITY,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, GetFileType, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, OPEN_ALWAYS,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
    };

    const GENERIC_READ_WRITE: u32 = 0xC000_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const FILE_GENERIC_RW: u32 = 0x0012_0089 | 0x0012_0116; // FILE_GENERIC_READ | FILE_GENERIC_WRITE
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const SECURITY_INTERACTIVE_RID: u32 = 4;
    const SECURITY_LOCAL_SYSTEM_RID: u32 = 18;
    const SECURITY_LOCAL_SERVICE_RID: u32 = 19;
    const SECURITY_BUILTIN_DOMAIN_RID: u32 = 32;
    const DOMAIN_ALIAS_RID_ADMINS: u32 = 544;
    const SECURITY_OWNER_RIGHTS_RID: u32 = 4;

    struct OwnedSid(PSID);

    impl OwnedSid {
        unsafe fn allocate(
            authority: *const windows::Win32::Security::SID_IDENTIFIER_AUTHORITY,
            sub_count: u8,
            sub0: u32,
            sub1: u32,
        ) -> Option<Self> {
            let mut psid = PSID::default();
            AllocateAndInitializeSid(
                authority, sub_count, sub0, sub1, 0, 0, 0, 0, 0, 0, &mut psid,
            )
            .ok()?;
            Some(Self(psid))
        }
    }

    impl Drop for OwnedSid {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = FreeSid(self.0);
                }
            }
        }
    }

    /// Builds a restrictive DACL granting access only to SYSTEM, Administrators, LOCAL SERVICE
    /// (`audiodg.exe`), INTERACTIVE user, and OWNER RIGHTS (creating user / test runner).
    struct IpcSecurityDescriptor {
        _sids: Vec<OwnedSid>,
        _acl_buf: Vec<u32>,
        sd: SECURITY_DESCRIPTOR,
    }

    impl IpcSecurityDescriptor {
        unsafe fn new() -> Option<Self> {
            let sid_system =
                OwnedSid::allocate(&SECURITY_NT_AUTHORITY, 1, SECURITY_LOCAL_SYSTEM_RID, 0)?;
            let sid_local_svc =
                OwnedSid::allocate(&SECURITY_NT_AUTHORITY, 1, SECURITY_LOCAL_SERVICE_RID, 0)?;
            let sid_admins = OwnedSid::allocate(
                &SECURITY_NT_AUTHORITY,
                2,
                SECURITY_BUILTIN_DOMAIN_RID,
                DOMAIN_ALIAS_RID_ADMINS,
            )?;
            let sid_interactive =
                OwnedSid::allocate(&SECURITY_NT_AUTHORITY, 1, SECURITY_INTERACTIVE_RID, 0)?;
            let sid_owner = OwnedSid::allocate(
                &SECURITY_CREATOR_SID_AUTHORITY,
                1,
                SECURITY_OWNER_RIGHTS_RID,
                0,
            )?;

            // 512 bytes (128 u32 words) comfortably fits 5 ACEs (~128 bytes total) with u32 alignment.
            let mut acl_buf = vec![0u32; 128];
            let acl_ptr = acl_buf.as_mut_ptr() as *mut ACL;
            let acl_bytes = (acl_buf.len() * std::mem::size_of::<u32>()) as u32;
            InitializeAcl(acl_ptr, acl_bytes, ACL_REVISION).ok()?;

            AddAccessAllowedAce(acl_ptr, ACL_REVISION, GENERIC_ALL, sid_system.0).ok()?;
            AddAccessAllowedAce(acl_ptr, ACL_REVISION, GENERIC_ALL, sid_admins.0).ok()?;
            AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_GENERIC_RW, sid_local_svc.0).ok()?;
            AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_GENERIC_RW, sid_interactive.0).ok()?;
            AddAccessAllowedAce(acl_ptr, ACL_REVISION, GENERIC_ALL, sid_owner.0).ok()?;

            let mut sd = SECURITY_DESCRIPTOR::default();
            let psd = PSECURITY_DESCRIPTOR((&mut sd as *mut SECURITY_DESCRIPTOR).cast::<c_void>());
            InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION).ok()?;
            SetSecurityDescriptorDacl(psd, BOOL(1), Some(acl_ptr as *const ACL), BOOL(0)).ok()?;

            Some(Self {
                _sids: vec![
                    sid_system,
                    sid_local_svc,
                    sid_admins,
                    sid_interactive,
                    sid_owner,
                ],
                _acl_buf: acl_buf,
                sd,
            })
        }

        fn as_security_attributes(&mut self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: (&mut self.sd as *mut SECURITY_DESCRIPTOR).cast::<c_void>(),
                bInheritHandle: BOOL(0),
            }
        }
    }

    pub struct MappedFileView {
        pub file_handle: HANDLE,
        pub mapping_handle: HANDLE,
        pub view_ptr: *mut c_void,
    }

    /// Opens or creates a regular, non-reparse, single-link disk file and maps it read/write.
    pub fn open_hardened_view(file_path: &str, map_size: usize) -> Option<MappedFileView> {
        let map_size_u32 = u32::try_from(map_size).ok()?;
        if map_size_u32 == 0 {
            return None;
        }

        let path = PathBuf::from(file_path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let wide: Vec<u16> = file_path.encode_utf16().chain(std::iter::once(0)).collect();

        unsafe {
            let mut sec_desc = IpcSecurityDescriptor::new();
            let sa = sec_desc.as_mut().map(|d| d.as_security_attributes());
            let sa_ptr = sa.as_ref().map(|a| a as *const SECURITY_ATTRIBUTES);

            // Drop FILE_SHARE_DELETE to prevent unlink/replace split-brain & symlink swaps,
            // and pass FILE_FLAG_OPEN_REPARSE_POINT so symlinks/junctions are never followed.
            let file_handle = CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                sa_ptr,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .ok()?;

            // Verify this is a genuine regular disk file (not a pipe, symlink/reparse point, or hardlink).
            if GetFileType(file_handle) != FILE_TYPE_DISK {
                let _ = CloseHandle(file_handle);
                return None;
            }
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if GetFileInformationByHandle(file_handle, &mut info).is_err()
                || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                || info.nNumberOfLinks != 1
            {
                let _ = CloseHandle(file_handle);
                return None;
            }

            let mapping_handle = match CreateFileMappingW(
                file_handle,
                None,
                PAGE_READWRITE,
                0,
                map_size_u32,
                PCWSTR::null(),
            ) {
                Ok(h) => h,
                Err(_) => {
                    let _ = CloseHandle(file_handle);
                    return None;
                }
            };

            let view = MapViewOfFile(
                mapping_handle,
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                map_size,
            );
            if view.Value.is_null() {
                let _ = CloseHandle(mapping_handle);
                let _ = CloseHandle(file_handle);
                return None;
            }

            Some(MappedFileView {
                file_handle,
                mapping_handle,
                view_ptr: view.Value,
            })
        }
    }

    pub unsafe fn close_view(ptr: *mut c_void, mapping_handle: HANDLE, file_handle: HANDLE) {
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: ptr });
        let _ = CloseHandle(mapping_handle);
        let _ = CloseHandle(file_handle);
    }
}

/// 3-state atomic header initialization (`0/stale -> IPC_MAGIC_INIT -> expected_magic`).
/// Ensures defaults and `version` are completely written before `magic` is published with `Release`.
fn init_header_atomic<F>(
    magic: &AtomicU32,
    version: &AtomicU32,
    expected_magic: u32,
    expected_version: u32,
    write_defaults: F,
) where
    F: FnOnce(),
{
    if magic.load(Ordering::Acquire) == expected_magic
        && version.load(Ordering::Acquire) == expected_version
    {
        return;
    }

    let mut write_defaults = Some(write_defaults);
    for _ in 0..200 {
        let cur_magic = magic.load(Ordering::Acquire);
        let cur_ver = version.load(Ordering::Acquire);
        if cur_magic == expected_magic && cur_ver == expected_version {
            return;
        }
        if cur_magic == IPC_MAGIC_INIT {
            std::thread::yield_now();
            continue;
        }
        if magic
            .compare_exchange(
                cur_magic,
                IPC_MAGIC_INIT,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            if let Some(init_fn) = write_defaults.take() {
                init_fn();
            }
            version.store(expected_version, Ordering::Release);
            magic.store(expected_magic, Ordering::Release);
            return;
        }
    }

    // Recovery fallback if a previous process crashed while holding IPC_MAGIC_INIT.
    if magic
        .compare_exchange(
            IPC_MAGIC_INIT,
            IPC_MAGIC_INIT,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        if let Some(init_fn) = write_defaults.take() {
            init_fn();
        }
        version.store(expected_version, Ordering::Release);
        magic.store(expected_magic, Ordering::Release);
    }
}

/// Safe RAII handle to the mapped `SharedMicIpc` memory block.
pub struct MappedMicIpc {
    #[cfg(windows)]
    file_handle: windows::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    mapping_handle: windows::Win32::Foundation::HANDLE,
    ptr: *mut SharedMicIpc,
    /// Host-side write serializer (never acquired by APO real-time reader/telemetry methods).
    write_lock: Mutex<()>,
}

unsafe impl Send for MappedMicIpc {}
unsafe impl Sync for MappedMicIpc {}

impl MappedMicIpc {
    /// Opens (or creates) `C:\ProgramData\JIMPEE\mic_dsp_ipc.bin` and maps it into memory.
    pub fn open_or_create() -> Option<Self> {
        Self::open_or_create_at(IPC_FILE_PATH)
    }

    /// Opens (or creates) a shared-memory IPC file at a specific path (also used by unit tests).
    pub fn open_or_create_at(file_path: &str) -> Option<Self> {
        #[cfg(not(windows))]
        {
            let _ = file_path;
            None
        }

        #[cfg(windows)]
        {
            let map_size = SHARED_IPC_SIZE.max(4096);
            let mapped = win_map::open_hardened_view(file_path, map_size)?;
            let ptr = mapped.view_ptr as *mut SharedMicIpc;
            let shm = unsafe { &*ptr };

            init_header_atomic(&shm.magic, &shm.version, IPC_MAGIC, IPC_VERSION, || {
                shm.config_seq.store(0, Ordering::Relaxed);
                shm.mic_muted.store(0, Ordering::Relaxed);
                shm.mic_volume_bits
                    .store(1.0_f32.to_bits(), Ordering::Relaxed);
                shm.config_word_count.store(0, Ordering::Relaxed);
                shm.apo_heartbeat.store(0, Ordering::Relaxed);
                shm.apo_sample_rate.store(0, Ordering::Relaxed);
                shm.apo_channels.store(0, Ordering::Relaxed);
                shm.peak_bits.store(0, Ordering::Relaxed);
                shm.rms_bits.store(0, Ordering::Relaxed);
                shm.vad_bits.store(0, Ordering::Relaxed);
                shm.gate_open.store(0, Ordering::Relaxed);
                shm.eff_gate_db_bits.store(0, Ordering::Relaxed);
                shm.comp_gr_bits.store(0, Ordering::Relaxed);
                for slot in &shm.waveform_bits {
                    slot.store(0, Ordering::Relaxed);
                }
                shm.host_heartbeat.store(0, Ordering::Relaxed);
                for slot in &shm.config_words {
                    slot.store(0, Ordering::Relaxed);
                }
                shm.telemetry_seq.store(0, Ordering::Relaxed);
            });

            Some(Self {
                file_handle: mapped.file_handle,
                mapping_handle: mapped.mapping_handle,
                ptr,
                write_lock: Mutex::new(()),
            })
        }
    }

    #[inline]
    fn inner(&self) -> &SharedMicIpc {
        // Sound: `SharedMicIpc` consists exclusively of `AtomicU32` / `AtomicU64` fields,
        // and `self.ptr` points to a 64 KB-aligned mapped view valid until `Drop`.
        unsafe { &*self.ptr }
    }

    /// Pulses the host liveness heartbeat so `jimpee_apo.dll` knows `jimpee.exe` is alive.
    #[inline]
    pub fn pulse_host_heartbeat(&self) {
        self.inner().host_heartbeat.fetch_add(1, Ordering::Release);
    }

    /// Reads the host liveness heartbeat (`0` if host heartbeat mode has not been enabled).
    #[inline]
    pub fn host_heartbeat(&self) -> u64 {
        self.inner().host_heartbeat.load(Ordering::Acquire)
    }

    /// Called by `jimpee.exe` whenever Mic DSP settings, volume, or mute change.
    pub fn write_mic_config(&self, cfg: &MicDspConfig, volume: f32, muted: bool) {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let shm = self.inner();

        let vol = sanitize_unit(volume, 1.0);
        shm.mic_volume_bits.store(vol.to_bits(), Ordering::Release);
        shm.mic_muted.store(u32::from(muted), Ordering::Release);

        // Keep host heartbeat fresh if the caller has opted into host heartbeat tracking.
        if shm.host_heartbeat.load(Ordering::Relaxed) != 0 {
            shm.host_heartbeat.fetch_add(1, Ordering::Release);
        }

        let words = MicDspWireConfig::from_config(cfg).to_words();

        // Begin seqlock write (bump to odd, then Release fence before atomic payload writes)
        let cur = shm.config_seq.load(Ordering::Relaxed);
        let odd = if cur.is_multiple_of(2) {
            cur.wrapping_add(1)
        } else {
            cur
        };
        shm.config_seq.store(odd, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);

        shm.config_word_count
            .store(CONFIG_WIRE_WORDS as u32, Ordering::Relaxed);
        for (slot, &word) in shm.config_words.iter().zip(words.iter()) {
            slot.store(word, Ordering::Relaxed);
        }

        // Finish seqlock write (bump to even; skip 0 on u32 wraparound so seq 0 remains "empty")
        let mut even = odd.wrapping_add(1);
        if even == 0 {
            even = 2;
        }
        shm.config_seq.store(even, Ordering::Release);
    }

    /// Called by `jimpee_apo.dll` inside `APOProcess` to check if config changed.
    /// Zero allocations, zero locks, single atomic load when unchanged.
    #[inline]
    pub fn poll_mic_config(&self, last_seq: &mut u32) -> Option<MicDspConfig> {
        let shm = self.inner();
        let seq1 = shm.config_seq.load(Ordering::Acquire);
        if seq1 == 0 || seq1 == *last_seq || !seq1.is_multiple_of(2) {
            return None;
        }
        let word_count = shm.config_word_count.load(Ordering::Relaxed) as usize;
        if word_count != CONFIG_WIRE_WORDS {
            return None;
        }

        let mut words = [0u32; CONFIG_WIRE_WORDS];
        for (dst, src) in words.iter_mut().zip(shm.config_words.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        std::sync::atomic::fence(Ordering::Acquire);
        let seq2 = shm.config_seq.load(Ordering::Relaxed);
        if seq1 != seq2 {
            // Writer was mid-update; try again next audio block
            return None;
        }
        *last_seq = seq2;
        Some(MicDspWireConfig::from_words(&words).to_config())
    }

    #[inline]
    pub fn read_gain_and_mute(&self) -> (f32, bool) {
        let shm = self.inner();
        let raw_vol = f32::from_bits(shm.mic_volume_bits.load(Ordering::Acquire));
        let vol = sanitize_unit(raw_vol, 1.0);
        let muted = shm.mic_muted.load(Ordering::Acquire) != 0;
        (vol, muted)
    }

    /// Called by `jimpee_apo.dll` after processing a frame block (zero allocations, lock-free).
    pub fn write_apo_telemetry(
        &self,
        sample_rate: u32,
        channels: u32,
        telemetry: MicTelemetry,
        waveform_32: &[f32; 32],
    ) {
        let shm = self.inner();

        let cur = shm.telemetry_seq.load(Ordering::Relaxed);
        let odd = if cur.is_multiple_of(2) {
            cur.wrapping_add(1)
        } else {
            cur
        };
        shm.telemetry_seq.store(odd, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);

        shm.apo_sample_rate.store(sample_rate, Ordering::Relaxed);
        shm.apo_channels.store(channels, Ordering::Relaxed);
        shm.peak_bits.store(
            sanitize_f32(telemetry.peak, 0.0, 0.0, 4.0).to_bits(),
            Ordering::Relaxed,
        );
        shm.rms_bits.store(
            sanitize_f32(telemetry.rms, 0.0, 0.0, 4.0).to_bits(),
            Ordering::Relaxed,
        );
        shm.vad_bits.store(
            sanitize_unit(telemetry.vad_probability, 0.0).to_bits(),
            Ordering::Relaxed,
        );
        shm.gate_open
            .store(u32::from(telemetry.gate_open), Ordering::Relaxed);
        shm.eff_gate_db_bits.store(
            sanitize_f32(telemetry.effective_gate_threshold_db, -42.0, -120.0, 0.0).to_bits(),
            Ordering::Relaxed,
        );
        shm.comp_gr_bits.store(
            sanitize_f32(telemetry.compressor_gr_db, 0.0, -60.0, 0.0).to_bits(),
            Ordering::Relaxed,
        );
        for (slot, &w) in shm.waveform_bits.iter().zip(waveform_32.iter()) {
            slot.store(sanitize_sample(w).to_bits(), Ordering::Relaxed);
        }

        shm.telemetry_seq
            .store(odd.wrapping_add(1), Ordering::Release);
        shm.apo_heartbeat.fetch_add(1, Ordering::Release);
    }

    /// Called by `jimpee.exe` to read live APO heartbeat & telemetry without torn snapshots.
    pub fn read_apo_telemetry(&self) -> ApoLiveTelemetry {
        let shm = self.inner();

        let read_once = || -> (u32, u32, ApoLiveTelemetry) {
            let seq1 = shm.telemetry_seq.load(Ordering::Acquire);
            // Always Acquire apo_heartbeat before Relaxed payload loads.
            let heartbeat = shm.apo_heartbeat.load(Ordering::Acquire);
            let sample_rate = shm.apo_sample_rate.load(Ordering::Relaxed);
            let channels = shm.apo_channels.load(Ordering::Relaxed);
            let peak = sanitize_f32(
                f32::from_bits(shm.peak_bits.load(Ordering::Relaxed)),
                0.0,
                0.0,
                4.0,
            );
            let rms = sanitize_f32(
                f32::from_bits(shm.rms_bits.load(Ordering::Relaxed)),
                0.0,
                0.0,
                4.0,
            );
            let vad_probability =
                sanitize_unit(f32::from_bits(shm.vad_bits.load(Ordering::Relaxed)), 0.0);
            let gate_open = shm.gate_open.load(Ordering::Relaxed) != 0;
            let effective_gate_threshold_db = sanitize_f32(
                f32::from_bits(shm.eff_gate_db_bits.load(Ordering::Relaxed)),
                -42.0,
                -120.0,
                0.0,
            );
            let compressor_gr_db = sanitize_f32(
                f32::from_bits(shm.comp_gr_bits.load(Ordering::Relaxed)),
                0.0,
                -60.0,
                0.0,
            );
            let mut waveform = Vec::with_capacity(32);
            for slot in &shm.waveform_bits {
                waveform.push(sanitize_sample(f32::from_bits(
                    slot.load(Ordering::Relaxed),
                )));
            }
            std::sync::atomic::fence(Ordering::Acquire);
            let seq2 = shm.telemetry_seq.load(Ordering::Relaxed);

            (
                seq1,
                seq2,
                ApoLiveTelemetry {
                    heartbeat,
                    sample_rate,
                    channels,
                    telemetry: MicTelemetry {
                        peak,
                        rms,
                        vad_probability,
                        gate_open,
                        effective_gate_threshold_db,
                        compressor_gr_db,
                    },
                    waveform,
                },
            )
        };

        for _ in 0..4 {
            let (seq1, seq2, snapshot) = read_once();
            if seq1 == seq2 && seq1.is_multiple_of(2) {
                return snapshot;
            }
            std::hint::spin_loop();
        }
        read_once().2
    }
}

impl Drop for MappedMicIpc {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            win_map::close_view(self.ptr.cast(), self.mapping_handle, self.file_handle);
        }
    }
}

// ============================================================================
// Cross-session Lock-Free Soundboard Audio Ring Buffer (jimpee.exe -> jimpee_apo.dll)
// ============================================================================

pub const SOUNDBOARD_IPC_MAGIC: u32 = 0x4A4D_5342; // "JMSB"
pub const SOUNDBOARD_IPC_VERSION: u32 = 2;
pub const SOUNDBOARD_IPC_PATH: &str = r"C:\ProgramData\JIMPEE\soundboard_ipc.bin";
pub const SOUNDBOARD_RING_CAP: usize = 16_384; // ~341 ms @ 48 kHz mono (power of 2)
const SOUNDBOARD_RING_MASK: usize = SOUNDBOARD_RING_CAP - 1;
const SOUNDBOARD_READY_FRESHNESS: Duration = Duration::from_secs(3);
/// How far ahead of real time the producer writes (60 ms), so a late wakeup is never heard.
pub const SOUNDBOARD_LEAD_SAMPLES: usize = 2_880;
/// Audio a listener waits for before it starts, or restarts after running dry (40 ms).
const SOUNDBOARD_START_SAMPLES: usize = 1_920;
/// A listener further behind than this (200 ms) was paused: it drops the old audio and rejoins live.
const SOUNDBOARD_MAX_LAG_SAMPLES: usize = 9_600;
/// `apo_reader_rev` of the first `jimpee_apo.dll` whose instances each follow the ring on their own.
const SOUNDBOARD_READER_REV: u32 = 1;

/// Fixed-layout lock-free mono 48 kHz broadcast ring shared between `jimpee.exe` and `jimpee_apo.dll`.
/// Mixed POST-AI-NC & POST-GATE inside `jimpee_apo.dll` so soundboard clips stay 100% crisp.
///
/// One producer, any number of listeners: Windows runs one APO instance per app recording the mic
/// (JIMPEE itself, Discord, OBS...). Each listener keeps its own position in `SoundboardReader`, so
/// they all hear the whole clip. The producer paces itself on the clock and never waits for them.
/// - Producer (`jimpee.exe`) exclusively writes `write_pos`, `active_flag`, `clear_gen`, `flush_pos`.
/// - Listeners (`jimpee_apo.dll`) only write `read_pos`, `apo_sb_ready` and `apo_reader_rev`.
#[repr(C)]
pub struct SharedSoundboardIpc {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub sample_rate: AtomicU32,
    pub active_flag: AtomicU32,
    pub write_pos: AtomicU64,
    /// Position of the last listener served. Only read by `jimpee.exe` 0.2.3 and older.
    pub read_pos: AtomicU64,
    /// Producer-owned monotonic generation incremented on `clear()`.
    pub clear_gen: AtomicU64,
    /// Producer-owned target write position captured at `clear()`, consumed by `pop_samples()`.
    pub flush_pos: AtomicU64,
    /// Monotonic counter incremented by listeners on every `pop_samples()` call.
    pub apo_sb_ready: AtomicU32,
    /// `SOUNDBOARD_READER_REV` of the running `jimpee_apo.dll` (0 up to version 0.2.3).
    pub apo_reader_rev: AtomicU32,
    pub samples: [AtomicU32; SOUNDBOARD_RING_CAP],
}

pub const SHARED_SOUNDBOARD_IPC_SIZE: usize = std::mem::size_of::<SharedSoundboardIpc>();

const _: () = assert!(SHARED_SOUNDBOARD_IPC_SIZE <= 65_600);
const _: () = assert!(SOUNDBOARD_RING_CAP.is_power_of_two());

struct ReadyTracker {
    last_seen: u32,
    last_advance: Option<Instant>,
}

/// One listener's private position in the soundboard ring.
struct SoundboardReader {
    cursor: u64,
    clear_gen: u64,
    /// False until enough audio is buffered to play without holes.
    playing: bool,
    /// Samples of silence returned while waiting for that audio.
    waited: usize,
}

impl SoundboardReader {
    fn jump_to(&mut self, pos: u64) {
        self.cursor = pos;
        self.playing = false;
        self.waited = 0;
    }
}

pub struct MappedSoundboardIpc {
    #[cfg(windows)]
    file_handle: windows::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    mapping_handle: windows::Win32::Foundation::HANDLE,
    ptr: *mut SharedSoundboardIpc,
    /// Serializes host-side `push_samples` and `clear` across UI/decode/soundboard threads.
    /// Never acquired inside `pop_samples()` (APO RT thread).
    producer_lock: Mutex<()>,
    /// Listener state of this handle, private to it (`pop_samples` takes `&mut self`).
    reader: SoundboardReader,
    /// Host-side freshness tracker for `is_apo_soundboard_ready()`.
    ready_tracker: Mutex<ReadyTracker>,
}

unsafe impl Send for MappedSoundboardIpc {}
unsafe impl Sync for MappedSoundboardIpc {}

impl MappedSoundboardIpc {
    pub fn open_or_create() -> Option<Self> {
        Self::open_or_create_at(SOUNDBOARD_IPC_PATH)
    }

    pub fn open_or_create_at(file_path: &str) -> Option<Self> {
        #[cfg(not(windows))]
        {
            let _ = file_path;
            None
        }

        #[cfg(windows)]
        {
            let mapped = win_map::open_hardened_view(file_path, SHARED_SOUNDBOARD_IPC_SIZE)?;
            let ptr = mapped.view_ptr as *mut SharedSoundboardIpc;
            let shm = unsafe { &*ptr };

            init_header_atomic(
                &shm.magic,
                &shm.version,
                SOUNDBOARD_IPC_MAGIC,
                SOUNDBOARD_IPC_VERSION,
                || {
                    shm.sample_rate.store(48_000, Ordering::Relaxed);
                    shm.active_flag.store(0, Ordering::Relaxed);
                    shm.write_pos.store(0, Ordering::Relaxed);
                    shm.read_pos.store(0, Ordering::Relaxed);
                    shm.clear_gen.store(0, Ordering::Relaxed);
                    shm.flush_pos.store(0, Ordering::Relaxed);
                    shm.apo_sb_ready.store(0, Ordering::Relaxed);
                    shm.apo_reader_rev.store(0, Ordering::Relaxed);
                },
            );

            let initial_clear_gen = shm.clear_gen.load(Ordering::Acquire);
            let initial_ready = shm.apo_sb_ready.load(Ordering::Acquire);

            Some(Self {
                file_handle: mapped.file_handle,
                mapping_handle: mapped.mapping_handle,
                ptr,
                producer_lock: Mutex::new(()),
                // Join live: whatever was written before this handle existed is old audio.
                reader: SoundboardReader {
                    cursor: shm.write_pos.load(Ordering::Acquire),
                    clear_gen: initial_clear_gen,
                    playing: false,
                    waited: 0,
                },
                ready_tracker: Mutex::new(ReadyTracker {
                    last_seen: initial_ready,
                    last_advance: None,
                }),
            })
        }
    }

    #[inline]
    fn inner(&self) -> &SharedSoundboardIpc {
        // Sound: `SharedSoundboardIpc` consists exclusively of `AtomicU32` / `AtomicU64` fields,
        // and `self.ptr` points to a 64 KB-aligned mapped view valid until `Drop`.
        unsafe { &*self.ptr }
    }

    /// Returns the declared soundboard sample rate (defaults to 48,000 Hz if invalid).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        let sr = self.inner().sample_rate.load(Ordering::Acquire);
        if (8_000..=192_000).contains(&sr) {
            sr
        } else {
            48_000
        }
    }

    /// Producer (`jimpee.exe`): appends mono 48 kHz samples for every listener.
    /// The caller paces itself, staying `SOUNDBOARD_LEAD_SAMPLES` ahead of real time.
    pub fn push_samples(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let _guard = self.producer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let shm = self.inner();
        let w = shm.write_pos.load(Ordering::Relaxed);
        for (i, &s) in samples.iter().enumerate() {
            let idx = (w.wrapping_add(i as u64) as usize) & SOUNDBOARD_RING_MASK;
            shm.samples[idx].store(sanitize_sample(s).to_bits(), Ordering::Relaxed);
        }
        shm.write_pos
            .store(w.wrapping_add(samples.len() as u64), Ordering::Release);
        shm.active_flag.store(1, Ordering::Release);
    }

    /// Producer (`jimpee.exe`): immediately requests flush/stop of buffered soundboard audio.
    /// Each listener skips to `flush_pos` on its next `pop_samples()`.
    pub fn clear(&self) {
        let _guard = self.producer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let shm = self.inner();
        let w = shm.write_pos.load(Ordering::Relaxed);
        shm.active_flag.store(0, Ordering::Release);
        shm.flush_pos.store(w, Ordering::Relaxed);
        shm.clear_gen.fetch_add(1, Ordering::Release);
    }

    /// Producer (`jimpee.exe`): returns true only when `jimpee_apo.dll` has actively advanced its
    /// soundboard heartbeat recently (immune to stale on-disk values after uninstall/reboot) and is
    /// recent enough to give every app the whole clip. Older DLLs must be updated.
    pub fn is_apo_soundboard_ready(&self) -> bool {
        let cur = self.inner().apo_sb_ready.load(Ordering::Acquire);
        let mut tracker = self.ready_tracker.lock().unwrap_or_else(|e| e.into_inner());
        if cur != tracker.last_seen {
            tracker.last_seen = cur;
            tracker.last_advance = Some(Instant::now());
        }
        let fresh = tracker
            .last_advance
            .is_some_and(|t| t.elapsed() < SOUNDBOARD_READY_FRESHNESS);
        fresh && self.inner().apo_reader_rev.load(Ordering::Acquire) >= SOUNDBOARD_READER_REV
    }

    /// Listener (`jimpee_apo.dll` inside `APOProcess`): advances the readiness heartbeat and copies
    /// the next samples of this handle's own position into `dst`, zero-filling the rest.
    /// Returns the number of samples copied (zero allocations, lock-free).
    #[inline]
    pub fn pop_samples(&mut self, dst: &mut [f32]) -> usize {
        // SAFETY: same as `inner()`, spelled out so that `self.reader` can be borrowed mutably.
        let shm = unsafe { &*self.ptr };
        let reader = &mut self.reader;
        shm.apo_reader_rev
            .store(SOUNDBOARD_READER_REV, Ordering::Relaxed);
        shm.apo_sb_ready.fetch_add(1, Ordering::Release);
        dst.fill(0.0);

        let clear_gen = shm.clear_gen.load(Ordering::Acquire);
        if clear_gen != reader.clear_gen {
            reader.clear_gen = clear_gen;
            let flush_pos = shm.flush_pos.load(Ordering::Acquire);
            // Skip forward only (mod 2^64).
            if flush_pos.wrapping_sub(reader.cursor) <= (1u64 << 62) {
                reader.jump_to(flush_pos);
            }
        }

        let w = shm.write_pos.load(Ordering::Acquire);
        let lag = w.wrapping_sub(reader.cursor);
        if lag > SOUNDBOARD_MAX_LAG_SAMPLES as u64 {
            // Paused stream or corrupted cursors: rejoin live.
            reader.jump_to(w);
            return 0;
        }
        let avail = lag as usize;
        if avail == 0 {
            reader.jump_to(w);
            return 0;
        }

        // Starting on the very first block would leave no margin, and the next late block would be
        // heard as a crackle. The wait is bounded so that clips shorter than the margin still play.
        if !reader.playing {
            if avail < SOUNDBOARD_START_SAMPLES && reader.waited < SOUNDBOARD_START_SAMPLES {
                reader.waited += dst.len();
                return 0;
            }
            reader.playing = true;
        }

        let n = dst.len().min(avail);
        for (i, slot) in dst[..n].iter_mut().enumerate() {
            let idx = (reader.cursor.wrapping_add(i as u64) as usize) & SOUNDBOARD_RING_MASK;
            *slot = sanitize_sample(f32::from_bits(shm.samples[idx].load(Ordering::Relaxed)));
        }
        reader.cursor = reader.cursor.wrapping_add(n as u64);
        if n < dst.len() {
            reader.jump_to(reader.cursor);
        }
        shm.read_pos.store(reader.cursor, Ordering::Release);
        n
    }
}

impl Drop for MappedSoundboardIpc {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            win_map::close_view(self.ptr.cast(), self.mapping_handle, self.file_handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;

    #[cfg(windows)]
    fn unique_tmp_path(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("jimpee_ipc_{tag}_{}_{n}.bin", std::process::id()))
    }

    #[test]
    fn shared_mic_and_soundboard_layouts_match_installer() {
        const {
            assert!(SHARED_IPC_SIZE <= 4096);
            assert!(SHARED_SOUNDBOARD_IPC_SIZE <= 65_600);
            assert!(std::mem::offset_of!(SharedMicIpc, magic) == 0);
            assert!(std::mem::offset_of!(SharedMicIpc, config_seq) == 8);
            assert!(std::mem::offset_of!(SharedMicIpc, apo_heartbeat) == 24);
            assert!(std::mem::offset_of!(SharedMicIpc, apo_sample_rate) == 32);
            assert!(std::mem::offset_of!(SharedMicIpc, apo_channels) == 36);
            assert!(std::mem::size_of::<MicDspWireConfig>() == CONFIG_WIRE_WORDS * 4);
        }
    }

    #[test]
    fn wire_config_sanitizes_nan_inf_and_extreme_values() {
        let mut cfg = MicDspConfig::default();
        cfg.ai_noise_cancel.strength = f32::NAN;
        cfg.noise_gate.threshold_db = f32::NEG_INFINITY;
        cfg.noise_gate.hold_ms = 1e30;
        cfg.compressor.makeup_gain_db = 1000.0;
        cfg.compressor.ratio = f32::INFINITY;
        cfg.eq.bands[0].freq_hz = f32::NAN;
        cfg.eq.bands[0].gain_db = 999.0;
        cfg.eq.bands[0].q = -5.0;

        let wire = MicDspWireConfig::from_config(&cfg);
        let out = MicDspWireConfig::from_words(&wire.to_words()).to_config();
        assert!(out.ai_noise_cancel.strength.is_finite());
        assert!((0.0..=1.0).contains(&out.ai_noise_cancel.strength));
        assert!(out.noise_gate.threshold_db.is_finite());
        assert!(out.noise_gate.hold_ms <= 2000.0);
        assert!(out.compressor.makeup_gain_db <= 24.0);
        assert!(out.compressor.ratio.is_finite() && out.compressor.ratio >= 1.0);
        assert!(out.eq.bands[0].freq_hz.is_finite());
        assert!(out.eq.bands[0].gain_db <= 24.0);
        assert!(out.eq.bands[0].q >= 0.1);
    }

    #[cfg(windows)]
    #[test]
    fn seqlock_config_and_telemetry_roundtrip_on_temp_file() {
        let tmp = unique_tmp_path("roundtrip");
        let tmp_str = tmp.to_string_lossy().to_string();

        let writer = MappedMicIpc::open_or_create_at(&tmp_str).expect("open writer map");
        let reader = MappedMicIpc::open_or_create_at(&tmp_str).expect("open reader map");

        let mut cfg = MicDspConfig::default();
        cfg.ai_noise_cancel.strength = 0.92;
        cfg.noise_gate.threshold_db = -38.5;
        cfg.eq.bands[3].gain_db = 4.5;
        cfg.compressor.enabled = true;
        cfg.compressor.makeup_gain_db = 6.0;
        writer.write_mic_config(&cfg, 0.75, true);

        let (vol, muted) = reader.read_gain_and_mute();
        assert!((vol - 0.75).abs() < 1e-5);
        assert!(muted);

        let mut seq = 0u32;
        let polled = reader
            .poll_mic_config(&mut seq)
            .expect("first poll should return Some");
        assert!((polled.ai_noise_cancel.strength - 0.92).abs() < 1e-5);
        assert!((polled.noise_gate.threshold_db - (-38.5)).abs() < 1e-5);
        assert!((polled.eq.bands[3].gain_db - 4.5).abs() < 1e-5);
        assert!(polled.compressor.enabled);
        assert!(
            reader.poll_mic_config(&mut seq).is_none(),
            "second poll without change must be None"
        );

        let wave = [0.25_f32; 32];
        let tel = MicTelemetry {
            peak: 0.42,
            rms: 0.18,
            vad_probability: 0.88,
            gate_open: true,
            effective_gate_threshold_db: -42.0,
            compressor_gr_db: -3.5,
        };
        reader.write_apo_telemetry(48_000, 2, tel, &wave);

        let live = writer.read_apo_telemetry();
        assert_eq!(live.heartbeat, 1);
        assert_eq!(live.sample_rate, 48_000);
        assert_eq!(live.channels, 2);
        assert!(live.telemetry.gate_open);
        assert!((live.telemetry.vad_probability - 0.88).abs() < 1e-5);
        assert_eq!(live.waveform.len(), 32);

        // NaN injection into shared memory gain must sanitize cleanly to finite default
        writer
            .inner()
            .mic_volume_bits
            .store(f32::NAN.to_bits(), Ordering::Release);
        let (safe_vol, _) = reader.read_gain_and_mute();
        assert!(safe_vol.is_finite() && (0.0..=1.0).contains(&safe_vol));

        drop(reader);
        drop(writer);
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn seqlock_multithreaded_stress_never_returns_torn_config() {
        let tmp = unique_tmp_path("seqlock_stress");
        let tmp_str = tmp.to_string_lossy().to_string();

        let ipc_w = Arc::new(MappedMicIpc::open_or_create_at(&tmp_str).expect("open writer"));
        let ipc_r = Arc::new(MappedMicIpc::open_or_create_at(&tmp_str).expect("open reader"));
        let stop = Arc::new(AtomicBool::new(false));

        let mut writers = Vec::new();
        for tid in 0..2u32 {
            let w = ipc_w.clone();
            writers.push(std::thread::spawn(move || {
                for iter in 0..2_000u32 {
                    let v = ((tid * 2_000 + iter) % 100) as f32 / 100.0;
                    let mut cfg = MicDspConfig::default();
                    cfg.ai_noise_cancel.strength = v;
                    cfg.sidetone_volume = v;
                    cfg.de_esser.amount = v;
                    w.write_mic_config(&cfg, v, iter.is_multiple_of(2));
                }
            }));
        }

        let r = ipc_r.clone();
        let stop_r = stop.clone();
        let reader = std::thread::spawn(move || {
            let mut last_seq = 0u32;
            let mut observed = 0usize;
            while !stop_r.load(Ordering::Acquire) {
                if let Some(cfg) = r.poll_mic_config(&mut last_seq) {
                    // All 3 mirrored fields must always match (no torn snapshot across words!)
                    assert!(
                        (cfg.ai_noise_cancel.strength - cfg.sidetone_volume).abs() < 1e-6,
                        "torn config detected: {} vs {}",
                        cfg.ai_noise_cancel.strength,
                        cfg.sidetone_volume
                    );
                    assert!(
                        (cfg.ai_noise_cancel.strength - cfg.de_esser.amount).abs() < 1e-6,
                        "torn config detected: {} vs {}",
                        cfg.ai_noise_cancel.strength,
                        cfg.de_esser.amount
                    );
                    observed += 1;
                }
            }
            observed
        });

        for h in writers {
            h.join().expect("writer thread");
        }
        stop.store(true, Ordering::Release);
        let observed = reader.join().expect("reader thread");
        assert!(observed > 0, "reader should observe at least one config");

        drop(ipc_r);
        drop(ipc_w);
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn soundboard_ring_buffer_streams_clears_and_preserves_new_clip_after_clear() {
        let tmp = unique_tmp_path("sb_basic");
        let tmp_str = tmp.to_string_lossy().to_string();

        let prod = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open producer");
        let mut cons = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open consumer");
        assert!(!prod.is_apo_soundboard_ready());

        let len = SOUNDBOARD_LEAD_SAMPLES;
        let input: Vec<f32> = (0..len).map(|i| i as f32 / len as f32 * 0.5).collect();
        prod.push_samples(&input);

        let mut out = vec![0.0_f32; 480];
        let popped = cons.pop_samples(&mut out);
        assert_eq!(popped, 480);
        assert!(prod.is_apo_soundboard_ready());
        for (a, b) in input.iter().zip(out.iter()) {
            assert!((a - b).abs() < 1e-6);
        }

        // Push then clear -> consumer should read 0
        prod.push_samples(&input);
        prod.clear();
        assert_eq!(cons.pop_samples(&mut out), 0);

        // Push old clip, clear, immediately push new clip before consumer pops -> consumer gets ONLY new clip!
        let old_clip = vec![0.25_f32; len];
        let new_clip = vec![0.75_f32; len];
        prod.push_samples(&old_clip);
        prod.clear();
        prod.push_samples(&new_clip);
        assert_eq!(cons.pop_samples(&mut out), 480);
        assert!(out.iter().all(|&s| (s - 0.75).abs() < 1e-6));

        // Re-opening persisted file with non-zero apo_sb_ready must NOT falsely report ready until APO advances it.
        drop(cons);
        drop(prod);
        let prod2 = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("reopen producer");
        assert!(!prod2.is_apo_soundboard_ready());
        drop(prod2);
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn soundboard_multithreaded_push_clear_pop_stress() {
        let tmp = unique_tmp_path("sb_stress");
        let tmp_str = tmp.to_string_lossy().to_string();

        let prod = Arc::new(MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open prod"));
        let mut cons = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open cons");
        let stop = Arc::new(AtomicBool::new(false));

        let p1 = prod.clone();
        let pusher = std::thread::spawn(move || {
            let buf = [0.4_f32; 480];
            for _ in 0..1_500 {
                p1.push_samples(&buf);
                std::thread::yield_now();
            }
        });

        let p2 = prod.clone();
        let stop_c = stop.clone();
        let clearer = std::thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                p2.clear();
                std::thread::yield_now();
            }
        });

        let stop_r = stop.clone();
        let consumer = std::thread::spawn(move || {
            let mut out = [0.0_f32; 480];
            let mut prev_read_pos = 0u64;
            let mut pops = 0usize;
            while !stop_r.load(Ordering::Acquire) {
                let n = cons.pop_samples(&mut out);
                let cur_r = cons.reader.cursor;
                // A listener must NEVER move backwards!
                assert!(
                    cur_r.wrapping_sub(prev_read_pos) <= (1u64 << 62),
                    "cursor went backwards: {prev_read_pos} -> {cur_r}"
                );
                prev_read_pos = cur_r;
                for &s in &out[..n] {
                    assert!(s.is_finite() && (-1.0..=1.0).contains(&s));
                }
                pops += 1;
            }
            pops
        });

        pusher.join().expect("pusher");
        stop.store(true, Ordering::Release);
        clearer.join().expect("clearer");
        let pops = consumer.join().expect("consumer");
        assert!(pops > 0);

        drop(prod);
        let _ = std::fs::remove_file(&tmp);
    }

    /// Two listeners (Discord and JIMPEE's own meter, say) polling at their own pace.
    #[cfg(windows)]
    #[test]
    fn soundboard_listeners_do_not_steal_samples_from_each_other() {
        let tmp = unique_tmp_path("sb_fanout");
        let tmp_str = tmp.to_string_lossy().to_string();
        let open = || MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open map");
        let (prod, mut a, mut b) = (open(), open(), open());

        let clip: Vec<f32> = (0..SOUNDBOARD_LEAD_SAMPLES)
            .map(|i| i as f32 / SOUNDBOARD_LEAD_SAMPLES as f32)
            .collect();
        prod.push_samples(&clip);

        let mut heard_a = vec![0.0_f32; SOUNDBOARD_LEAD_SAMPLES];
        for chunk in heard_a.chunks_mut(480) {
            assert_eq!(a.pop_samples(chunk), 480);
        }
        let mut heard_b = vec![0.0_f32; SOUNDBOARD_LEAD_SAMPLES];
        for chunk in heard_b.chunks_mut(160) {
            assert_eq!(b.pop_samples(chunk), 160);
        }
        assert_eq!(heard_a, clip);
        assert_eq!(heard_b, clip);

        drop((prod, a, b));
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn soundboard_listener_buffers_before_playing_but_still_plays_short_clips() {
        let tmp = unique_tmp_path("sb_start");
        let tmp_str = tmp.to_string_lossy().to_string();
        let open = || MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open map");
        let (prod, mut cons) = (open(), open());
        let mut out = [0.0_f32; 480];

        // One 10 ms block is not enough margin to start on...
        prod.push_samples(&[0.5; 480]);
        for _ in 0..SOUNDBOARD_START_SAMPLES / 480 {
            assert_eq!(cons.pop_samples(&mut out), 0);
            assert!(out.iter().all(|&s| s == 0.0));
        }
        // ...but when nothing follows, it is the whole clip and must be heard.
        assert_eq!(cons.pop_samples(&mut out), 480);
        assert!(out.iter().all(|&s| s == 0.5));
        assert_eq!(cons.pop_samples(&mut out), 0);

        // The next clip starts at once when the producer gives its usual lead.
        prod.push_samples(&[0.25; SOUNDBOARD_LEAD_SAMPLES]);
        assert_eq!(cons.pop_samples(&mut out), 480);
        assert!(out.iter().all(|&s| s == 0.25));

        drop((prod, cons));
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn soundboard_listener_joins_live_and_drops_audio_missed_while_paused() {
        let tmp = unique_tmp_path("sb_live");
        let tmp_str = tmp.to_string_lossy().to_string();
        let open = || MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open map");
        let prod = open();
        let mut out = [0.0_f32; 480];

        // Audio written before the app opened the mic is never replayed.
        prod.push_samples(&[0.5; SOUNDBOARD_LEAD_SAMPLES]);
        let mut cons = open();
        assert_eq!(cons.pop_samples(&mut out), 0);

        // Neither is what went by while its stream was paused.
        for _ in 0..40 {
            prod.push_samples(&[0.5; 480]);
        }
        assert_eq!(cons.pop_samples(&mut out), 0);
        prod.push_samples(&[0.25; SOUNDBOARD_LEAD_SAMPLES]);
        assert_eq!(cons.pop_samples(&mut out), 480);
        assert!(out.iter().all(|&s| s == 0.25));

        drop((prod, cons));
        let _ = std::fs::remove_file(&tmp);
    }

    /// `jimpee_apo.dll` 0.2.3 and older beats too, but shares one position between all apps.
    #[cfg(windows)]
    #[test]
    fn soundboard_is_not_ready_with_an_outdated_dll() {
        let tmp = unique_tmp_path("sb_rev");
        let tmp_str = tmp.to_string_lossy().to_string();
        let open = || MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open map");
        let (prod, mut cons) = (open(), open());

        prod.inner().apo_sb_ready.fetch_add(1, Ordering::Release);
        assert!(!prod.is_apo_soundboard_ready());
        cons.pop_samples(&mut [0.0; 480]);
        assert!(prod.is_apo_soundboard_ready());

        drop((prod, cons));
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_open_or_create_initializes_once_without_clobbering() {
        let tmp = unique_tmp_path("init_race");
        let tmp_str = tmp.to_string_lossy().to_string();

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let p = tmp_str.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let ipc = MappedMicIpc::open_or_create_at(&p).expect("open concurrent");
                let (vol, muted) = ipc.read_gain_and_mute();
                assert!((vol - 1.0).abs() < 1e-5, "unexpected initial vol {vol}");
                assert!(!muted);
                ipc
            }));
        }
        let maps: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(maps[0].inner().magic.load(Ordering::Acquire), IPC_MAGIC);
        assert_eq!(maps[0].inner().version.load(Ordering::Acquire), IPC_VERSION);
        drop(maps);
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn hardened_mapping_blocks_unlink_while_mapped() {
        let tmp = unique_tmp_path("no_share_delete");
        let tmp_str = tmp.to_string_lossy().to_string();

        let ipc = MappedMicIpc::open_or_create_at(&tmp_str).expect("open ipc");
        // Without FILE_SHARE_DELETE, deleting the backing file while mapped must fail,
        // preventing split-brain mapping & symlink swaps.
        assert!(
            std::fs::remove_file(&tmp).is_err(),
            "deleting mapped IPC file must be blocked while open"
        );
        drop(ipc);
        std::fs::remove_file(&tmp).expect("remove after drop should succeed");
    }
}
