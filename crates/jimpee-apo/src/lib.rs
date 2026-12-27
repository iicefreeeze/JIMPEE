//! JIMPEE Native Windows 11 Microphone Audio Processing Object (`jimpee_apo.dll`).
//!
//! Full COM-aggregatable System Effects APO (sAPO) running directly inside Windows' `audiodg.exe`
//! with ZERO virtual audio cables. Supports 32-bit IEEE Float, 32-bit/24-in-32 PCM (Focusrite),
//! 24-bit packed PCM, and 16-bit PCM, with proper `S_FALSE` format negotiation, strict-provenance
//! COM pointer math, allocation-free `APOProcess`, and hardened format/frame bounds checking.

#![cfg(windows)]

use audio_dsp::{MicDspChain, MicDspConfig, MicTelemetry, DEFAULT_SAMPLE_RATE, RNNOISE_FRAME_SIZE};
use audio_ipc::{MappedMicIpc, MappedSoundboardIpc, SOUNDBOARD_RING_CAP};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::mem::offset_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::core::{implement, Error, IUnknown, IUnknown_Vtbl, Interface, Result, GUID, HRESULT};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER,
    HANDLE, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Apo::{
    IAudioMediaType, IAudioProcessingObject, IAudioProcessingObjectConfiguration,
    IAudioProcessingObjectConfiguration_Vtbl, IAudioProcessingObjectRT,
    IAudioProcessingObjectRT_Vtbl, IAudioProcessingObject_Vtbl, IAudioSystemEffects,
    IAudioSystemEffects2, IAudioSystemEffects2_Vtbl, IAudioSystemEffects_Vtbl,
    APOERR_ALREADY_UNLOCKED, APOERR_APO_LOCKED, APOERR_FORMAT_NOT_SUPPORTED,
    APOERR_INVALID_CONNECTION_FORMAT, APOERR_INVALID_OUTPUT_MAXFRAMECOUNT,
    APOERR_NUM_CONNECTIONS_INVALID, APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, APO_FLAG,
    APO_FLAG_BITSPERSAMPLE_MUST_MATCH, APO_FLAG_FRAMESPERSECOND_MUST_MATCH, APO_FLAG_INPLACE,
    APO_FLAG_SAMPLESPERFRAME_MUST_MATCH, APO_REG_PROPERTIES, BUFFER_SILENT, BUFFER_VALID,
    UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::System::Com::{CoTaskMemAlloc, IClassFactory, IClassFactory_Impl};

/// Unique COM CLSID for JIMPEE Mic AI DSP APO: `{7E3A8B14-5C2D-4F9A-9E11-4A8F2D6B3C01}`
pub const CLSID_JIMPEE_MIC_APO: GUID = GUID::from_u128(0x7E3A_8B14_5C2D_4F9A_9E11_4A8F_2D6B_3C01);

const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00AA_0038_9B71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x0000_0003_0000_0010_8000_00AA_0038_9B71);

/// Standard `AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION` (`{6f64adbf-8211-11e2-8c70-2c27d7f001fa}`)
const AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION: GUID =
    GUID::from_u128(0x6F64_ADBF_8211_11E2_8C70_2C27_D7F0_01FA);

/// Upper safety bound on `u32MaxFrameCount` (1 full second @ 192 kHz).
const MAX_ALLOWED_FRAME_COUNT: u32 = 192_000;
/// Number of silent frames fed through `MicDspChain` on active->silent transition to drain RNNoise/IIR history.
const SILENCE_DRAIN_FRAMES: usize = RNNOISE_FRAME_SIZE * 4;

/// Active COM objects (both `AggregatableJimpeeApo` and `JimpeeApoFactory`).
static DLL_OBJECT_COUNT: AtomicU32 = AtomicU32::new(0);
/// Active `IClassFactory::LockServer(TRUE)` locks.
static DLL_LOCK_COUNT: AtomicU32 = AtomicU32::new(0);

#[inline]
fn atomic_dec_saturating(counter: &AtomicU32) {
    let mut cur = counter.load(Ordering::Relaxed);
    while cur > 0 {
        match counter.compare_exchange_weak(cur, cur - 1, Ordering::Release, Ordering::Relaxed) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
}

#[inline]
fn dll_object_inc() {
    DLL_OBJECT_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn dll_object_dec() {
    atomic_dec_saturating(&DLL_OBJECT_COUNT);
}

#[inline]
fn dll_lock_inc() {
    DLL_LOCK_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn dll_lock_dec() {
    atomic_dec_saturating(&DLL_LOCK_COUNT);
}

#[inline]
fn ffi_hresult<F: FnOnce() -> HRESULT>(f: F) -> HRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(E_FAIL)
}

#[inline]
fn ffi_u32<F: FnOnce() -> u32>(fallback: u32, f: F) -> u32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

#[inline]
fn ffi_void<F: FnOnce()>(f: F) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

#[inline]
fn sanitize_f32(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[cfg(debug_assertions)]
fn trace_apo(msg: &str) {
    use std::io::Write;
    let pid = std::process::id();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(r"C:\ProgramData\JIMPEE\apo_trace.log")
    {
        let _ = writeln!(f, "[pid={pid}] {msg}");
    }
}

#[cfg(not(debug_assertions))]
#[inline]
fn trace_apo(_msg: &str) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFormat {
    Float32,
    Pcm32,       // Covers 32-bit int and 24-bit padded in 32-bit container (Focusrite)
    Pcm24Packed, // 3-byte signed little-endian
    Pcm16,       // 2-byte signed little-endian
}

impl SampleFormat {
    #[inline]
    const fn bytes_per_sample(self) -> usize {
        match self {
            SampleFormat::Float32 | SampleFormat::Pcm32 => 4,
            SampleFormat::Pcm24Packed => 3,
            SampleFormat::Pcm16 => 2,
        }
    }
}

fn detect_sample_format(uncomp: &UNCOMPRESSEDAUDIOFORMAT) -> Option<SampleFormat> {
    if !(1..=8).contains(&uncomp.dwSamplesPerFrame) {
        return None;
    }
    if !uncomp.fFramesPerSecond.is_finite()
        || uncomp.fFramesPerSecond < 8_000.0
        || uncomp.fFramesPerSecond > 192_000.0
    {
        return None;
    }
    if uncomp.guidFormatType == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        && uncomp.dwBytesPerSampleContainer == 4
    {
        return Some(SampleFormat::Float32);
    }
    if uncomp.guidFormatType == KSDATAFORMAT_SUBTYPE_PCM {
        return match uncomp.dwBytesPerSampleContainer {
            4 => Some(SampleFormat::Pcm32),
            3 => Some(SampleFormat::Pcm24Packed),
            2 => Some(SampleFormat::Pcm16),
            _ => None,
        };
    }
    None
}

fn formats_match(a: &UNCOMPRESSEDAUDIOFORMAT, b: &UNCOMPRESSEDAUDIOFORMAT) -> bool {
    a.guidFormatType == b.guidFormatType
        && a.dwSamplesPerFrame == b.dwSamplesPerFrame
        && a.dwBytesPerSampleContainer == b.dwBytesPerSampleContainer
        && a.dwValidBitsPerSample == b.dwValidBitsPerSample
        && a.fFramesPerSecond.is_finite()
        && b.fFramesPerSecond.is_finite()
        && (a.fFramesPerSecond - b.fFramesPerSecond).abs() < 1.0
}

unsafe fn raw_add_ref(ptr: *mut c_void) -> u32 {
    if ptr.is_null() {
        return 0;
    }
    let vtbl = *(ptr as *const *const IUnknown_Vtbl);
    ((*vtbl).AddRef)(ptr)
}

unsafe fn raw_release(ptr: *mut c_void) -> u32 {
    if ptr.is_null() {
        return 0;
    }
    let vtbl = *(ptr as *const *const IUnknown_Vtbl);
    ((*vtbl).Release)(ptr)
}

unsafe fn raw_query_interface(
    ptr: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ptr.is_null() {
        return E_POINTER;
    }
    let vtbl = *(ptr as *const *const IUnknown_Vtbl);
    ((*vtbl).QueryInterface)(ptr, riid, ppv)
}

unsafe fn read_uncompressed_format(raw_fmt: *mut c_void) -> Option<UNCOMPRESSEDAUDIOFORMAT> {
    if raw_fmt.is_null() {
        return None;
    }
    // Borrow raw IAudioMediaType without taking ownership
    let borrowed: &IAudioMediaType = &*(&raw_fmt as *const *mut c_void as *const IAudioMediaType);
    let mut uncomp = UNCOMPRESSEDAUDIOFORMAT::default();
    if borrowed.GetUncompressedAudioFormat(&mut uncomp).is_ok() {
        Some(uncomp)
    } else {
        None
    }
}

/// Computes pre-allocated capacity for raw 48 kHz soundboard reads when resampling to `dst_sr`.
fn calc_sb_raw_capacity(max_frames: usize, dst_sr: u32) -> usize {
    let sr = dst_sr.max(8_000) as u64;
    // Worst-case source rate is 192 kHz, typical is 48 kHz; cover up to 48 kHz -> 8 kHz (6x) cleanly.
    let needed = ((max_frames as u64).saturating_mul(48_000) / sr).saturating_add(8) as usize;
    needed.max(max_frames).min(SOUNDBOARD_RING_CAP)
}

/// Zero-allocation linear resampler for Soundboard PCM (typically 48 kHz) -> mic `sample_rate`.
#[derive(Debug, Default)]
struct SoundboardResampler {
    phase: f64,
    prev: f32,
    cur: f32,
    has_state: bool,
}

impl SoundboardResampler {
    fn reset(&mut self) {
        self.phase = 0.0;
        self.prev = 0.0;
        self.cur = 0.0;
        self.has_state = false;
    }

    /// Pops samples from `sb` and resamples them into `dst` (zero allocations).
    /// Returns the number of output samples written into `dst`.
    fn pop_resampled(
        &mut self,
        sb: &mut MappedSoundboardIpc,
        dst_sr: u32,
        raw_scratch: &mut [f32],
        dst: &mut [f32],
    ) -> usize {
        let frames = dst.len();
        if frames == 0 {
            return 0;
        }
        let src_sr = sb.sample_rate();
        if src_sr == dst_sr {
            self.reset();
            return sb.pop_samples(dst);
        }

        let ratio = (src_sr as f64) / (dst_sr.max(8_000) as f64);
        let init_extra = if self.has_state { 0usize } else { 2usize };
        let needed = ((self.phase + (frames as f64) * ratio).floor() as usize)
            .saturating_add(init_extra)
            .min(raw_scratch.len());

        let avail = if needed > 0 {
            sb.pop_samples(&mut raw_scratch[..needed])
        } else {
            0
        };

        if avail == 0 && !self.has_state {
            return 0;
        }

        let mut idx = 0usize;
        if !self.has_state {
            if avail == 0 {
                return 0;
            }
            self.prev = raw_scratch[0];
            idx = 1;
            self.cur = if avail > 1 {
                idx = 2;
                raw_scratch[1]
            } else {
                0.0
            };
            self.phase = 0.0;
            self.has_state = true;
        }

        let mut written = 0usize;
        for out in dst.iter_mut() {
            let frac = self.phase as f32;
            let sample = sanitize_f32(self.prev + (self.cur - self.prev) * frac).clamp(-1.0, 1.0);
            *out = sample;
            written += 1;

            self.phase += ratio;
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.prev = self.cur;
                if idx < avail {
                    self.cur = raw_scratch[idx];
                    idx += 1;
                } else {
                    self.cur = 0.0;
                    if self.prev.abs() < 1e-6 {
                        self.reset();
                        dst[written..].fill(0.0);
                        return written;
                    }
                }
            }
        }

        written
    }
}

struct RtState {
    sample_rate: u32,
    channels: u32,
    sample_fmt: SampleFormat,
    max_frames: usize,
    chain: Option<MicDspChain>,
    active_cfg: MicDspConfig,
    ipc: Option<MappedMicIpc>,
    sb_ipc: Option<MappedSoundboardIpc>,
    last_config_seq: u32,
    last_host_hb: u64,
    host_stale_frames: u64,
    silence_drain_remaining: usize,
    mono_scratch: Vec<f32>,
    sb_scratch: Vec<f32>,
    sb_raw_scratch: Vec<f32>,
    sb_resampler: SoundboardResampler,
    waveform: [f32; 32],
}

impl RtState {
    /// Lightweight uninitialized state so discovery-only COM instantiations allocate no RNNoise
    /// engines and open no IPC files until `LockForProcess`.
    fn new_uninitialized() -> Self {
        Self {
            sample_rate: DEFAULT_SAMPLE_RATE as u32,
            channels: 2,
            sample_fmt: SampleFormat::Float32,
            max_frames: 0,
            chain: None,
            active_cfg: MicDspConfig::default(),
            ipc: None,
            sb_ipc: None,
            last_config_seq: 0,
            last_host_hb: 0,
            host_stale_frames: 0,
            silence_drain_remaining: 0,
            mono_scratch: Vec::new(),
            sb_scratch: Vec::new(),
            sb_raw_scratch: Vec::new(),
            sb_resampler: SoundboardResampler::default(),
            waveform: [0.0; 32],
        }
    }
}

/// COM-aggregatable JIMPEE Mic AI DSP APO object.
///
/// Windows' `audiodg.exe` ALWAYS instantiates APOs via COM aggregation (`pUnkOuter != NULL`).
/// Offset 0 is the non-delegating `IUnknown`; offsets 1..4 are delegating COM interfaces whose
/// `QueryInterface`/`AddRef`/`Release` forward to `outer_unknown` when aggregated.
#[repr(C)]
struct AggregatableJimpeeApo {
    vtbl_non_delegating: *const IUnknown_Vtbl,
    vtbl_apo: *const IAudioProcessingObject_Vtbl,
    vtbl_rt: *const IAudioProcessingObjectRT_Vtbl,
    vtbl_cfg: *const IAudioProcessingObjectConfiguration_Vtbl,
    vtbl_sysfx2: *const IAudioSystemEffects2_Vtbl,

    ref_count: AtomicU32,
    /// Non-owning outer controlling IUnknown (null when non-aggregated).
    outer_unknown: *mut c_void,

    rt: Mutex<RtState>,
    input_channels: AtomicU32,
    locked_sample_rate: AtomicU32,
    locked_max_frames: AtomicU32,
    locked_bytes_per_sample: AtomicU32,
    is_locked: AtomicBool,
}

impl AggregatableJimpeeApo {
    fn new(outer_unknown: *mut c_void) -> Box<Self> {
        dll_object_inc();
        trace_apo(&format!(
            "AggregatableJimpeeApo::new(aggregated={})",
            !outer_unknown.is_null()
        ));
        Box::new(Self {
            vtbl_non_delegating: &VTBL_NON_DELEGATING,
            vtbl_apo: &VTBL_APO,
            vtbl_rt: &VTBL_RT,
            vtbl_cfg: &VTBL_CFG,
            vtbl_sysfx2: &VTBL_SYSFX2,
            ref_count: AtomicU32::new(1),
            outer_unknown,
            rt: Mutex::new(RtState::new_uninitialized()),
            input_channels: AtomicU32::new(2),
            locked_sample_rate: AtomicU32::new(DEFAULT_SAMPLE_RATE as u32),
            locked_max_frames: AtomicU32::new(0),
            locked_bytes_per_sample: AtomicU32::new(4),
            is_locked: AtomicBool::new(false),
        })
    }

    #[inline]
    unsafe fn iface_ptr(obj: *mut Self, offset: usize) -> *mut c_void {
        // Strict-provenance raw byte offset directly from `obj`, never creating `&mut` to fields.
        (obj as *mut u8).add(offset) as *mut c_void
    }

    #[inline]
    unsafe fn non_delegating_add_ref(obj: *mut Self) -> u32 {
        if obj.is_null() {
            return 0;
        }
        (*obj)
            .ref_count
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
    }

    #[inline]
    unsafe fn non_delegating_release(obj: *mut Self) -> u32 {
        if obj.is_null() {
            return 0;
        }
        let mut cur = (*obj).ref_count.load(Ordering::Relaxed);
        loop {
            if cur == 0 {
                return 0;
            }
            match (*obj).ref_count.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    if cur == 1 {
                        std::sync::atomic::fence(Ordering::Acquire);
                        drop(Box::from_raw(obj));
                        return 0;
                    }
                    return cur - 1;
                }
                Err(next) => cur = next,
            }
        }
    }

    #[inline]
    unsafe fn delegating_add_ref(obj: *mut Self) -> u32 {
        if obj.is_null() {
            return 0;
        }
        let outer = (*obj).outer_unknown;
        if !outer.is_null() {
            raw_add_ref(outer)
        } else {
            Self::non_delegating_add_ref(obj)
        }
    }

    #[inline]
    unsafe fn delegating_release(obj: *mut Self) -> u32 {
        if obj.is_null() {
            return 0;
        }
        let outer = (*obj).outer_unknown;
        if !outer.is_null() {
            raw_release(outer)
        } else {
            Self::non_delegating_release(obj)
        }
    }

    #[inline]
    unsafe fn delegating_qi(obj: *mut Self, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
        if obj.is_null() || riid.is_null() || ppv.is_null() {
            return E_POINTER;
        }
        let outer = (*obj).outer_unknown;
        if !outer.is_null() {
            raw_query_interface(outer, riid, ppv)
        } else {
            Self::non_delegating_qi(obj, riid, ppv)
        }
    }

    unsafe fn non_delegating_qi(
        obj: *mut Self,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if obj.is_null() || riid.is_null() || ppv.is_null() {
            return E_POINTER;
        }
        *ppv = std::ptr::null_mut();
        let iid = *riid;

        if iid == IUnknown::IID {
            *ppv = Self::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_non_delegating));
            Self::non_delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioProcessingObject::IID {
            *ppv = Self::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_apo));
            Self::delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioProcessingObjectRT::IID {
            *ppv = Self::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_rt));
            Self::delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioProcessingObjectConfiguration::IID {
            *ppv = Self::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_cfg));
            Self::delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioSystemEffects::IID || iid == IAudioSystemEffects2::IID {
            *ppv = Self::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_sysfx2));
            Self::delegating_add_ref(obj);
            return S_OK;
        }

        E_NOINTERFACE
    }
}

impl Drop for AggregatableJimpeeApo {
    fn drop(&mut self) {
        dll_object_dec();
    }
}

// ============================================================================
// Pointer recovery helpers from interface slot pointer -> *mut AggregatableJimpeeApo
// ============================================================================

#[inline]
unsafe fn from_apo(this: *mut c_void) -> *mut AggregatableJimpeeApo {
    if this.is_null() {
        return std::ptr::null_mut();
    }
    (this as *mut u8).sub(offset_of!(AggregatableJimpeeApo, vtbl_apo)) as *mut AggregatableJimpeeApo
}

#[inline]
unsafe fn from_rt(this: *mut c_void) -> *mut AggregatableJimpeeApo {
    if this.is_null() {
        return std::ptr::null_mut();
    }
    (this as *mut u8).sub(offset_of!(AggregatableJimpeeApo, vtbl_rt)) as *mut AggregatableJimpeeApo
}

#[inline]
unsafe fn from_cfg(this: *mut c_void) -> *mut AggregatableJimpeeApo {
    if this.is_null() {
        return std::ptr::null_mut();
    }
    (this as *mut u8).sub(offset_of!(AggregatableJimpeeApo, vtbl_cfg)) as *mut AggregatableJimpeeApo
}

#[inline]
unsafe fn from_sysfx2(this: *mut c_void) -> *mut AggregatableJimpeeApo {
    if this.is_null() {
        return std::ptr::null_mut();
    }
    (this as *mut u8).sub(offset_of!(AggregatableJimpeeApo, vtbl_sysfx2))
        as *mut AggregatableJimpeeApo
}

// ============================================================================
// Non-delegating IUnknown vtable (offset 0)
// ============================================================================

unsafe extern "system" fn nd_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| {
        AggregatableJimpeeApo::non_delegating_qi(this as *mut AggregatableJimpeeApo, riid, ppv)
    })
}

unsafe extern "system" fn nd_add_ref(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::non_delegating_add_ref(this as *mut AggregatableJimpeeApo)
    })
}

unsafe extern "system" fn nd_release(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::non_delegating_release(this as *mut AggregatableJimpeeApo)
    })
}

static VTBL_NON_DELEGATING: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: nd_qi,
    AddRef: nd_add_ref,
    Release: nd_release,
};

// ============================================================================
// IAudioProcessingObject vtable
// ============================================================================

unsafe extern "system" fn apo_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| AggregatableJimpeeApo::delegating_qi(from_apo(this), riid, ppv))
}

unsafe extern "system" fn apo_add_ref(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_add_ref(from_apo(this))
    })
}

unsafe extern "system" fn apo_release(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_release(from_apo(this))
    })
}

unsafe extern "system" fn apo_reset(this: *mut c_void) -> HRESULT {
    ffi_hresult(|| {
        let obj_ptr = from_apo(this);
        if obj_ptr.is_null() {
            return E_POINTER;
        }
        let obj = &*obj_ptr;

        // Build replacement chain OUTSIDE the RT mutex so APOProcess is never stalled on alloc.
        let sr = obj
            .locked_sample_rate
            .load(Ordering::Acquire)
            .clamp(8_000, 192_000);
        let mut fresh_chain = MicDspChain::new(sr as f32);

        let mut rt = obj.rt.lock();
        if rt.chain.is_some() {
            fresh_chain.update_config(&rt.active_cfg);
            rt.chain = Some(fresh_chain);
        }
        rt.sb_resampler.reset();
        rt.silence_drain_remaining = 0;
        rt.waveform = [0.0; 32];
        S_OK
    })
}

unsafe extern "system" fn apo_get_latency(this: *mut c_void, ptime: *mut i64) -> HRESULT {
    ffi_hresult(|| {
        if ptime.is_null() {
            return E_POINTER;
        }
        let obj_ptr = from_apo(this);
        if obj_ptr.is_null() {
            return E_POINTER;
        }
        let obj = &*obj_ptr;
        if !obj.is_locked.load(Ordering::Acquire) {
            return APOERR_ALREADY_UNLOCKED;
        }
        let sr = obj
            .locked_sample_rate
            .load(Ordering::Acquire)
            .clamp(8_000, 192_000) as i64;
        // 1 RNNoise processing frame (480 samples) expressed in 100-ns HNSTIME units (100,000 = 10 ms @ 48 kHz).
        *ptime = (RNNOISE_FRAME_SIZE as i64 * 10_000_000) / sr;
        S_OK
    })
}

unsafe extern "system" fn apo_get_reg_props(
    _this: *mut c_void,
    ppregprops: *mut *mut APO_REG_PROPERTIES,
) -> HRESULT {
    ffi_hresult(|| {
        if ppregprops.is_null() {
            return E_POINTER;
        }
        *ppregprops = std::ptr::null_mut();

        let total_bytes = std::mem::size_of::<APO_REG_PROPERTIES>();
        let raw = CoTaskMemAlloc(total_bytes) as *mut APO_REG_PROPERTIES;
        if raw.is_null() {
            return E_OUTOFMEMORY;
        }
        std::ptr::write_bytes(raw as *mut u8, 0, total_bytes);

        let props = &mut *raw;
        props.clsid = CLSID_JIMPEE_MIC_APO;
        props.Flags = APO_FLAG(
            APO_FLAG_INPLACE.0
                | APO_FLAG_SAMPLESPERFRAME_MUST_MATCH.0
                | APO_FLAG_FRAMESPERSECOND_MUST_MATCH.0
                | APO_FLAG_BITSPERSAMPLE_MUST_MATCH.0,
        );
        write_utf16_fixed(&mut props.szFriendlyName, "JIMPEE Mic AI DSP APO");
        write_utf16_fixed(&mut props.szCopyrightInfo, "JIMPEE Open-Source Audio");
        props.u32MajorVersion = 1;
        props.u32MinorVersion = 0;
        props.u32MinInputConnections = 1;
        props.u32MaxInputConnections = 1;
        props.u32MinOutputConnections = 1;
        props.u32MaxOutputConnections = 1;
        props.u32MaxInstances = u32::MAX;
        props.u32NumAPOInterfaces = 1;
        props.iidAPOInterfaceList[0] = IAudioProcessingObject::IID;

        *ppregprops = raw;
        S_OK
    })
}

unsafe extern "system" fn apo_initialize(
    _this: *mut c_void,
    cbdatasize: u32,
    pbydata: *const u8,
) -> HRESULT {
    ffi_hresult(|| {
        if pbydata.is_null() && cbdatasize != 0 {
            return E_POINTER;
        }
        if !pbydata.is_null() && cbdatasize == 0 {
            return E_INVALIDARG;
        }
        trace_apo(&format!("Initialize(cbdatasize={cbdatasize})"));
        S_OK
    })
}

unsafe fn negotiate_format(
    tag: &str,
    p_opposite: *mut c_void,
    p_requested: *mut c_void,
    pp_supported: *mut *mut c_void,
) -> HRESULT {
    if pp_supported.is_null() || p_requested.is_null() {
        return E_POINTER;
    }
    *pp_supported = std::ptr::null_mut();

    let req_uncomp = read_uncompressed_format(p_requested);
    let opp_uncomp = read_uncompressed_format(p_opposite);

    let req_sf = req_uncomp.as_ref().and_then(detect_sample_format);
    let opp_sf = opp_uncomp.as_ref().and_then(detect_sample_format);

    // If caller supplied a non-null opposite format that is compressed or unsupported,
    // we cannot satisfy SAMPLESPERFRAME/FRAMESPERSECOND/BITSPERSAMPLE_MUST_MATCH.
    if !p_opposite.is_null() && opp_sf.is_none() {
        trace_apo(&format!(
            "{tag}: opposite format unsupported/compressed -> APOERR_FORMAT_NOT_SUPPORTED"
        ));
        return APOERR_FORMAT_NOT_SUPPORTED;
    }

    if let Some(req) = req_uncomp {
        trace_apo(&format!(
            "{tag}: req=({req_sf:?}, ch={}, sr={}, bytes={}, bits={}) opp={:?}",
            req.dwSamplesPerFrame,
            req.fFramesPerSecond,
            req.dwBytesPerSampleContainer,
            req.dwValidBitsPerSample,
            opp_uncomp.as_ref().map(|o| (
                opp_sf,
                o.dwSamplesPerFrame,
                o.fFramesPerSecond as u32,
                o.dwBytesPerSampleContainer
            ))
        ));

        if req_sf.is_some() {
            if p_opposite.is_null() {
                raw_add_ref(p_requested);
                *pp_supported = p_requested;
                return S_OK;
            }
            if let Some(opp) = opp_uncomp {
                if formats_match(&req, &opp) {
                    raw_add_ref(p_requested);
                    *pp_supported = p_requested;
                    return S_OK;
                }
                // Input & output differ (e.g. Focusrite 24-bit PCM vs Windows Float32 mix):
                // ask audiodg.exe to insert its built-in lossless converter via S_FALSE!
                raw_add_ref(p_opposite);
                *pp_supported = p_opposite;
                trace_apo(&format!(
                    "{tag}: returning S_FALSE -> prefer opposite format"
                ));
                return S_FALSE;
            }
        }
    }

    if opp_sf.is_some() && !p_opposite.is_null() {
        raw_add_ref(p_opposite);
        *pp_supported = p_opposite;
        trace_apo(&format!(
            "{tag}: unsupported requested, returning S_FALSE -> prefer opposite"
        ));
        return S_FALSE;
    }

    trace_apo(&format!("{tag}: APOERR_FORMAT_NOT_SUPPORTED"));
    APOERR_FORMAT_NOT_SUPPORTED
}

unsafe extern "system" fn apo_is_input_format_supported(
    _this: *mut c_void,
    p_opposite: *mut c_void,
    p_requested: *mut c_void,
    pp_supported: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| {
        negotiate_format(
            "IsInputFormatSupported",
            p_opposite,
            p_requested,
            pp_supported,
        )
    })
}

unsafe extern "system" fn apo_is_output_format_supported(
    _this: *mut c_void,
    p_opposite: *mut c_void,
    p_requested: *mut c_void,
    pp_supported: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| {
        negotiate_format(
            "IsOutputFormatSupported",
            p_opposite,
            p_requested,
            pp_supported,
        )
    })
}

unsafe extern "system" fn apo_get_input_channel_count(
    this: *mut c_void,
    pu32_channel_count: *mut u32,
) -> HRESULT {
    ffi_hresult(|| {
        if pu32_channel_count.is_null() {
            return E_POINTER;
        }
        let obj_ptr = from_apo(this);
        if obj_ptr.is_null() {
            return E_POINTER;
        }
        let obj = &*obj_ptr;
        if !obj.is_locked.load(Ordering::Acquire) {
            return APOERR_ALREADY_UNLOCKED;
        }
        *pu32_channel_count = obj.input_channels.load(Ordering::Acquire);
        S_OK
    })
}

static VTBL_APO: IAudioProcessingObject_Vtbl = IAudioProcessingObject_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: apo_qi,
        AddRef: apo_add_ref,
        Release: apo_release,
    },
    Reset: apo_reset,
    GetLatency: apo_get_latency,
    GetRegistrationProperties: apo_get_reg_props,
    Initialize: apo_initialize,
    IsInputFormatSupported: apo_is_input_format_supported,
    IsOutputFormatSupported: apo_is_output_format_supported,
    GetInputChannelCount: apo_get_input_channel_count,
};

// ============================================================================
// IAudioProcessingObjectConfiguration vtable
// ============================================================================

unsafe extern "system" fn cfg_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| AggregatableJimpeeApo::delegating_qi(from_cfg(this), riid, ppv))
}

unsafe extern "system" fn cfg_add_ref(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_add_ref(from_cfg(this))
    })
}

unsafe extern "system" fn cfg_release(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_release(from_cfg(this))
    })
}

unsafe extern "system" fn cfg_lock_for_process(
    this: *mut c_void,
    u32_num_input_connections: u32,
    pp_input_connections: *const *const APO_CONNECTION_DESCRIPTOR,
    u32_num_output_connections: u32,
    pp_output_connections: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    ffi_hresult(|| {
        let obj_ptr = from_cfg(this);
        if obj_ptr.is_null() || pp_input_connections.is_null() || pp_output_connections.is_null() {
            return E_POINTER;
        }
        if u32_num_input_connections != 1 || u32_num_output_connections != 1 {
            return APOERR_NUM_CONNECTIONS_INVALID;
        }

        let obj = &*obj_ptr;
        if obj.is_locked.load(Ordering::Acquire) {
            return APOERR_APO_LOCKED;
        }

        let in_desc = *pp_input_connections;
        let out_desc = *pp_output_connections;
        if in_desc.is_null() || out_desc.is_null() {
            return E_POINTER;
        }

        let (Some(in_fmt), Some(out_fmt)) =
            ((*in_desc).pFormat.as_ref(), (*out_desc).pFormat.as_ref())
        else {
            return APOERR_FORMAT_NOT_SUPPORTED;
        };

        let mut in_uncomp = UNCOMPRESSEDAUDIOFORMAT::default();
        let mut out_uncomp = UNCOMPRESSEDAUDIOFORMAT::default();
        if in_fmt.GetUncompressedAudioFormat(&mut in_uncomp).is_err()
            || out_fmt.GetUncompressedAudioFormat(&mut out_uncomp).is_err()
        {
            return APOERR_FORMAT_NOT_SUPPORTED;
        }

        let Some(sample_fmt) = detect_sample_format(&in_uncomp) else {
            return APOERR_FORMAT_NOT_SUPPORTED;
        };
        if !formats_match(&in_uncomp, &out_uncomp) {
            return APOERR_INVALID_CONNECTION_FORMAT;
        }

        let raw_max_frames = (*in_desc)
            .u32MaxFrameCount
            .min((*out_desc).u32MaxFrameCount);
        if raw_max_frames == 0 || raw_max_frames > MAX_ALLOWED_FRAME_COUNT {
            return APOERR_INVALID_OUTPUT_MAXFRAMECOUNT;
        }

        let sample_rate = (in_uncomp.fFramesPerSecond.round() as u32).clamp(8_000, 192_000);
        let channels = in_uncomp.dwSamplesPerFrame.clamp(1, 8);
        let max_frames = raw_max_frames as usize;
        let bps = sample_fmt.bytes_per_sample();

        // Guard against any byte-count multiplication overflow for max_frames.
        if max_frames
            .checked_mul(channels as usize)
            .and_then(|n| n.checked_mul(bps))
            .is_none()
        {
            return APOERR_INVALID_OUTPUT_MAXFRAMECOUNT;
        }

        // Perform all file I/O and heap allocations OUTSIDE `obj.rt.lock()`.
        let (need_ipc, need_sb) = {
            let rt = obj.rt.lock();
            (rt.ipc.is_none(), rt.sb_ipc.is_none())
        };
        let new_ipc = if need_ipc {
            MappedMicIpc::open_or_create()
        } else {
            None
        };
        let new_sb_ipc = if need_sb {
            MappedSoundboardIpc::open_or_create()
        } else {
            None
        };

        let mut chain = MicDspChain::new(sample_rate as f32);
        let mono_scratch = Vec::with_capacity(max_frames);
        let sb_scratch = vec![0.0_f32; max_frames];
        let sb_raw_scratch = vec![0.0_f32; calc_sb_raw_capacity(max_frames, sample_rate)];

        let ipc_ok;
        {
            let mut rt_guard = obj.rt.lock();
            if obj.is_locked.load(Ordering::Acquire) {
                return APOERR_APO_LOCKED;
            }
            let rt = &mut *rt_guard;
            if rt.ipc.is_none() {
                rt.ipc = new_ipc;
            }
            if rt.sb_ipc.is_none() {
                rt.sb_ipc = new_sb_ipc;
            }
            rt.last_config_seq = 0;
            if let Some(ipc) = &rt.ipc {
                if let Some(cfg) = ipc.poll_mic_config(&mut rt.last_config_seq) {
                    rt.active_cfg = cfg;
                }
                rt.last_host_hb = ipc.host_heartbeat();
            }
            chain.update_config(&rt.active_cfg);

            rt.sample_rate = sample_rate;
            rt.channels = channels;
            rt.sample_fmt = sample_fmt;
            rt.max_frames = max_frames;
            rt.chain = Some(chain);
            rt.mono_scratch = mono_scratch;
            rt.sb_scratch = sb_scratch;
            rt.sb_raw_scratch = sb_raw_scratch;
            rt.sb_resampler.reset();
            rt.host_stale_frames = 0;
            rt.silence_drain_remaining = 0;
            rt.waveform = [0.0; 32];
            ipc_ok = rt.ipc.is_some();

            obj.input_channels.store(channels, Ordering::Release);
            obj.locked_sample_rate.store(sample_rate, Ordering::Release);
            obj.locked_max_frames
                .store(raw_max_frames, Ordering::Release);
            obj.locked_bytes_per_sample
                .store(bps as u32, Ordering::Release);
            obj.is_locked.store(true, Ordering::Release);
        }

        trace_apo(&format!(
            "LockForProcess(sr={sample_rate}, ch={channels}, fmt={sample_fmt:?}, max_frames={max_frames}, ipc_ok={ipc_ok})"
        ));

        S_OK
    })
}

unsafe extern "system" fn cfg_unlock_for_process(this: *mut c_void) -> HRESULT {
    ffi_hresult(|| {
        let obj_ptr = from_cfg(this);
        if obj_ptr.is_null() {
            return E_POINTER;
        }
        let obj = &*obj_ptr;
        if !obj.is_locked.swap(false, Ordering::AcqRel) {
            return APOERR_ALREADY_UNLOCKED;
        }
        S_OK
    })
}

static VTBL_CFG: IAudioProcessingObjectConfiguration_Vtbl =
    IAudioProcessingObjectConfiguration_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: cfg_qi,
            AddRef: cfg_add_ref,
            Release: cfg_release,
        },
        LockForProcess: cfg_lock_for_process,
        UnlockForProcess: cfg_unlock_for_process,
    };

// ============================================================================
// Unaligned-safe PCM/Float decode & encode helpers (zero allocations, zero UB)
// ============================================================================

#[inline]
unsafe fn decode_to_mono(
    in_ptr: usize,
    frames: usize,
    channels: usize,
    sample_fmt: SampleFormat,
    total_bytes: usize,
    dst: &mut Vec<f32>,
) {
    let inv_ch = 1.0_f32 / (channels as f32);
    let raw = std::slice::from_raw_parts(in_ptr as *const u8, total_bytes);

    match sample_fmt {
        SampleFormat::Float32 => {
            if in_ptr.is_multiple_of(std::mem::align_of::<f32>()) {
                let src = std::slice::from_raw_parts(in_ptr as *const f32, frames * channels);
                if channels == 1 {
                    for &s in src {
                        dst.push(sanitize_f32(s).clamp(-1.0, 1.0));
                    }
                } else {
                    for fr in src.chunks_exact(channels) {
                        let mut sum = 0.0_f32;
                        for &s in fr {
                            sum += sanitize_f32(s);
                        }
                        dst.push((sum * inv_ch).clamp(-1.0, 1.0));
                    }
                }
            } else {
                for fr in raw.chunks_exact(channels * 4) {
                    let mut sum = 0.0_f32;
                    for b in fr.as_chunks::<4>().0 {
                        sum += sanitize_f32(f32::from_le_bytes(*b));
                    }
                    dst.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            }
        }
        SampleFormat::Pcm32 => {
            const INV_I32: f32 = 1.0 / 2_147_483_648.0;
            if in_ptr.is_multiple_of(std::mem::align_of::<i32>()) {
                let src = std::slice::from_raw_parts(in_ptr as *const i32, frames * channels);
                for fr in src.chunks_exact(channels) {
                    let mut sum = 0.0_f32;
                    for &s in fr {
                        sum += s as f32 * INV_I32;
                    }
                    dst.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            } else {
                for fr in raw.chunks_exact(channels * 4) {
                    let mut sum = 0.0_f32;
                    for b in fr.as_chunks::<4>().0 {
                        sum += i32::from_le_bytes(*b) as f32 * INV_I32;
                    }
                    dst.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            }
        }
        SampleFormat::Pcm24Packed => {
            const INV_I24: f32 = 1.0 / 8_388_608.0;
            for fr in raw.chunks_exact(channels * 3) {
                let mut sum = 0.0_f32;
                for b in fr.as_chunks::<3>().0 {
                    let v = ((b[2] as i8 as i32) << 16) | ((b[1] as i32) << 8) | (b[0] as i32);
                    sum += v as f32 * INV_I24;
                }
                dst.push((sum * inv_ch).clamp(-1.0, 1.0));
            }
        }
        SampleFormat::Pcm16 => {
            const INV_I16: f32 = 1.0 / 32_768.0;
            if in_ptr.is_multiple_of(std::mem::align_of::<i16>()) {
                let src = std::slice::from_raw_parts(in_ptr as *const i16, frames * channels);
                for fr in src.chunks_exact(channels) {
                    let mut sum = 0.0_f32;
                    for &s in fr {
                        sum += s as f32 * INV_I16;
                    }
                    dst.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            } else {
                for fr in raw.chunks_exact(channels * 2) {
                    let mut sum = 0.0_f32;
                    for b in fr.as_chunks::<2>().0 {
                        sum += i16::from_le_bytes(*b) as f32 * INV_I16;
                    }
                    dst.push((sum * inv_ch).clamp(-1.0, 1.0));
                }
            }
        }
    }
}

#[inline]
unsafe fn encode_from_mono(
    out_ptr: usize,
    frames: usize,
    channels: usize,
    sample_fmt: SampleFormat,
    total_bytes: usize,
    mono: &[f32],
) {
    let raw = std::slice::from_raw_parts_mut(out_ptr as *mut u8, total_bytes);

    match sample_fmt {
        SampleFormat::Float32 => {
            if out_ptr.is_multiple_of(std::mem::align_of::<f32>()) {
                let dst = std::slice::from_raw_parts_mut(out_ptr as *mut f32, frames * channels);
                for (&s_raw, fr) in mono.iter().zip(dst.chunks_exact_mut(channels)) {
                    let s = sanitize_f32(s_raw).clamp(-1.0, 1.0);
                    fr.fill(s);
                }
            } else {
                for (&s_raw, fr) in mono.iter().zip(raw.chunks_exact_mut(channels * 4)) {
                    let bytes = sanitize_f32(s_raw).clamp(-1.0, 1.0).to_le_bytes();
                    for dst_b in fr.as_chunks_mut::<4>().0 {
                        *dst_b = bytes;
                    }
                }
            }
        }
        SampleFormat::Pcm32 => {
            if out_ptr.is_multiple_of(std::mem::align_of::<i32>()) {
                let dst = std::slice::from_raw_parts_mut(out_ptr as *mut i32, frames * channels);
                for (&s_raw, fr) in mono.iter().zip(dst.chunks_exact_mut(channels)) {
                    let s = (sanitize_f32(s_raw).clamp(-1.0, 1.0) * 2_147_483_520.0) as i32;
                    fr.fill(s);
                }
            } else {
                for (&s_raw, fr) in mono.iter().zip(raw.chunks_exact_mut(channels * 4)) {
                    let v = (sanitize_f32(s_raw).clamp(-1.0, 1.0) * 2_147_483_520.0) as i32;
                    let bytes = v.to_le_bytes();
                    for dst_b in fr.as_chunks_mut::<4>().0 {
                        *dst_b = bytes;
                    }
                }
            }
        }
        SampleFormat::Pcm24Packed => {
            for (&s_raw, fr) in mono.iter().zip(raw.chunks_exact_mut(channels * 3)) {
                let v = (sanitize_f32(s_raw).clamp(-1.0, 1.0) * 8_388_607.0) as i32;
                let bytes = [
                    (v & 0xFF) as u8,
                    ((v >> 8) & 0xFF) as u8,
                    ((v >> 16) & 0xFF) as u8,
                ];
                for dst_b in fr.as_chunks_mut::<3>().0 {
                    *dst_b = bytes;
                }
            }
        }
        SampleFormat::Pcm16 => {
            if out_ptr.is_multiple_of(std::mem::align_of::<i16>()) {
                let dst = std::slice::from_raw_parts_mut(out_ptr as *mut i16, frames * channels);
                for (&s_raw, fr) in mono.iter().zip(dst.chunks_exact_mut(channels)) {
                    let s = (sanitize_f32(s_raw).clamp(-1.0, 1.0) * 32_767.0) as i16;
                    fr.fill(s);
                }
            } else {
                for (&s_raw, fr) in mono.iter().zip(raw.chunks_exact_mut(channels * 2)) {
                    let v = (sanitize_f32(s_raw).clamp(-1.0, 1.0) * 32_767.0) as i16;
                    let bytes = v.to_le_bytes();
                    for dst_b in fr.as_chunks_mut::<2>().0 {
                        *dst_b = bytes;
                    }
                }
            }
        }
    }
}

// ============================================================================
// IAudioProcessingObjectRT vtable (real-time audio thread inside audiodg.exe)
// ============================================================================

unsafe extern "system" fn rt_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| AggregatableJimpeeApo::delegating_qi(from_rt(this), riid, ppv))
}

unsafe extern "system" fn rt_add_ref(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_add_ref(from_rt(this))
    })
}

unsafe extern "system" fn rt_release(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_release(from_rt(this))
    })
}

unsafe extern "system" fn rt_apo_process(
    this: *mut c_void,
    u32_num_input_connections: u32,
    pp_input_connections: *const *const APO_CONNECTION_PROPERTY,
    u32_num_output_connections: u32,
    pp_output_connections: *mut *mut APO_CONNECTION_PROPERTY,
) {
    ffi_void(|| {
        if u32_num_input_connections < 1
            || u32_num_output_connections < 1
            || pp_input_connections.is_null()
            || pp_output_connections.is_null()
        {
            return;
        }

        let obj_ptr = from_rt(this);
        if obj_ptr.is_null() {
            return;
        }
        let obj = &*obj_ptr;

        let in_ptr = *pp_input_connections;
        let out_ptr = *pp_output_connections;
        if in_ptr.is_null() || out_ptr.is_null() {
            return;
        }
        let in_conn = &*in_ptr;
        let out_conn = &mut *out_ptr;

        if !obj.is_locked.load(Ordering::Acquire) {
            out_conn.u32ValidFrameCount = 0;
            out_conn.u32BufferFlags = BUFFER_SILENT;
            return;
        }

        let Some(mut rt_guard) = obj.rt.try_lock() else {
            // Contention fallback: always write valid silent metadata and zero output buffer.
            let max_frames = obj.locked_max_frames.load(Ordering::Acquire) as usize;
            let channels = obj.input_channels.load(Ordering::Acquire).max(1) as usize;
            let bps = obj.locked_bytes_per_sample.load(Ordering::Acquire) as usize;
            let frames = (in_conn.u32ValidFrameCount as usize).min(max_frames);
            out_conn.u32ValidFrameCount = frames as u32;
            out_conn.u32BufferFlags = BUFFER_SILENT;
            if out_conn.pBuffer != 0 {
                if let Some(tb) = frames
                    .checked_mul(channels)
                    .and_then(|n| n.checked_mul(bps))
                {
                    if tb > 0 {
                        std::ptr::write_bytes(out_conn.pBuffer as *mut u8, 0, tb);
                    }
                }
            }
            return;
        };
        let rt = &mut *rt_guard;

        let frames = in_conn.u32ValidFrameCount as usize;
        let channels = rt.channels.max(1) as usize;
        let sample_fmt = rt.sample_fmt;
        let bps = sample_fmt.bytes_per_sample();

        // Strictly enforce pre-allocated LockForProcess bounds — NEVER allocate or read/write OOB.
        if frames == 0
            || frames > rt.max_frames
            || frames > rt.mono_scratch.capacity()
            || frames > rt.sb_scratch.len()
        {
            out_conn.u32ValidFrameCount = 0;
            out_conn.u32BufferFlags = BUFFER_SILENT;
            return;
        }

        let Some(total_bytes) = frames
            .checked_mul(channels)
            .and_then(|n| n.checked_mul(bps))
        else {
            out_conn.u32ValidFrameCount = 0;
            out_conn.u32BufferFlags = BUFFER_SILENT;
            return;
        };

        out_conn.u32ValidFrameCount = in_conn.u32ValidFrameCount;
        if in_conn.pBuffer == 0 || out_conn.pBuffer == 0 {
            out_conn.u32BufferFlags = BUFFER_SILENT;
            return;
        }

        // Refresh Mic DSP config, gain/mute, and host liveness from shared memory (zero-alloc).
        let mut gain = 1.0_f32;
        let mut muted = false;
        if let Some(ipc) = &rt.ipc {
            let mut seq = rt.last_config_seq;
            if let Some(new_cfg) = ipc.poll_mic_config(&mut seq) {
                rt.last_config_seq = seq;
                rt.active_cfg = new_cfg;
                if let Some(chain) = &mut rt.chain {
                    chain.update_config(&rt.active_cfg);
                }
            }
            (gain, muted) = ipc.read_gain_and_mute();

            // Auto-unmute if host enabled heartbeat tracking and stopped pulsing for > 3 seconds.
            let cur_hb = ipc.host_heartbeat();
            if cur_hb != 0 {
                if cur_hb != rt.last_host_hb {
                    rt.last_host_hb = cur_hb;
                    rt.host_stale_frames = 0;
                } else {
                    rt.host_stale_frames = rt.host_stale_frames.saturating_add(frames as u64);
                    if rt.host_stale_frames > (rt.sample_rate as u64).saturating_mul(3) {
                        muted = false;
                    }
                }
            }
        }

        // Pop any active Soundboard frames (resampled to `rt.sample_rate`, zero allocations).
        let sb_read = if let Some(sb) = &mut rt.sb_ipc {
            rt.sb_resampler.pop_resampled(
                sb,
                rt.sample_rate,
                &mut rt.sb_raw_scratch,
                &mut rt.sb_scratch[..frames],
            )
        } else {
            0
        };

        rt.mono_scratch.clear();
        let input_is_valid = in_conn.u32BufferFlags == BUFFER_VALID;

        let telemetry = if !input_is_valid || muted {
            // Fill with zeros (guaranteed <= capacity, zero heap allocation).
            rt.mono_scratch.resize(frames, 0.0);
            // Drain RNNoise / IIR state smoothly over a short window after active->silent transition.
            if rt.silence_drain_remaining > 0 {
                if let Some(chain) = &mut rt.chain {
                    let _ = chain.process_mono(&mut rt.mono_scratch[..frames]);
                }
                rt.silence_drain_remaining = rt.silence_drain_remaining.saturating_sub(frames);
                // Re-zero so drained filter tails never leak into silent/muted output.
                rt.mono_scratch[..frames].fill(0.0);
            }
            MicTelemetry::default()
        } else {
            decode_to_mono(
                in_conn.pBuffer,
                frames,
                channels,
                sample_fmt,
                total_bytes,
                &mut rt.mono_scratch,
            );
            rt.silence_drain_remaining = SILENCE_DRAIN_FRAMES;

            // Run full Mic DSP Chain (80 Hz HPF -> RNNoise AI NC -> Gate -> EQ -> De-Esser -> Comp -> Limiter)
            let tel = if let Some(chain) = &mut rt.chain {
                chain.process_mono(&mut rt.mono_scratch[..frames])
            } else {
                MicTelemetry::default()
            };
            let safe_gain = sanitize_f32(gain).clamp(0.0, 1.0);
            for s in &mut rt.mono_scratch[..frames] {
                *s = sanitize_f32(*s * safe_gain).clamp(-1.0, 1.0);
            }
            tel
        };

        // Mix Soundboard cleanly POST-AI-NC / POST-GATE with soft ceiling to prevent digital clipping
        if sb_read > 0 {
            let mix_len = sb_read.min(frames);
            for i in 0..mix_len {
                let mixed = sanitize_f32(rt.mono_scratch[i] + rt.sb_scratch[i]);
                rt.mono_scratch[i] = mixed.clamp(-0.98, 0.98);
            }
        }

        // Sanitize output and track peak so closed-gate silent buffers emit BUFFER_SILENT
        let mut peak = 0.0_f32;
        for s in &mut rt.mono_scratch[..frames] {
            let clean = sanitize_f32(*s).clamp(-1.0, 1.0);
            *s = clean;
            peak = peak.max(clean.abs());
        }

        if peak < 1e-6 {
            std::ptr::write_bytes(out_conn.pBuffer as *mut u8, 0, total_bytes);
            out_conn.u32BufferFlags = BUFFER_SILENT;
        } else {
            encode_from_mono(
                out_conn.pBuffer,
                frames,
                channels,
                sample_fmt,
                total_bytes,
                &rt.mono_scratch[..frames],
            );
            out_conn.u32BufferFlags = BUFFER_VALID;
        }

        // Update 32-sample live waveform & atomic telemetry for JIMPEE UI
        let stride = (frames / 32).max(1);
        for i in 0..32 {
            let sample = rt.mono_scratch[(i * stride).min(frames - 1)];
            rt.waveform[i] = sanitize_f32(rt.waveform[i] * 0.45 + sample * 0.55).clamp(-1.0, 1.0);
        }
        if let Some(ipc) = &rt.ipc {
            let sr = rt.sample_rate;
            let ch = rt.channels;
            let wave = rt.waveform;
            ipc.write_apo_telemetry(sr, ch, telemetry, &wave);
        }
    });
}

unsafe extern "system" fn rt_calc_input_frames(
    _this: *mut c_void,
    u32_output_frame_count: u32,
) -> u32 {
    ffi_u32(u32_output_frame_count, || u32_output_frame_count)
}

unsafe extern "system" fn rt_calc_output_frames(
    _this: *mut c_void,
    u32_input_frame_count: u32,
) -> u32 {
    ffi_u32(u32_input_frame_count, || u32_input_frame_count)
}

static VTBL_RT: IAudioProcessingObjectRT_Vtbl = IAudioProcessingObjectRT_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: rt_qi,
        AddRef: rt_add_ref,
        Release: rt_release,
    },
    APOProcess: rt_apo_process,
    CalcInputFrames: rt_calc_input_frames,
    CalcOutputFrames: rt_calc_output_frames,
};

// ============================================================================
// IAudioSystemEffects + IAudioSystemEffects2 vtable
// ============================================================================

unsafe extern "system" fn sysfx2_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| AggregatableJimpeeApo::delegating_qi(from_sysfx2(this), riid, ppv))
}

unsafe extern "system" fn sysfx2_add_ref(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_add_ref(from_sysfx2(this))
    })
}

unsafe extern "system" fn sysfx2_release(this: *mut c_void) -> u32 {
    ffi_u32(0, || {
        AggregatableJimpeeApo::delegating_release(from_sysfx2(this))
    })
}

unsafe extern "system" fn sysfx2_get_effects_list(
    _this: *mut c_void,
    ppeffectsids: *mut *mut GUID,
    pceffects: *mut u32,
    _event: HANDLE,
) -> HRESULT {
    ffi_hresult(|| {
        if ppeffectsids.is_null() || pceffects.is_null() {
            return E_POINTER;
        }
        let ptr = CoTaskMemAlloc(std::mem::size_of::<GUID>()) as *mut GUID;
        if ptr.is_null() {
            *ppeffectsids = std::ptr::null_mut();
            *pceffects = 0;
            return E_OUTOFMEMORY;
        }
        *ptr = AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION;
        *ppeffectsids = ptr;
        *pceffects = 1;
        S_OK
    })
}

static VTBL_SYSFX2: IAudioSystemEffects2_Vtbl = IAudioSystemEffects2_Vtbl {
    base__: IAudioSystemEffects_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: sysfx2_qi,
            AddRef: sysfx2_add_ref,
            Release: sysfx2_release,
        },
    },
    GetEffectsList: sysfx2_get_effects_list,
};

// ============================================================================
// COM Class Factory (supports COM Aggregation required by Windows audiodg.exe!)
// ============================================================================

#[implement(IClassFactory)]
struct JimpeeApoFactory;

impl JimpeeApoFactory {
    fn new() -> Self {
        dll_object_inc();
        Self
    }
}

impl Drop for JimpeeApoFactory {
    fn drop(&mut self) {
        dll_object_dec();
    }
}

impl IClassFactory_Impl for JimpeeApoFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        unsafe {
            *ppvobject = std::ptr::null_mut();
            let outer_raw = punkouter
                .map(|u| u.as_raw())
                .unwrap_or(std::ptr::null_mut());
            trace_apo(&format!(
                "IClassFactory::CreateInstance(outer={}, riid={:?})",
                !outer_raw.is_null(),
                *riid
            ));

            // COM aggregation spec: when aggregating, caller MUST request IID_IUnknown
            if !outer_raw.is_null() && *riid != IUnknown::IID {
                trace_apo(
                    "IClassFactory::CreateInstance -> E_NOINTERFACE (non-IUnknown with outer)",
                );
                return Err(Error::from(E_NOINTERFACE));
            }

            let obj = Box::into_raw(AggregatableJimpeeApo::new(outer_raw));
            let hr = AggregatableJimpeeApo::non_delegating_qi(obj, riid, ppvobject);
            AggregatableJimpeeApo::non_delegating_release(obj);
            trace_apo(&format!("IClassFactory::CreateInstance -> hr={hr:?}"));
            hr.ok()
        }
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        if flock.as_bool() {
            dll_lock_inc();
        } else {
            dll_lock_dec();
        }
        Ok(())
    }
}

fn write_utf16_fixed(dst: &mut [u16; 256], s: &str) {
    dst.fill(0);
    for (slot, ch) in dst.iter_mut().take(255).zip(s.encode_utf16()) {
        *slot = ch;
    }
    dst[255] = 0;
}

/// COM in-process server entry point returning `IClassFactory` for `CLSID_JIMPEE_MIC_APO`.
///
/// # Safety
/// - `rclsid` and `riid` must be valid, non-null pointers to `GUID` values (null pointers return `E_POINTER`).
/// - `ppv` must be a valid, writable pointer to `*mut c_void` (null returns `E_POINTER`).
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    ffi_hresult(|| {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_POINTER;
        }
        *ppv = std::ptr::null_mut();
        trace_apo(&format!(
            "DllGetClassObject(clsid={:?}, riid={:?})",
            *rclsid, *riid
        ));
        if *rclsid != CLSID_JIMPEE_MIC_APO {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = JimpeeApoFactory::new().into();
        factory.query(riid, ppv)
    })
}

/// COM DLL unload probe returning `S_OK` only when no live APOs, class factories, or server locks exist.
///
/// # Safety
/// Must be called according to the COM in-process server lifetime contract.
#[no_mangle]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    ffi_hresult(|| {
        if DLL_OBJECT_COUNT.load(Ordering::Acquire) == 0
            && DLL_LOCK_COUNT.load(Ordering::Acquire) == 0
        {
            S_OK
        } else {
            S_FALSE
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_ipc::SOUNDBOARD_LEAD_SAMPLES;
    use std::mem::ManuallyDrop;
    use windows::Win32::Media::Audio::Apo::{
        IAudioMediaType_Vtbl, APO_CONNECTION_BUFFER_TYPE_ALLOCATED, BUFFER_INVALID,
    };
    use windows::Win32::Media::Audio::WAVEFORMATEX;
    use windows::Win32::System::Com::CoTaskMemFree;

    static TEST_DLL_LOCK: Mutex<()> = Mutex::new(());

    #[repr(C)]
    struct MockOuter {
        vtbl: *const IUnknown_Vtbl,
        refs: AtomicU32,
        inner: *mut c_void,
    }

    unsafe extern "system" fn outer_qi(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        let outer = &mut *(this as *mut MockOuter);
        if *riid == IUnknown::IID {
            *ppv = this;
            outer.refs.fetch_add(1, Ordering::Relaxed);
            return S_OK;
        }
        raw_query_interface(outer.inner, riid, ppv)
    }

    unsafe extern "system" fn outer_add_ref(this: *mut c_void) -> u32 {
        let outer = &*(this as *const MockOuter);
        outer.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn outer_release(this: *mut c_void) -> u32 {
        let outer = &*(this as *const MockOuter);
        outer.refs.fetch_sub(1, Ordering::Relaxed) - 1
    }

    static MOCK_OUTER_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
        QueryInterface: outer_qi,
        AddRef: outer_add_ref,
        Release: outer_release,
    };

    /// Minimal COM `IAudioMediaType` mock for testing `IsInputFormatSupported` & `LockForProcess`.
    #[repr(C)]
    struct MockAudioMediaType {
        vtbl: *const IAudioMediaType_Vtbl,
        refs: AtomicU32,
        uncompressed: Option<UNCOMPRESSEDAUDIOFORMAT>,
    }

    impl MockAudioMediaType {
        fn new_uncompressed(fmt: UNCOMPRESSEDAUDIOFORMAT) -> IAudioMediaType {
            let boxed = Box::new(Self {
                vtbl: &MOCK_MEDIA_TYPE_VTBL,
                refs: AtomicU32::new(1),
                uncompressed: Some(fmt),
            });
            let raw = Box::into_raw(boxed) as *mut c_void;
            unsafe { Interface::from_raw(raw) }
        }

        fn new_compressed() -> IAudioMediaType {
            let boxed = Box::new(Self {
                vtbl: &MOCK_MEDIA_TYPE_VTBL,
                refs: AtomicU32::new(1),
                uncompressed: None,
            });
            let raw = Box::into_raw(boxed) as *mut c_void;
            unsafe { Interface::from_raw(raw) }
        }
    }

    unsafe extern "system" fn mt_qi(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if riid.is_null() || ppv.is_null() {
            return E_POINTER;
        }
        if *riid == IUnknown::IID || *riid == IAudioMediaType::IID {
            *ppv = this;
            mt_add_ref(this);
            S_OK
        } else {
            *ppv = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn mt_add_ref(this: *mut c_void) -> u32 {
        (*(this as *const MockAudioMediaType))
            .refs
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    unsafe extern "system" fn mt_release(this: *mut c_void) -> u32 {
        let obj = this as *mut MockAudioMediaType;
        let prev = (*obj).refs.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            drop(Box::from_raw(obj));
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn mt_is_compressed(this: *mut c_void, out: *mut BOOL) -> HRESULT {
        let obj = &*(this as *const MockAudioMediaType);
        *out = BOOL(i32::from(obj.uncompressed.is_none()));
        S_OK
    }

    unsafe extern "system" fn mt_is_equal(
        _this: *mut c_void,
        _other: *mut c_void,
        _flags: *mut u32,
    ) -> HRESULT {
        S_OK
    }

    unsafe extern "system" fn mt_get_audio_format(_this: *mut c_void) -> *mut WAVEFORMATEX {
        std::ptr::null_mut()
    }

    unsafe extern "system" fn mt_get_uncompressed(
        this: *mut c_void,
        out: *mut UNCOMPRESSEDAUDIOFORMAT,
    ) -> HRESULT {
        let obj = &*(this as *const MockAudioMediaType);
        match obj.uncompressed {
            Some(fmt) => {
                *out = fmt;
                S_OK
            }
            None => E_FAIL,
        }
    }

    static MOCK_MEDIA_TYPE_VTBL: IAudioMediaType_Vtbl = IAudioMediaType_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: mt_qi,
            AddRef: mt_add_ref,
            Release: mt_release,
        },
        IsCompressedFormat: mt_is_compressed,
        IsEqual: mt_is_equal,
        GetAudioFormat: mt_get_audio_format,
        GetUncompressedAudioFormat: mt_get_uncompressed,
    };

    fn make_uncomp(guid: GUID, ch: u32, bytes: u32, bits: u32, sr: f32) -> UNCOMPRESSEDAUDIOFORMAT {
        UNCOMPRESSEDAUDIOFORMAT {
            guidFormatType: guid,
            dwSamplesPerFrame: ch,
            dwBytesPerSampleContainer: bytes,
            dwValidBitsPerSample: bits,
            fFramesPerSecond: sr,
            dwChannelMask: 0,
        }
    }

    fn make_desc(fmt: Option<IAudioMediaType>, max_frames: u32) -> APO_CONNECTION_DESCRIPTOR {
        APO_CONNECTION_DESCRIPTOR {
            Type: APO_CONNECTION_BUFFER_TYPE_ALLOCATED,
            pBuffer: 0,
            u32MaxFrameCount: max_frames,
            pFormat: ManuallyDrop::new(fmt),
            u32Signature: 0,
        }
    }

    unsafe fn make_locked_test_apo(
        sample_rate: u32,
        channels: u32,
        sample_fmt: SampleFormat,
        max_frames: usize,
        cfg: Option<MicDspConfig>,
    ) -> *mut AggregatableJimpeeApo {
        let obj = Box::into_raw(AggregatableJimpeeApo::new(std::ptr::null_mut()));
        {
            let mut rt = (*obj).rt.lock();
            rt.ipc = None;
            rt.sb_ipc = None;
            rt.sample_rate = sample_rate;
            rt.channels = channels;
            rt.sample_fmt = sample_fmt;
            rt.max_frames = max_frames;
            let mut chain = MicDspChain::new(sample_rate as f32);
            if let Some(c) = cfg {
                rt.active_cfg = c;
            }
            chain.update_config(&rt.active_cfg);
            rt.chain = Some(chain);
            rt.mono_scratch = Vec::with_capacity(max_frames);
            rt.sb_scratch = vec![0.0_f32; max_frames];
            rt.sb_raw_scratch = vec![0.0_f32; calc_sb_raw_capacity(max_frames, sample_rate)];
        }
        (*obj).input_channels.store(channels, Ordering::Release);
        (*obj)
            .locked_sample_rate
            .store(sample_rate, Ordering::Release);
        (*obj)
            .locked_max_frames
            .store(max_frames as u32, Ordering::Release);
        (*obj)
            .locked_bytes_per_sample
            .store(sample_fmt.bytes_per_sample() as u32, Ordering::Release);
        (*obj).is_locked.store(true, Ordering::Release);
        obj
    }

    #[test]
    fn com_aggregation_factory_refcount_and_standalone_work() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            assert_eq!(DllCanUnloadNow(), S_OK);

            let mut factory_raw: *mut c_void = std::ptr::null_mut();
            let hr =
                DllGetClassObject(&CLSID_JIMPEE_MIC_APO, &IClassFactory::IID, &mut factory_raw);
            assert_eq!(hr, S_OK);
            let factory: IClassFactory = Interface::from_raw(factory_raw);

            // Live IClassFactory MUST keep DllCanUnloadNow == S_FALSE!
            assert_eq!(DllCanUnloadNow(), S_FALSE);

            // Unmatched LockServer(FALSE) must not underflow
            factory.LockServer(BOOL(0)).expect("LockServer(FALSE)");
            assert_eq!(DllCanUnloadNow(), S_FALSE);
            factory.LockServer(BOOL(1)).expect("LockServer(TRUE)");
            factory.LockServer(BOOL(0)).expect("LockServer(FALSE)");

            // 1. Standalone creation (lightweight discovery — chain not allocated yet!)
            let apo: IAudioProcessingObject = factory.CreateInstance(None).expect("standalone APO");
            let reg_ptr = apo.GetRegistrationProperties().expect("reg props");
            assert_eq!((*reg_ptr).clsid, CLSID_JIMPEE_MIC_APO);
            assert_eq!((*reg_ptr).u32NumAPOInterfaces, 1);
            CoTaskMemFree(Some(reg_ptr as *const c_void));

            // Unlocked APO must return APOERR_ALREADY_UNLOCKED for GetLatency & GetInputChannelCount
            assert_eq!(
                apo.GetLatency().unwrap_err().code(),
                APOERR_ALREADY_UNLOCKED
            );
            assert_eq!(
                apo.GetInputChannelCount().unwrap_err().code(),
                APOERR_ALREADY_UNLOCKED
            );

            let sysfx2: IAudioSystemEffects2 = apo.cast().expect("cast sysfx2");
            let mut eff_ptr: *mut GUID = std::ptr::null_mut();
            let mut eff_cnt: u32 = 0;
            sysfx2
                .GetEffectsList(&mut eff_ptr, &mut eff_cnt, HANDLE::default())
                .expect("GetEffectsList");
            assert_eq!(eff_cnt, 1);
            assert_eq!(*eff_ptr, AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION);
            CoTaskMemFree(Some(eff_ptr as *const c_void));
            drop(sysfx2);
            drop(apo);

            // Factory is STILL alive -> DllCanUnloadNow must STILL be S_FALSE!
            assert_eq!(DllCanUnloadNow(), S_FALSE);

            // 2. Aggregated creation (exactly how Windows audiodg.exe creates every APO!)
            let mut mock_outer = MockOuter {
                vtbl: &MOCK_OUTER_VTBL,
                refs: AtomicU32::new(1),
                inner: std::ptr::null_mut(),
            };
            let outer_ptr = &mut mock_outer as *mut MockOuter as *mut c_void;
            let outer_unk: &IUnknown = &*(&outer_ptr as *const *mut c_void as *const IUnknown);

            // Requesting non-IUnknown with outer must fail with E_NOINTERFACE
            let bad: Result<IAudioProcessingObject> = factory.CreateInstance(outer_unk);
            assert!(bad.is_err());

            // Requesting IUnknown with outer must succeed
            let inner_unk: IUnknown = factory
                .CreateInstance(outer_unk)
                .expect("aggregated IUnknown");
            mock_outer.inner = inner_unk.as_raw();

            // Outer delegates QI for IAudioProcessingObject -> inner, whose AddRef delegates back to outer!
            let mut apo_via_agg: *mut c_void = std::ptr::null_mut();
            let qi_hr =
                raw_query_interface(outer_ptr, &IAudioProcessingObject::IID, &mut apo_via_agg);
            assert_eq!(qi_hr, S_OK);
            assert!(!apo_via_agg.is_null());
            assert_eq!(mock_outer.refs.load(Ordering::Relaxed), 2);

            raw_release(apo_via_agg);
            assert_eq!(mock_outer.refs.load(Ordering::Relaxed), 1);

            drop(inner_unk);
            assert_eq!(DllCanUnloadNow(), S_FALSE);
            drop(factory);
            assert_eq!(DllCanUnloadNow(), S_OK);
        }
    }

    #[test]
    fn format_negotiation_and_lock_for_process_validation() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            let obj = Box::into_raw(AggregatableJimpeeApo::new(std::ptr::null_mut()));
            let apo_iface =
                AggregatableJimpeeApo::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_apo));
            let cfg_iface =
                AggregatableJimpeeApo::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_cfg));

            let f32_48k = MockAudioMediaType::new_uncompressed(make_uncomp(
                KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                2,
                4,
                32,
                48_000.0,
            ));
            let pcm16_44k = MockAudioMediaType::new_uncompressed(make_uncomp(
                KSDATAFORMAT_SUBTYPE_PCM,
                1,
                2,
                16,
                44_100.0,
            ));
            let bad_8bit = MockAudioMediaType::new_uncompressed(make_uncomp(
                KSDATAFORMAT_SUBTYPE_PCM,
                2,
                1,
                8,
                48_000.0,
            ));
            let compressed = MockAudioMediaType::new_compressed();

            // 1. Valid request with null opposite -> S_OK
            let mut supported: *mut c_void = std::ptr::null_mut();
            assert_eq!(
                apo_is_input_format_supported(
                    apo_iface,
                    std::ptr::null_mut(),
                    f32_48k.as_raw(),
                    &mut supported
                ),
                S_OK
            );
            raw_release(supported);

            // 2. Valid request + matching opposite -> S_OK
            assert_eq!(
                apo_is_output_format_supported(
                    apo_iface,
                    f32_48k.as_raw(),
                    f32_48k.as_raw(),
                    &mut supported
                ),
                S_OK
            );
            raw_release(supported);

            // 3. Valid request + different valid opposite -> S_FALSE preferring opposite
            assert_eq!(
                apo_is_input_format_supported(
                    apo_iface,
                    pcm16_44k.as_raw(),
                    f32_48k.as_raw(),
                    &mut supported
                ),
                S_FALSE
            );
            assert_eq!(supported, pcm16_44k.as_raw());
            raw_release(supported);

            // 4. Unsupported/compressed opposite MUST fail with APOERR_FORMAT_NOT_SUPPORTED
            assert_eq!(
                apo_is_input_format_supported(
                    apo_iface,
                    bad_8bit.as_raw(),
                    f32_48k.as_raw(),
                    &mut supported
                ),
                APOERR_FORMAT_NOT_SUPPORTED
            );
            assert_eq!(
                apo_is_output_format_supported(
                    apo_iface,
                    compressed.as_raw(),
                    f32_48k.as_raw(),
                    &mut supported
                ),
                APOERR_FORMAT_NOT_SUPPORTED
            );

            // 5. LockForProcess rejects format mismatch, unsupported format, and 0 max_frames
            let mut in_bad = make_desc(Some(bad_8bit.clone()), 480);
            let mut out_good = make_desc(Some(f32_48k.clone()), 480);
            let in_arr = [&in_bad as *const _];
            let out_arr = [&out_good as *const _];
            assert_eq!(
                cfg_lock_for_process(cfg_iface, 1, in_arr.as_ptr(), 1, out_arr.as_ptr()),
                APOERR_FORMAT_NOT_SUPPORTED
            );

            let mut in_pcm16 = make_desc(Some(pcm16_44k.clone()), 480);
            let in_mis = [&in_pcm16 as *const _];
            assert_eq!(
                cfg_lock_for_process(cfg_iface, 1, in_mis.as_ptr(), 1, out_arr.as_ptr()),
                APOERR_INVALID_CONNECTION_FORMAT
            );

            let mut in_zero = make_desc(Some(f32_48k.clone()), 0);
            let in_z = [&in_zero as *const _];
            assert_eq!(
                cfg_lock_for_process(cfg_iface, 1, in_z.as_ptr(), 1, out_arr.as_ptr()),
                APOERR_INVALID_OUTPUT_MAXFRAMECOUNT
            );

            // 6. Valid LockForProcess with >2048 max_frames (4096) succeeds and computes dynamic latency
            let mut in_ok = make_desc(Some(pcm16_44k.clone()), 4096);
            let mut out_ok = make_desc(Some(pcm16_44k.clone()), 4096);
            let in_ok_arr = [&in_ok as *const _];
            let out_ok_arr = [&out_ok as *const _];
            assert_eq!(
                cfg_lock_for_process(cfg_iface, 1, in_ok_arr.as_ptr(), 1, out_ok_arr.as_ptr()),
                S_OK
            );
            // Second LockForProcess while locked must fail with APOERR_APO_LOCKED
            assert_eq!(
                cfg_lock_for_process(cfg_iface, 1, in_ok_arr.as_ptr(), 1, out_ok_arr.as_ptr()),
                APOERR_APO_LOCKED
            );

            // Latency scales with sample rate (480 / 44100 s = 108_843 * 100ns)
            let mut latency: i64 = 0;
            assert_eq!(apo_get_latency(apo_iface, &mut latency), S_OK);
            assert_eq!(latency, (480 * 10_000_000) / 44_100);

            let mut ch_cnt: u32 = 0;
            assert_eq!(apo_get_input_channel_count(apo_iface, &mut ch_cnt), S_OK);
            assert_eq!(ch_cnt, 1);

            assert_eq!(cfg_unlock_for_process(cfg_iface), S_OK);
            assert_eq!(cfg_unlock_for_process(cfg_iface), APOERR_ALREADY_UNLOCKED);

            // Manually drop ManuallyDrop<Option<IAudioMediaType>> fields in test descriptors
            ManuallyDrop::drop(&mut in_bad.pFormat);
            ManuallyDrop::drop(&mut out_good.pFormat);
            ManuallyDrop::drop(&mut in_pcm16.pFormat);
            ManuallyDrop::drop(&mut in_zero.pFormat);
            ManuallyDrop::drop(&mut in_ok.pFormat);
            ManuallyDrop::drop(&mut out_ok.pFormat);
            AggregatableJimpeeApo::non_delegating_release(obj);
        }
    }

    #[test]
    fn apo_process_handles_silence_invalid_nan_and_stereo_float32_in_place() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            let mut cfg = MicDspConfig::default();
            cfg.noise_gate.enabled = true;
            cfg.noise_gate.auto_threshold = false;
            cfg.noise_gate.threshold_db = -30.0;
            let obj = make_locked_test_apo(48_000, 2, SampleFormat::Float32, 4096, Some(cfg));
            let rt_iface =
                AggregatableJimpeeApo::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_rt));

            let frames = 480u32;
            let mut buf = vec![0.0_f32; (frames * 2) as usize];

            // 1. Silent input buffer must zero output and emit BUFFER_SILENT
            let in_prop_silent = APO_CONNECTION_PROPERTY {
                pBuffer: buf.as_mut_ptr() as usize,
                u32ValidFrameCount: frames,
                u32BufferFlags: BUFFER_SILENT,
                u32Signature: 0,
            };
            let mut out_prop = APO_CONNECTION_PROPERTY {
                pBuffer: buf.as_mut_ptr() as usize,
                u32ValidFrameCount: 0,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let in_ptrs = [&in_prop_silent as *const APO_CONNECTION_PROPERTY];
            let mut out_ptrs = [&mut out_prop as *mut APO_CONNECTION_PROPERTY];

            rt_apo_process(rt_iface, 1, in_ptrs.as_ptr(), 1, out_ptrs.as_mut_ptr());
            assert_eq!(out_prop.u32ValidFrameCount, frames);
            assert_eq!(out_prop.u32BufferFlags, BUFFER_SILENT);

            // 2. BUFFER_INVALID must NOT read garbage input; must emit zeroed BUFFER_SILENT
            buf.fill(0.99);
            let in_prop_invalid = APO_CONNECTION_PROPERTY {
                pBuffer: buf.as_mut_ptr() as usize,
                u32ValidFrameCount: frames,
                u32BufferFlags: BUFFER_INVALID,
                u32Signature: 0,
            };
            let in_inv = [&in_prop_invalid as *const _];
            rt_apo_process(rt_iface, 1, in_inv.as_ptr(), 1, out_ptrs.as_mut_ptr());
            assert_eq!(out_prop.u32BufferFlags, BUFFER_SILENT);
            assert!(buf.iter().all(|&s| s == 0.0));

            // 3. NaN/Inf samples in input must be sanitized and never poison output
            for (idx, slot) in buf.iter_mut().enumerate() {
                *slot = if idx % 3 == 0 {
                    f32::NAN
                } else {
                    f32::INFINITY
                };
            }
            let in_prop_nan = APO_CONNECTION_PROPERTY {
                pBuffer: buf.as_mut_ptr() as usize,
                u32ValidFrameCount: frames,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let in_nan = [&in_prop_nan as *const _];
            rt_apo_process(rt_iface, 1, in_nan.as_ptr(), 1, out_ptrs.as_mut_ptr());
            assert!(buf.iter().all(|s| s.is_finite()));

            // 4. Active voice on Left channel (Focusrite Input 1) must average to mono, open gate, and stay finite
            for b in 0..10 {
                for i in 0..frames as usize {
                    let t = (b * frames as usize + i) as f32 / 48_000.0;
                    buf[i * 2] = 0.5 * (2.0 * std::f32::consts::PI * 300.0 * t).sin();
                    buf[i * 2 + 1] = 0.0;
                }
                let in_prop = APO_CONNECTION_PROPERTY {
                    pBuffer: buf.as_mut_ptr() as usize,
                    u32ValidFrameCount: frames,
                    u32BufferFlags: BUFFER_VALID,
                    u32Signature: 0,
                };
                out_prop.u32ValidFrameCount = 0;
                out_prop.u32BufferFlags = BUFFER_SILENT;
                let in_p = [&in_prop as *const APO_CONNECTION_PROPERTY];
                let mut out_p = [&mut out_prop as *mut APO_CONNECTION_PROPERTY];
                rt_apo_process(rt_iface, 1, in_p.as_ptr(), 1, out_p.as_mut_ptr());
            }
            assert_eq!(out_prop.u32ValidFrameCount, frames);
            assert_eq!(out_prop.u32BufferFlags, BUFFER_VALID);
            assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            for fr in buf.as_chunks::<2>().0 {
                assert!((fr[0] - fr[1]).abs() < 1e-6);
            }

            // 5. Large buffer (> 2048 frames, within LockForProcess max_frames=4096) with ZERO reallocation!
            let big_frames = 3_840u32;
            let cap_before = (*obj).rt.lock().mono_scratch.capacity();
            let mut big_in = vec![0.25_f32; (big_frames * 2) as usize];
            let mut big_out = vec![0.0_f32; (big_frames * 2) as usize];
            let in_big = APO_CONNECTION_PROPERTY {
                pBuffer: big_in.as_mut_ptr() as usize,
                u32ValidFrameCount: big_frames,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let mut out_big = APO_CONNECTION_PROPERTY {
                pBuffer: big_out.as_mut_ptr() as usize,
                u32ValidFrameCount: 0,
                u32BufferFlags: BUFFER_SILENT,
                u32Signature: 0,
            };
            let in_bp = [&in_big as *const _];
            let mut out_bp = [&mut out_big as *mut _];
            rt_apo_process(rt_iface, 1, in_bp.as_ptr(), 1, out_bp.as_mut_ptr());
            assert_eq!(out_big.u32ValidFrameCount, big_frames);
            assert_eq!((*obj).rt.lock().mono_scratch.capacity(), cap_before);

            // 6. Oversized buffer (> max_frames) is safely rejected without OOB or panic
            let over_in = APO_CONNECTION_PROPERTY {
                pBuffer: big_in.as_mut_ptr() as usize,
                u32ValidFrameCount: 5000,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let in_op = [&over_in as *const _];
            rt_apo_process(rt_iface, 1, in_op.as_ptr(), 1, out_bp.as_mut_ptr());
            assert_eq!(out_big.u32ValidFrameCount, 0);
            assert_eq!(out_big.u32BufferFlags, BUFFER_SILENT);

            AggregatableJimpeeApo::non_delegating_release(obj);
        }
    }

    fn bypass_mic_config() -> MicDspConfig {
        let mut cfg = MicDspConfig {
            high_pass_enabled: false,
            ..MicDspConfig::default()
        };
        cfg.ai_noise_cancel.enabled = false;
        cfg.noise_gate.enabled = false;
        cfg.eq.enabled = false;
        cfg.compressor.enabled = false;
        cfg.limiter.enabled = false;
        cfg
    }

    #[test]
    fn apo_process_all_pcm_formats_out_of_place_and_try_lock_fallback() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            let bypass_cfg = bypass_mic_config();

            let frames = 480usize;

            // Pcm16 stereo out-of-place
            {
                let obj = make_locked_test_apo(
                    48_000,
                    2,
                    SampleFormat::Pcm16,
                    frames,
                    Some(bypass_cfg.clone()),
                );
                let rt_iface = AggregatableJimpeeApo::iface_ptr(
                    obj,
                    offset_of!(AggregatableJimpeeApo, vtbl_rt),
                );
                let mut src = vec![0i16; frames * 2];
                let mut dst = vec![0i16; frames * 2];
                for i in 0..frames {
                    src[i * 2] = 16_384;
                    src[i * 2 + 1] = 16_384;
                }
                let in_p = APO_CONNECTION_PROPERTY {
                    pBuffer: src.as_ptr() as usize,
                    u32ValidFrameCount: frames as u32,
                    u32BufferFlags: BUFFER_VALID,
                    u32Signature: 0,
                };
                let mut out_p = APO_CONNECTION_PROPERTY {
                    pBuffer: dst.as_mut_ptr() as usize,
                    u32ValidFrameCount: 0,
                    u32BufferFlags: BUFFER_SILENT,
                    u32Signature: 0,
                };
                let ins = [&in_p as *const _];
                let mut outs = [&mut out_p as *mut _];
                rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
                assert_eq!(out_p.u32BufferFlags, BUFFER_VALID);
                // Averaging 0.5*(L+R) keeps amplitude ~16384 (no +6 dB clipping!)
                assert!((dst[0] - 16_383).abs() <= 4, "got {}", dst[0]);
                assert_eq!(dst[0], dst[1]);

                // Contention fallback while rt mutex is held must zero output & emit BUFFER_SILENT
                dst.fill(12345);
                let _held = (*obj).rt.lock();
                rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
                drop(_held);
                assert_eq!(out_p.u32ValidFrameCount, frames as u32);
                assert_eq!(out_p.u32BufferFlags, BUFFER_SILENT);
                assert!(dst.iter().all(|&s| s == 0));

                AggregatableJimpeeApo::non_delegating_release(obj);
            }

            // Pcm32 mono out-of-place
            {
                let obj = make_locked_test_apo(
                    48_000,
                    1,
                    SampleFormat::Pcm32,
                    frames,
                    Some(bypass_cfg.clone()),
                );
                let rt_iface = AggregatableJimpeeApo::iface_ptr(
                    obj,
                    offset_of!(AggregatableJimpeeApo, vtbl_rt),
                );
                let src = vec![1_073_741_824i32; frames]; // +0.5 FS
                let mut dst = vec![0i32; frames];
                let in_p = APO_CONNECTION_PROPERTY {
                    pBuffer: src.as_ptr() as usize,
                    u32ValidFrameCount: frames as u32,
                    u32BufferFlags: BUFFER_VALID,
                    u32Signature: 0,
                };
                let mut out_p = APO_CONNECTION_PROPERTY {
                    pBuffer: dst.as_mut_ptr() as usize,
                    u32ValidFrameCount: 0,
                    u32BufferFlags: BUFFER_SILENT,
                    u32Signature: 0,
                };
                let ins = [&in_p as *const _];
                let mut outs = [&mut out_p as *mut _];
                rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
                assert_eq!(out_p.u32BufferFlags, BUFFER_VALID);
                assert!((dst[0] - 1_073_741_760).abs() <= 1024, "got {}", dst[0]);
                AggregatableJimpeeApo::non_delegating_release(obj);
            }

            // Pcm24Packed stereo out-of-place
            {
                let obj = make_locked_test_apo(
                    48_000,
                    2,
                    SampleFormat::Pcm24Packed,
                    frames,
                    Some(bypass_cfg),
                );
                let rt_iface = AggregatableJimpeeApo::iface_ptr(
                    obj,
                    offset_of!(AggregatableJimpeeApo, vtbl_rt),
                );
                // +0.5 FS in 24-bit signed LE = 0x40_00_00 -> bytes [0x00, 0x00, 0x40]
                let mut src = vec![0u8; frames * 2 * 3];
                for chunk in src.as_chunks_mut::<3>().0 {
                    *chunk = [0x00, 0x00, 0x40];
                }
                let mut dst = vec![0u8; frames * 2 * 3];
                let in_p = APO_CONNECTION_PROPERTY {
                    pBuffer: src.as_ptr() as usize,
                    u32ValidFrameCount: frames as u32,
                    u32BufferFlags: BUFFER_VALID,
                    u32Signature: 0,
                };
                let mut out_p = APO_CONNECTION_PROPERTY {
                    pBuffer: dst.as_mut_ptr() as usize,
                    u32ValidFrameCount: 0,
                    u32BufferFlags: BUFFER_SILENT,
                    u32Signature: 0,
                };
                let ins = [&in_p as *const _];
                let mut outs = [&mut out_p as *mut _];
                rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
                assert_eq!(out_p.u32BufferFlags, BUFFER_VALID);
                let out_v =
                    ((dst[2] as i8 as i32) << 16) | ((dst[1] as i32) << 8) | (dst[0] as i32);
                assert!((out_v - 4_194_303).abs() <= 4, "got {out_v}");
                AggregatableJimpeeApo::non_delegating_release(obj);
            }
        }
    }

    #[test]
    fn soundboard_resampler_adapts_48k_to_44k1_and_96k_without_alloc() {
        let tmp =
            std::env::temp_dir().join(format!("jimpee_apo_sb_resample_{}.bin", std::process::id()));
        let tmp_str = tmp.to_string_lossy().to_string();
        let prod = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open prod");
        let mut cons = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open cons");

        // Push 60 ms of +0.5 DC at 48 kHz
        let dc = vec![0.5_f32; SOUNDBOARD_LEAD_SAMPLES];
        prod.push_samples(&dc);

        let mut resampler = SoundboardResampler::default();
        let mut raw = vec![0.0_f32; 1024];
        let mut out_96k = vec![0.0_f32; 960];
        let n = resampler.pop_resampled(&mut cons, 96_000, &mut raw, &mut out_96k);
        assert_eq!(n, 960);
        assert!(out_96k[..900].iter().all(|&s| (s - 0.5).abs() < 1e-4));

        // 44.1 kHz
        prod.clear();
        prod.push_samples(&dc);
        let mut out_44k = vec![0.0_f32; 441];
        let n44 = resampler.pop_resampled(&mut cons, 44_100, &mut raw, &mut out_44k);
        assert_eq!(n44, 441);
        assert!(out_44k[..400].iter().all(|&s| (s - 0.5).abs() < 1e-4));

        drop(cons);
        drop(prod);
        let _ = std::fs::remove_file(&tmp);
    }

    fn sb_tmp_path(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!("jimpee_apo_{tag}_{}.bin", std::process::id()))
            .to_string_lossy()
            .to_string()
    }

    fn sine_clip(len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect()
    }

    /// Feeds one silent 10 ms mic buffer through `APOProcess` and appends what the app would record.
    unsafe fn process_silent_mic_block(obj: *mut AggregatableJimpeeApo, heard: &mut Vec<f32>) {
        let rt_iface =
            AggregatableJimpeeApo::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_rt));
        let mut buf = [0.0_f32; 480];
        let in_prop = APO_CONNECTION_PROPERTY {
            pBuffer: buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 480,
            u32BufferFlags: BUFFER_SILENT,
            u32Signature: 0,
        };
        let mut out_prop = in_prop;
        let ins = [&in_prop as *const _];
        let mut outs = [&mut out_prop as *mut _];
        rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
        heard.extend_from_slice(&buf);
    }

    /// Windows runs one APO instance per app recording the mic (JIMPEE's own meter, Discord, OBS...).
    /// Each of them must receive the complete clip, not share it with the others.
    #[test]
    fn every_app_recording_the_mic_hears_the_whole_soundboard_clip() {
        let _guard = TEST_DLL_LOCK.lock();
        let tmp = sb_tmp_path("sb_fanout");
        let prod = MappedSoundboardIpc::open_or_create_at(&tmp).expect("open prod");
        let clip = sine_clip(48_000);

        unsafe {
            let apos: Vec<_> = (0..2)
                .map(|_| {
                    let cfg = Some(bypass_mic_config());
                    let obj = make_locked_test_apo(48_000, 1, SampleFormat::Float32, 480, cfg);
                    (*obj).rt.lock().sb_ipc = MappedSoundboardIpc::open_or_create_at(&tmp);
                    obj
                })
                .collect();
            let mut heard = vec![Vec::new(); apos.len()];

            let mut blocks = clip.chunks(480);
            for block in blocks.by_ref().take(SOUNDBOARD_LEAD_SAMPLES / 480) {
                prod.push_samples(block);
            }
            for tick in 0..110 {
                // The order in which Windows serves the two streams is not fixed.
                for i in [tick % 2, (tick + 1) % 2] {
                    process_silent_mic_block(apos[i], &mut heard[i]);
                }
                if let Some(block) = blocks.next() {
                    prod.push_samples(block);
                }
            }

            for (i, h) in heard.iter().enumerate() {
                let wrong = clip
                    .iter()
                    .zip(h)
                    .filter(|(a, b)| (*a - *b).abs() > 1e-4)
                    .count();
                assert_eq!(wrong, 0, "app {i}: {wrong}/48000 samples lost or displaced");
            }
            for obj in apos {
                AggregatableJimpeeApo::non_delegating_release(obj);
            }
        }
        drop(prod);
        let _ = std::fs::remove_file(&tmp);
    }

    /// A mic running at 44.1 kHz must get a smooth clip: no sample dropped or zeroed between buffers.
    #[test]
    fn soundboard_stays_smooth_on_a_44k1_mic() {
        let tmp = sb_tmp_path("sb_44k1");
        let prod = MappedSoundboardIpc::open_or_create_at(&tmp).expect("open prod");
        let mut cons = MappedSoundboardIpc::open_or_create_at(&tmp).expect("open cons");
        let clip = sine_clip(96_000);

        let mut resampler = SoundboardResampler::default();
        let mut raw = vec![0.0_f32; calc_sb_raw_capacity(441, 44_100)];
        let mut heard = Vec::new();
        let mut blocks = clip.chunks(480);
        for block in blocks.by_ref().take(SOUNDBOARD_LEAD_SAMPLES / 480) {
            prod.push_samples(block);
        }
        for block in blocks {
            let mut out = [0.0_f32; 441];
            resampler.pop_resampled(&mut cons, 44_100, &mut raw, &mut out);
            heard.extend_from_slice(&out);
            prod.push_samples(block);
        }

        // A 440 Hz sine at 0.5 moves by at most 0.0314 per sample at 44.1 kHz.
        let jumps = heard
            .windows(2)
            .filter(|w| (w[1] - w[0]).abs() > 0.033)
            .count();
        assert_eq!(jumps, 0, "{jumps} clicks in {} samples", heard.len());

        drop(cons);
        drop(prod);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn write_utf16_fixed_always_nul_terminates_long_strings() {
        let mut dst = [0xFFFFu16; 256];
        let long_str = "A".repeat(400);
        write_utf16_fixed(&mut dst, &long_str);
        assert_eq!(dst[255], 0);
        assert_eq!(dst[0], 'A' as u16);
        assert_eq!(dst[254], 'A' as u16);
    }

    #[test]
    fn apo_process_unaligned_buffers_and_host_heartbeat_auto_unmute() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            let tmp =
                std::env::temp_dir().join(format!("jimpee_apo_hb_test_{}.bin", std::process::id()));
            let tmp_str = tmp.to_string_lossy().to_string();
            let host_ipc = MappedMicIpc::open_or_create_at(&tmp_str).expect("open host ipc");
            let apo_ipc = MappedMicIpc::open_or_create_at(&tmp_str).expect("open apo ipc");

            let bypass_cfg = bypass_mic_config();

            let frames = 480usize;
            let obj = make_locked_test_apo(
                48_000,
                1,
                SampleFormat::Float32,
                frames,
                Some(bypass_cfg.clone()),
            );
            (*obj).rt.lock().ipc = Some(apo_ipc);
            let rt_iface =
                AggregatableJimpeeApo::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_rt));

            // Intentionally misalign input & output by +1 byte to exercise unaligned codec path!
            let mut raw_in = vec![0u8; frames * 4 + 4];
            let mut raw_out = vec![0u8; frames * 4 + 4];
            for i in 0..frames {
                raw_in[1 + i * 4..1 + (i + 1) * 4].copy_from_slice(&0.5_f32.to_le_bytes());
            }
            let in_p = APO_CONNECTION_PROPERTY {
                pBuffer: raw_in.as_ptr().add(1) as usize,
                u32ValidFrameCount: frames as u32,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let mut out_p = APO_CONNECTION_PROPERTY {
                pBuffer: raw_out.as_mut_ptr().add(1) as usize,
                u32ValidFrameCount: 0,
                u32BufferFlags: BUFFER_SILENT,
                u32Signature: 0,
            };
            let ins = [&in_p as *const _];
            let mut outs = [&mut out_p as *mut _];

            // 1. Legacy mute (host_heartbeat == 0) stays muted across > 3s of frames
            host_ipc.write_mic_config(&bypass_cfg, 1.0, true);
            for _ in 0..320 {
                rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
            }
            assert_eq!(out_p.u32BufferFlags, BUFFER_SILENT);

            // 2. Host enables heartbeat, stays muted while alive, then auto-unmutes after >3s stale!
            host_ipc.pulse_host_heartbeat();
            rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
            assert_eq!(out_p.u32BufferFlags, BUFFER_SILENT);

            // Advance > 3s (310 * 10ms = 3.1s) with no further host heartbeat pulses
            for _ in 0..310 {
                rt_apo_process(rt_iface, 1, ins.as_ptr(), 1, outs.as_mut_ptr());
            }
            assert_eq!(out_p.u32BufferFlags, BUFFER_VALID);
            let out0 = f32::from_le_bytes(raw_out[1..5].try_into().unwrap());
            assert!(
                (out0 - 0.5).abs() < 1e-4,
                "unaligned output mismatch: {out0}"
            );

            // Drop APO (and its IPC handle) before deleting temp file
            AggregatableJimpeeApo::non_delegating_release(obj);
            drop(host_ipc);
            let _ = std::fs::remove_file(&tmp);
        }
    }

    #[test]
    fn apo_reset_preserves_active_config_and_clears_waveform() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            let mut custom_cfg = bypass_mic_config();
            custom_cfg.noise_gate.threshold_db = -31.5;
            let obj = make_locked_test_apo(48_000, 2, SampleFormat::Float32, 480, Some(custom_cfg));
            (*obj).rt.lock().waveform.fill(0.5);

            let apo_iface =
                AggregatableJimpeeApo::iface_ptr(obj, offset_of!(AggregatableJimpeeApo, vtbl_apo));
            assert_eq!(apo_reset(apo_iface), S_OK);

            {
                let rt = (*obj).rt.lock();
                assert!((rt.active_cfg.noise_gate.threshold_db - (-31.5)).abs() < 1e-6);
                assert!(rt.waveform.iter().all(|&s| s == 0.0));
                assert!(rt.chain.is_some());
            }

            AggregatableJimpeeApo::non_delegating_release(obj);
        }
    }
}
