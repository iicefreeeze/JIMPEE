//! JIMPEE Native Windows 11 Microphone Audio Processing Object (`jimpee_apo.dll`).
//!
//! Full COM-aggregatable System Effects APO (sAPO) running directly inside Windows' `audiodg.exe`
//! with ZERO virtual audio cables. Supports 32-bit IEEE Float, 32-bit/24-in-32 PCM (Focusrite),
//! 24-bit packed PCM, and 16-bit PCM, with proper `S_FALSE` format negotiation.

#![cfg(windows)]

use audio_dsp::{MicDspChain, MicTelemetry, DEFAULT_SAMPLE_RATE};
use audio_ipc::{MappedMicIpc, MappedSoundboardIpc};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::core::{implement, Error, IUnknown, IUnknown_Vtbl, Interface, Result, GUID, HRESULT};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, HANDLE,
    S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Apo::{
    IAudioMediaType, IAudioProcessingObject, IAudioProcessingObjectConfiguration,
    IAudioProcessingObjectConfiguration_Vtbl, IAudioProcessingObjectRT,
    IAudioProcessingObjectRT_Vtbl, IAudioProcessingObject_Vtbl, IAudioSystemEffects,
    IAudioSystemEffects2, IAudioSystemEffects2_Vtbl, IAudioSystemEffects_Vtbl,
    APOERR_ALREADY_UNLOCKED, APOERR_FORMAT_NOT_SUPPORTED, APO_CONNECTION_DESCRIPTOR,
    APO_CONNECTION_PROPERTY, APO_FLAG, APO_FLAG_BITSPERSAMPLE_MUST_MATCH,
    APO_FLAG_FRAMESPERSECOND_MUST_MATCH, APO_FLAG_INPLACE, APO_FLAG_SAMPLESPERFRAME_MUST_MATCH,
    APO_REG_PROPERTIES, BUFFER_SILENT, BUFFER_VALID, UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::System::Com::{CoTaskMemAlloc, IClassFactory, IClassFactory_Impl};

/// Unique COM CLSID for JIMPEE Mic AI DSP APO: `{7E3A8B14-5C2D-4F9A-9E11-4A8F2D6B3C01}`
pub const CLSID_JIMPEE_MIC_APO: GUID = GUID::from_u128(0x7E3A_8B14_5C2D_4F9A_9E11_4A8F_2D6B_3C01);

const KSDATAFORMAT_SUBTYPE_PCM: GUID =
    GUID::from_u128(0x0000_0001_0000_0010_8000_00AA_0038_9B71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x0000_0003_0000_0010_8000_00AA_0038_9B71);

/// Standard `AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION` (`{6f64adbf-8211-11e2-8c70-2c27d7f001fa}`)
const AUDIO_EFFECT_TYPE_NOISE_SUPPRESSION: GUID =
    GUID::from_u128(0x6F64_ADBF_8211_11E2_8C70_2C27_D7F0_01FA);

static DLL_REF_COUNT: AtomicU32 = AtomicU32::new(0);
static LOGGED_FIRST_PROCESS: AtomicU32 = AtomicU32::new(0);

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

fn detect_sample_format(uncomp: &UNCOMPRESSEDAUDIOFORMAT) -> Option<SampleFormat> {
    if !(1..=8).contains(&uncomp.dwSamplesPerFrame) {
        return None;
    }
    if uncomp.fFramesPerSecond < 8_000.0 || uncomp.fFramesPerSecond > 192_000.0 {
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

unsafe fn raw_query_interface(ptr: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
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

struct RtState {
    sample_rate: u32,
    channels: u32,
    sample_fmt: SampleFormat,
    chain: MicDspChain,
    ipc: Option<MappedMicIpc>,
    sb_ipc: Option<MappedSoundboardIpc>,
    last_config_seq: u32,
    mono_scratch: Vec<f32>,
    sb_scratch: Vec<f32>,
    waveform: [f32; 32],
}

impl Default for RtState {
    fn default() -> Self {
        Self {
            sample_rate: DEFAULT_SAMPLE_RATE as u32,
            channels: 2,
            sample_fmt: SampleFormat::Float32,
            chain: MicDspChain::new(DEFAULT_SAMPLE_RATE),
            ipc: MappedMicIpc::open_or_create(),
            sb_ipc: MappedSoundboardIpc::open_or_create(),
            last_config_seq: 0,
            mono_scratch: Vec::with_capacity(2048),
            sb_scratch: vec![0.0; 2048],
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
    is_locked: AtomicBool,
}

impl AggregatableJimpeeApo {
    fn new(outer_unknown: *mut c_void) -> Box<Self> {
        DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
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
            rt: Mutex::new(RtState::default()),
            input_channels: AtomicU32::new(2),
            is_locked: AtomicBool::new(false),
        })
    }

    #[inline]
    unsafe fn non_delegating_add_ref(obj: *mut Self) -> u32 {
        (*obj).ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    #[inline]
    unsafe fn non_delegating_release(obj: *mut Self) -> u32 {
        let prev = (*obj).ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            drop(Box::from_raw(obj));
            0
        } else {
            prev - 1
        }
    }

    #[inline]
    unsafe fn delegating_add_ref(obj: *mut Self) -> u32 {
        let outer = (*obj).outer_unknown;
        if !outer.is_null() {
            raw_add_ref(outer)
        } else {
            Self::non_delegating_add_ref(obj)
        }
    }

    #[inline]
    unsafe fn delegating_release(obj: *mut Self) -> u32 {
        let outer = (*obj).outer_unknown;
        if !outer.is_null() {
            raw_release(outer)
        } else {
            Self::non_delegating_release(obj)
        }
    }

    #[inline]
    unsafe fn delegating_qi(obj: *mut Self, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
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
        if riid.is_null() || ppv.is_null() {
            return E_POINTER;
        }
        *ppv = std::ptr::null_mut();
        let iid = *riid;

        if iid == IUnknown::IID {
            *ppv = (&mut (*obj).vtbl_non_delegating) as *mut _ as *mut c_void;
            Self::non_delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioProcessingObject::IID {
            *ppv = (&mut (*obj).vtbl_apo) as *mut _ as *mut c_void;
            Self::delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioProcessingObjectRT::IID {
            *ppv = (&mut (*obj).vtbl_rt) as *mut _ as *mut c_void;
            Self::delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioProcessingObjectConfiguration::IID {
            *ppv = (&mut (*obj).vtbl_cfg) as *mut _ as *mut c_void;
            Self::delegating_add_ref(obj);
            return S_OK;
        }
        if iid == IAudioSystemEffects::IID || iid == IAudioSystemEffects2::IID {
            *ppv = (&mut (*obj).vtbl_sysfx2) as *mut _ as *mut c_void;
            Self::delegating_add_ref(obj);
            return S_OK;
        }

        E_NOINTERFACE
    }
}

impl Drop for AggregatableJimpeeApo {
    fn drop(&mut self) {
        DLL_REF_COUNT.fetch_sub(1, Ordering::Relaxed);
    }
}

// ============================================================================
// Pointer recovery helpers from interface slot pointer -> *mut AggregatableJimpeeApo
// ============================================================================

#[inline]
unsafe fn from_apo(this: *mut c_void) -> *mut AggregatableJimpeeApo {
    (this as *mut u8).sub(offset_of!(AggregatableJimpeeApo, vtbl_apo)) as *mut AggregatableJimpeeApo
}

#[inline]
unsafe fn from_rt(this: *mut c_void) -> *mut AggregatableJimpeeApo {
    (this as *mut u8).sub(offset_of!(AggregatableJimpeeApo, vtbl_rt)) as *mut AggregatableJimpeeApo
}

#[inline]
unsafe fn from_cfg(this: *mut c_void) -> *mut AggregatableJimpeeApo {
    (this as *mut u8).sub(offset_of!(AggregatableJimpeeApo, vtbl_cfg)) as *mut AggregatableJimpeeApo
}

#[inline]
unsafe fn from_sysfx2(this: *mut c_void) -> *mut AggregatableJimpeeApo {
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
    AggregatableJimpeeApo::non_delegating_qi(this as *mut AggregatableJimpeeApo, riid, ppv)
}

unsafe extern "system" fn nd_add_ref(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::non_delegating_add_ref(this as *mut AggregatableJimpeeApo)
}

unsafe extern "system" fn nd_release(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::non_delegating_release(this as *mut AggregatableJimpeeApo)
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
    AggregatableJimpeeApo::delegating_qi(from_apo(this), riid, ppv)
}

unsafe extern "system" fn apo_add_ref(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_add_ref(from_apo(this))
}

unsafe extern "system" fn apo_release(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_release(from_apo(this))
}

unsafe extern "system" fn apo_reset(this: *mut c_void) -> HRESULT {
    let obj = &*from_apo(this);
    let mut rt = obj.rt.lock();
    let sr = rt.sample_rate as f32;
    rt.chain = MicDspChain::new(sr);
    rt.last_config_seq = 0;
    S_OK
}

unsafe extern "system" fn apo_get_latency(this: *mut c_void, ptime: *mut i64) -> HRESULT {
    if ptime.is_null() {
        return E_POINTER;
    }
    let obj = &*from_apo(this);
    if !obj.is_locked.load(Ordering::Acquire) {
        return APOERR_ALREADY_UNLOCKED;
    }
    // 10 ms (100,000 * 100ns) for RNNoise 480-sample @ 48 kHz processing frame
    *ptime = 100_000;
    S_OK
}

unsafe extern "system" fn apo_get_reg_props(
    _this: *mut c_void,
    ppregprops: *mut *mut APO_REG_PROPERTIES,
) -> HRESULT {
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
}

unsafe extern "system" fn apo_initialize(
    _this: *mut c_void,
    cbdatasize: u32,
    pbydata: *const u8,
) -> HRESULT {
    if pbydata.is_null() && cbdatasize != 0 {
        return E_INVALIDARG;
    }
    if !pbydata.is_null() && cbdatasize == 0 {
        return E_POINTER;
    }
    trace_apo(&format!("Initialize(cbdatasize={cbdatasize})"));
    S_OK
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
            match opp_uncomp {
                None => {
                    raw_add_ref(p_requested);
                    *pp_supported = p_requested;
                    return S_OK;
                }
                Some(opp) if formats_match(&req, &opp) => {
                    raw_add_ref(p_requested);
                    *pp_supported = p_requested;
                    return S_OK;
                }
                Some(_) if opp_sf.is_some() => {
                    // Input & output differ (e.g. Focusrite 24-bit PCM vs Windows Float32 mix):
                    // ask audiodg.exe to insert its built-in lossless converter via S_FALSE!
                    raw_add_ref(p_opposite);
                    *pp_supported = p_opposite;
                    trace_apo(&format!("{tag}: returning S_FALSE -> prefer opposite format"));
                    return S_FALSE;
                }
                Some(_) => {
                    raw_add_ref(p_requested);
                    *pp_supported = p_requested;
                    return S_OK;
                }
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
    negotiate_format("IsInputFormatSupported", p_opposite, p_requested, pp_supported)
}

unsafe extern "system" fn apo_is_output_format_supported(
    _this: *mut c_void,
    p_opposite: *mut c_void,
    p_requested: *mut c_void,
    pp_supported: *mut *mut c_void,
) -> HRESULT {
    negotiate_format("IsOutputFormatSupported", p_opposite, p_requested, pp_supported)
}

unsafe extern "system" fn apo_get_input_channel_count(
    this: *mut c_void,
    pu32_channel_count: *mut u32,
) -> HRESULT {
    if pu32_channel_count.is_null() {
        return E_POINTER;
    }
    let obj = &*from_apo(this);
    *pu32_channel_count = obj.input_channels.load(Ordering::Relaxed);
    S_OK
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
    AggregatableJimpeeApo::delegating_qi(from_cfg(this), riid, ppv)
}

unsafe extern "system" fn cfg_add_ref(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_add_ref(from_cfg(this))
}

unsafe extern "system" fn cfg_release(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_release(from_cfg(this))
}

unsafe extern "system" fn cfg_lock_for_process(
    this: *mut c_void,
    u32_num_input_connections: u32,
    pp_input_connections: *const *const APO_CONNECTION_DESCRIPTOR,
    u32_num_output_connections: u32,
    pp_output_connections: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    if u32_num_input_connections != 1
        || u32_num_output_connections != 1
        || pp_input_connections.is_null()
        || pp_output_connections.is_null()
    {
        return E_INVALIDARG;
    }

    let in_desc = *pp_input_connections;
    if in_desc.is_null() {
        return E_POINTER;
    }

    let mut sample_rate = DEFAULT_SAMPLE_RATE as u32;
    let mut channels = 2u32;
    let mut sample_fmt = SampleFormat::Float32;

    if let Some(fmt) = (*in_desc).pFormat.as_ref() {
        let mut uncomp = UNCOMPRESSEDAUDIOFORMAT::default();
        if fmt.GetUncompressedAudioFormat(&mut uncomp).is_ok() {
            sample_rate = (uncomp.fFramesPerSecond.round() as u32).clamp(8_000, 192_000);
            channels = uncomp.dwSamplesPerFrame.clamp(1, 8);
            if let Some(sf) = detect_sample_format(&uncomp) {
                sample_fmt = sf;
            }
        } else {
            let wfx = fmt.GetAudioFormat();
            if !wfx.is_null() {
                sample_rate = (*wfx).nSamplesPerSec.clamp(8_000, 192_000);
                channels = ((*wfx).nChannels as u32).clamp(1, 8);
            }
        }
    }

    let obj = &*from_cfg(this);
    obj.input_channels.store(channels, Ordering::Relaxed);

    let mut rt_guard = obj.rt.lock();
    let rt = &mut *rt_guard;
    rt.sample_rate = sample_rate;
    rt.channels = channels;
    rt.sample_fmt = sample_fmt;
    rt.chain = MicDspChain::new(sample_rate as f32);
    rt.last_config_seq = 0;
    if rt.ipc.is_none() {
        rt.ipc = MappedMicIpc::open_or_create();
    }
    if rt.sb_ipc.is_none() {
        rt.sb_ipc = MappedSoundboardIpc::open_or_create();
    }
    if let Some(ipc) = &rt.ipc {
        if let Some(cfg) = ipc.poll_mic_config(&mut rt.last_config_seq) {
            rt.chain.update_config(&cfg);
        }
    }
    obj.is_locked.store(true, Ordering::Release);

    trace_apo(&format!(
        "LockForProcess(sr={sample_rate}, ch={channels}, fmt={sample_fmt:?}, ipc_ok={})",
        rt.ipc.is_some()
    ));

    S_OK
}

unsafe extern "system" fn cfg_unlock_for_process(this: *mut c_void) -> HRESULT {
    let obj = &*from_cfg(this);
    obj.is_locked.store(false, Ordering::Release);
    S_OK
}

static VTBL_CFG: IAudioProcessingObjectConfiguration_Vtbl = IAudioProcessingObjectConfiguration_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: cfg_qi,
        AddRef: cfg_add_ref,
        Release: cfg_release,
    },
    LockForProcess: cfg_lock_for_process,
    UnlockForProcess: cfg_unlock_for_process,
};

// ============================================================================
// IAudioProcessingObjectRT vtable (real-time audio thread inside audiodg.exe)
// ============================================================================

unsafe extern "system" fn rt_qi(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    AggregatableJimpeeApo::delegating_qi(from_rt(this), riid, ppv)
}

unsafe extern "system" fn rt_add_ref(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_add_ref(from_rt(this))
}

unsafe extern "system" fn rt_release(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_release(from_rt(this))
}

unsafe extern "system" fn rt_apo_process(
    this: *mut c_void,
    u32_num_input_connections: u32,
    pp_input_connections: *const *const APO_CONNECTION_PROPERTY,
    u32_num_output_connections: u32,
    pp_output_connections: *mut *mut APO_CONNECTION_PROPERTY,
) {
    if u32_num_input_connections < 1
        || u32_num_output_connections < 1
        || pp_input_connections.is_null()
        || pp_output_connections.is_null()
    {
        return;
    }

    if LOGGED_FIRST_PROCESS.swap(1, Ordering::Relaxed) == 0 {
        trace_apo("APOProcess FIRST CALL!");
    }

    let obj = &*from_rt(this);
    let Some(mut rt_guard) = obj.rt.try_lock() else {
        return;
    };
    let rt = &mut *rt_guard;

    let in_ptr = *pp_input_connections;
    let out_ptr = *pp_output_connections;
    if in_ptr.is_null() || out_ptr.is_null() {
        return;
    }
    let in_conn = &*in_ptr;
    let out_conn = &mut *out_ptr;

    let frames = in_conn.u32ValidFrameCount as usize;
    let channels = rt.channels.max(1) as usize;
    let sample_fmt = rt.sample_fmt;
    out_conn.u32ValidFrameCount = in_conn.u32ValidFrameCount;

    if frames == 0 || in_conn.pBuffer == 0 || out_conn.pBuffer == 0 {
        out_conn.u32BufferFlags = BUFFER_SILENT;
        return;
    }

    // Refresh Mic DSP config & gain/mute from shared memory
    let mut gain = 1.0_f32;
    let mut muted = false;
    if let Some(ipc) = &rt.ipc {
        let mut seq = rt.last_config_seq;
        if let Some(new_cfg) = ipc.poll_mic_config(&mut seq) {
            rt.last_config_seq = seq;
            rt.chain.update_config(&new_cfg);
        }
        (gain, muted) = ipc.read_gain_and_mute();
    }

    let bytes_per_sample = match sample_fmt {
        SampleFormat::Float32 | SampleFormat::Pcm32 => 4usize,
        SampleFormat::Pcm24Packed => 3usize,
        SampleFormat::Pcm16 => 2usize,
    };
    let total_bytes = frames * channels * bytes_per_sample;

    // Prepare mono f32 scratch buffers
    let cap = rt.mono_scratch.capacity();
    if cap < frames {
        rt.mono_scratch.reserve(frames - cap);
    }
    rt.mono_scratch.clear();
    if rt.sb_scratch.len() < frames {
        rt.sb_scratch.resize(frames, 0.0);
    }

    // Pop any active Soundboard frames (mixed POST-AI-NC & POST-GATE so music/SFX are never degraded by RNNoise)
    let sb_read = if let Some(sb) = &rt.sb_ipc {
        sb.pop_samples(&mut rt.sb_scratch[..frames])
    } else {
        0
    };

    let telemetry = if in_conn.u32BufferFlags == BUFFER_SILENT || muted {
        rt.mono_scratch.resize(frames, 0.0);
        MicTelemetry::default()
    } else {
        // Decode input buffer to mono f32 (summing L + R on stereo Focusrite interfaces)
        match sample_fmt {
            SampleFormat::Float32 => {
                let src =
                    std::slice::from_raw_parts(in_conn.pBuffer as *const f32, frames * channels);
                if channels == 1 {
                    rt.mono_scratch.extend_from_slice(src);
                } else {
                    for fr in src.chunks_exact(channels) {
                        rt.mono_scratch.push((fr[0] + fr[1]).clamp(-1.0, 1.0));
                    }
                }
            }
            SampleFormat::Pcm32 => {
                let src =
                    std::slice::from_raw_parts(in_conn.pBuffer as *const i32, frames * channels);
                const INV_I32: f32 = 1.0 / 2_147_483_648.0;
                for fr in src.chunks_exact(channels) {
                    let m = if channels == 1 {
                        fr[0] as f32 * INV_I32
                    } else {
                        ((fr[0] as f32 + fr[1] as f32) * INV_I32).clamp(-1.0, 1.0)
                    };
                    rt.mono_scratch.push(m);
                }
            }
            SampleFormat::Pcm24Packed => {
                let src = std::slice::from_raw_parts(in_conn.pBuffer as *const u8, total_bytes);
                const INV_I24: f32 = 1.0 / 8_388_608.0;
                let read_s24 = |b: &[u8]| -> f32 {
                    let v = ((b[2] as i8 as i32) << 16) | ((b[1] as i32) << 8) | (b[0] as i32);
                    v as f32 * INV_I24
                };
                for fr in src.chunks_exact(channels * 3) {
                    let m = if channels == 1 {
                        read_s24(&fr[0..3])
                    } else {
                        (read_s24(&fr[0..3]) + read_s24(&fr[3..6])).clamp(-1.0, 1.0)
                    };
                    rt.mono_scratch.push(m);
                }
            }
            SampleFormat::Pcm16 => {
                let src =
                    std::slice::from_raw_parts(in_conn.pBuffer as *const i16, frames * channels);
                const INV_I16: f32 = 1.0 / 32768.0;
                for fr in src.chunks_exact(channels) {
                    let m = if channels == 1 {
                        fr[0] as f32 * INV_I16
                    } else {
                        ((fr[0] as f32 + fr[1] as f32) * INV_I16).clamp(-1.0, 1.0)
                    };
                    rt.mono_scratch.push(m);
                }
            }
        }

        // Run full Mic DSP Chain (80 Hz HPF -> RNNoise AI NC -> Gate -> EQ -> De-Esser -> Comp -> Limiter)
        let tel = rt.chain.process_mono(&mut rt.mono_scratch[..frames]);
        for s in &mut rt.mono_scratch[..frames] {
            *s *= gain;
        }
        tel
    };

    // Mix Soundboard cleanly POST-AI-NC / POST-GATE with soft ceiling to prevent digital clipping
    if sb_read > 0 {
        for i in 0..sb_read {
            rt.mono_scratch[i] = (rt.mono_scratch[i] + rt.sb_scratch[i]).clamp(-0.98, 0.98);
        }
    }

    // Track peak so closed-gate silent buffers (with no soundboard playing) emit BUFFER_SILENT to Discord
    let mut peak = 0.0_f32;
    for &s in &rt.mono_scratch[..frames] {
        peak = peak.max(s.abs());
    }

    if peak < 1e-6 {
        std::ptr::write_bytes(out_conn.pBuffer as *mut u8, 0, total_bytes);
        out_conn.u32BufferFlags = BUFFER_SILENT;
    } else {
        match sample_fmt {
            SampleFormat::Float32 => {
                let dst = std::slice::from_raw_parts_mut(
                    out_conn.pBuffer as *mut f32,
                    frames * channels,
                );
                for (i, fr) in dst.chunks_exact_mut(channels).enumerate() {
                    let s = rt.mono_scratch[i].clamp(-1.0, 1.0);
                    fr.fill(s);
                }
            }
            SampleFormat::Pcm32 => {
                let dst = std::slice::from_raw_parts_mut(
                    out_conn.pBuffer as *mut i32,
                    frames * channels,
                );
                for (i, fr) in dst.chunks_exact_mut(channels).enumerate() {
                    let s = (rt.mono_scratch[i].clamp(-1.0, 1.0) * 2_147_483_520.0) as i32;
                    fr.fill(s);
                }
            }
            SampleFormat::Pcm24Packed => {
                let dst = std::slice::from_raw_parts_mut(out_conn.pBuffer as *mut u8, total_bytes);
                for (i, fr) in dst.chunks_exact_mut(channels * 3).enumerate() {
                    let v = (rt.mono_scratch[i].clamp(-1.0, 1.0) * 8_388_607.0) as i32;
                    let b0 = (v & 0xFF) as u8;
                    let b1 = ((v >> 8) & 0xFF) as u8;
                    let b2 = ((v >> 16) & 0xFF) as u8;
                    for c in 0..channels {
                        fr[c * 3] = b0;
                        fr[c * 3 + 1] = b1;
                        fr[c * 3 + 2] = b2;
                    }
                }
            }
            SampleFormat::Pcm16 => {
                let dst = std::slice::from_raw_parts_mut(
                    out_conn.pBuffer as *mut i16,
                    frames * channels,
                );
                for (i, fr) in dst.chunks_exact_mut(channels).enumerate() {
                    let s = (rt.mono_scratch[i].clamp(-1.0, 1.0) * 32767.0) as i16;
                    fr.fill(s);
                }
            }
        }
        out_conn.u32BufferFlags = BUFFER_VALID;
    }

    // Update 32-sample live waveform & atomic telemetry for JIMPEE UI
    let stride = (frames / 32).max(1);
    for i in 0..32 {
        let sample = rt.mono_scratch[(i * stride).min(frames - 1)];
        rt.waveform[i] = rt.waveform[i] * 0.45 + sample * 0.55;
    }
    if let Some(ipc) = &rt.ipc {
        let sr = rt.sample_rate;
        let ch = rt.channels;
        let wave = rt.waveform;
        ipc.write_apo_telemetry(sr, ch, telemetry, &wave);
    }
}

unsafe extern "system" fn rt_calc_input_frames(
    _this: *mut c_void,
    u32_output_frame_count: u32,
) -> u32 {
    u32_output_frame_count
}

unsafe extern "system" fn rt_calc_output_frames(
    _this: *mut c_void,
    u32_input_frame_count: u32,
) -> u32 {
    u32_input_frame_count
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
    AggregatableJimpeeApo::delegating_qi(from_sysfx2(this), riid, ppv)
}

unsafe extern "system" fn sysfx2_add_ref(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_add_ref(from_sysfx2(this))
}

unsafe extern "system" fn sysfx2_release(this: *mut c_void) -> u32 {
    AggregatableJimpeeApo::delegating_release(from_sysfx2(this))
}

unsafe extern "system" fn sysfx2_get_effects_list(
    _this: *mut c_void,
    ppeffectsids: *mut *mut GUID,
    pceffects: *mut u32,
    _event: HANDLE,
) -> HRESULT {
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
            let outer_raw = punkouter.map(|u| u.as_raw()).unwrap_or(std::ptr::null_mut());
            trace_apo(&format!(
                "IClassFactory::CreateInstance(outer={}, riid={:?})",
                !outer_raw.is_null(),
                *riid
            ));

            // COM aggregation spec: when aggregating, caller MUST request IID_IUnknown
            if !outer_raw.is_null() && *riid != IUnknown::IID {
                trace_apo("IClassFactory::CreateInstance -> E_NOINTERFACE (non-IUnknown with outer)");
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
            DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
        } else {
            DLL_REF_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

fn write_utf16_fixed(dst: &mut [u16; 256], s: &str) {
    for (slot, ch) in dst
        .iter_mut()
        .zip(s.encode_utf16().chain(std::iter::once(0)))
    {
        *slot = ch;
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    trace_apo(&format!("DllGetClassObject(clsid={:?}, riid={:?})", *rclsid, *riid));
    if *rclsid != CLSID_JIMPEE_MIC_APO {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = JimpeeApoFactory.into();
    factory.query(riid, ppv)
}

#[no_mangle]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    if DLL_REF_COUNT.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn com_aggregation_and_standalone_work() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            let mut factory_raw: *mut c_void = std::ptr::null_mut();
            let hr = DllGetClassObject(&CLSID_JIMPEE_MIC_APO, &IClassFactory::IID, &mut factory_raw);
            assert_eq!(hr, S_OK);
            let factory: IClassFactory = Interface::from_raw(factory_raw);

            // 1. Standalone creation
            let apo: IAudioProcessingObject = factory.CreateInstance(None).expect("standalone APO");
            let reg_ptr = apo.GetRegistrationProperties().expect("reg props");
            assert_eq!((*reg_ptr).clsid, CLSID_JIMPEE_MIC_APO);
            assert_eq!((*reg_ptr).u32NumAPOInterfaces, 1);
            CoTaskMemFree(Some(reg_ptr as *const c_void));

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
            let inner_unk: IUnknown = factory.CreateInstance(outer_unk).expect("aggregated IUnknown");
            mock_outer.inner = inner_unk.as_raw();

            // Outer delegates QI for IAudioProcessingObject -> inner, whose AddRef delegates back to outer!
            let mut apo_via_agg: *mut c_void = std::ptr::null_mut();
            let qi_hr = raw_query_interface(outer_ptr, &IAudioProcessingObject::IID, &mut apo_via_agg);
            assert_eq!(qi_hr, S_OK);
            assert!(!apo_via_agg.is_null());
            assert_eq!(mock_outer.refs.load(Ordering::Relaxed), 2);

            // Releasing the aggregated interface decrements outer's refcount (not inner's)
            raw_release(apo_via_agg);
            assert_eq!(mock_outer.refs.load(Ordering::Relaxed), 1);

            drop(inner_unk);
            drop(factory);
            assert_eq!(DllCanUnloadNow(), S_OK);
        }
    }

    #[test]
    fn apo_process_handles_silence_and_stereo_float32_in_place() {
        let _guard = TEST_DLL_LOCK.lock();
        unsafe {
            let obj = Box::into_raw(AggregatableJimpeeApo::new(std::ptr::null_mut()));
            {
                let mut rt = (*obj).rt.lock();
                rt.ipc = None; // Don't touch live mic_dsp_ipc.bin during unit test
                rt.sb_ipc = None; // Don't touch live soundboard_ipc.bin during unit test
                rt.sample_rate = 48_000;
                rt.channels = 2;
                rt.sample_fmt = SampleFormat::Float32;
                let mut cfg = audio_dsp::MicDspConfig::default();
                cfg.noise_gate.enabled = true;
                cfg.noise_gate.auto_threshold = false;
                cfg.noise_gate.threshold_db = -30.0;
                rt.chain.update_config(&cfg);
            }
            (*obj).is_locked.store(true, Ordering::Release);

            let rt_iface = (&mut (*obj).vtbl_rt) as *mut _ as *mut c_void;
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

            // 2. Active voice on Left channel (Focusrite Input 1) must be summed to both L & R and stay finite
            for b in 0..8 {
                for i in 0..frames as usize {
                    let t = (b * frames as usize + i) as f32 / 48_000.0;
                    buf[i * 2] = 0.4 * (2.0 * std::f32::consts::PI * 300.0 * t).sin();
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
            // Left and Right output should now carry the processed mono voice identically
            for fr in buf.chunks_exact(2) {
                assert!((fr[0] - fr[1]).abs() < 1e-6);
            }

            AggregatableJimpeeApo::non_delegating_release(obj);
        }
    }
}
