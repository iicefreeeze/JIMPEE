//! Cross-session (User Session 1 <-> audiodg.exe Session 0 LOCAL SERVICE) zero-copy shared memory IPC.
//!
//! Uses a 4 KB file-backed memory map at `C:\ProgramData\JIMPEE\mic_dsp_ipc.bin` so non-admin
//! `jimpee.exe` and `LOCAL SERVICE` `audiodg.exe` share the exact same physical RAM pages without
//! requiring `SeCreateGlobalPrivilege` or any per-frame syscalls.

use audio_dsp::{MicDspConfig, MicTelemetry};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const IPC_MAGIC: u32 = 0x4A49_4D50; // "JIMP"
pub const IPC_VERSION: u32 = 1;
pub const IPC_FILE_PATH: &str = r"C:\ProgramData\JIMPEE\mic_dsp_ipc.bin";
pub const JSON_BUF_CAP: usize = 3072;

/// Fixed-layout shared memory block (<= 4096 bytes) shared between `jimpee.exe` and `jimpee_apo.dll`.
#[repr(C)]
pub struct SharedMicIpc {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    /// Seqlock counter: odd while writer is updating `json_bytes`, even when stable.
    pub config_seq: AtomicU32,
    pub mic_muted: AtomicU32,
    pub mic_volume_bits: AtomicU32,
    pub json_len: AtomicU32,

    /// Written by `jimpee_apo.dll` inside `APOProcess`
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

    pub json_bytes: [u8; JSON_BUF_CAP],
}

pub const SHARED_IPC_SIZE: usize = std::mem::size_of::<SharedMicIpc>();

#[derive(Debug, Clone)]
pub struct ApoLiveTelemetry {
    pub heartbeat: u64,
    pub sample_rate: u32,
    pub channels: u32,
    pub telemetry: MicTelemetry,
    pub waveform: Vec<f32>,
}

/// Safe RAII handle to the mapped `SharedMicIpc` memory block.
pub struct MappedMicIpc {
    #[cfg(windows)]
    file_handle: windows::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    mapping_handle: windows::Win32::Foundation::HANDLE,
    ptr: *mut SharedMicIpc,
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
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, OPEN_ALWAYS,
            };
            use windows::Win32::System::Memory::{
                CreateFileMappingW, MapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE,
            };

            let path = PathBuf::from(file_path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }

            let wide: Vec<u16> = file_path
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();

            unsafe {
                let file_handle = CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
                .ok()?;

                let map_size = SHARED_IPC_SIZE.max(4096) as u32;
                let mapping_handle = match CreateFileMappingW(
                    file_handle,
                    None,
                    PAGE_READWRITE,
                    0,
                    map_size,
                    PCWSTR::null(),
                ) {
                    Ok(h) => h,
                    Err(_) => {
                        let _ = CloseHandle(file_handle);
                        return None;
                    }
                };

                let view = MapViewOfFile(mapping_handle, FILE_MAP_ALL_ACCESS, 0, 0, map_size as usize);
                if view.Value.is_null() {
                    let _ = CloseHandle(mapping_handle);
                    let _ = CloseHandle(file_handle);
                    return None;
                }

                let ptr = view.Value as *mut SharedMicIpc;
                let shm = &*ptr;
                if shm.magic.load(Ordering::Acquire) != IPC_MAGIC
                    || shm.version.load(Ordering::Acquire) != IPC_VERSION
                {
                    shm.magic.store(IPC_MAGIC, Ordering::Release);
                    shm.version.store(IPC_VERSION, Ordering::Release);
                    shm.mic_volume_bits.store(1.0_f32.to_bits(), Ordering::Release);
                    shm.mic_muted.store(0, Ordering::Release);
                }

                Some(Self {
                    file_handle,
                    mapping_handle,
                    ptr,
                })
            }
        }
    }

    #[inline]
    fn inner(&self) -> &SharedMicIpc {
        unsafe { &*self.ptr }
    }

    /// Called by `jimpee.exe` whenever Mic DSP settings, volume, or mute change.
    pub fn write_mic_config(&self, cfg: &MicDspConfig, volume: f32, muted: bool) {
        let shm = self.inner();
        shm.mic_volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        shm.mic_muted.store(if muted { 1 } else { 0 }, Ordering::Relaxed);

        if let Ok(bytes) = serde_json::to_vec(cfg) {
            if bytes.len() <= JSON_BUF_CAP {
                // Begin seqlock write (bump to odd)
                let cur = shm.config_seq.load(Ordering::Relaxed);
                let odd = if cur % 2 == 0 { cur.wrapping_add(1) } else { cur };
                shm.config_seq.store(odd, Ordering::Release);
                std::sync::atomic::fence(Ordering::SeqCst);

                unsafe {
                    let dst = (*self.ptr).json_bytes.as_mut_ptr();
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                }
                shm.json_len.store(bytes.len() as u32, Ordering::Release);

                // Finish seqlock write (bump to even)
                shm.config_seq.store(odd.wrapping_add(1), Ordering::Release);
            }
        }
    }

    /// Called by `jimpee_apo.dll` inside `APOProcess` to check if config changed.
    /// Zero-cost single atomic load when unchanged!
    pub fn poll_mic_config(&self, last_seq: &mut u32) -> Option<MicDspConfig> {
        let shm = self.inner();
        let seq1 = shm.config_seq.load(Ordering::Acquire);
        if seq1 == 0 || seq1 == *last_seq || (seq1 & 1) == 1 {
            return None;
        }
        let len = (shm.json_len.load(Ordering::Acquire) as usize).min(JSON_BUF_CAP);
        if len == 0 {
            return None;
        }
        let mut local = [0u8; JSON_BUF_CAP];
        unsafe {
            let src = (*self.ptr).json_bytes.as_ptr();
            std::ptr::copy_nonoverlapping(src, local.as_mut_ptr(), len);
        }
        std::sync::atomic::fence(Ordering::Acquire);
        let seq2 = shm.config_seq.load(Ordering::Acquire);
        if seq1 != seq2 {
            // Writer was mid-update; try again next 10ms block
            return None;
        }
        *last_seq = seq2;
        serde_json::from_slice::<MicDspConfig>(&local[..len]).ok()
    }

    #[inline]
    pub fn read_gain_and_mute(&self) -> (f32, bool) {
        let shm = self.inner();
        let vol = f32::from_bits(shm.mic_volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let muted = shm.mic_muted.load(Ordering::Relaxed) != 0;
        (vol, muted)
    }

    /// Called by `jimpee_apo.dll` after processing a frame block.
    pub fn write_apo_telemetry(
        &self,
        sample_rate: u32,
        channels: u32,
        telemetry: MicTelemetry,
        waveform_32: &[f32; 32],
    ) {
        let shm = self.inner();
        shm.apo_sample_rate.store(sample_rate, Ordering::Relaxed);
        shm.apo_channels.store(channels, Ordering::Relaxed);
        shm.peak_bits.store(telemetry.peak.to_bits(), Ordering::Relaxed);
        shm.rms_bits.store(telemetry.rms.to_bits(), Ordering::Relaxed);
        shm.vad_bits
            .store(telemetry.vad_probability.to_bits(), Ordering::Relaxed);
        shm.gate_open
            .store(if telemetry.gate_open { 1 } else { 0 }, Ordering::Relaxed);
        shm.eff_gate_db_bits
            .store(telemetry.effective_gate_threshold_db.to_bits(), Ordering::Relaxed);
        shm.comp_gr_bits
            .store(telemetry.compressor_gr_db.to_bits(), Ordering::Relaxed);
        for (i, &w) in waveform_32.iter().enumerate() {
            shm.waveform_bits[i].store(w.to_bits(), Ordering::Relaxed);
        }
        shm.apo_heartbeat.fetch_add(1, Ordering::Release);
    }

    /// Called by `jimpee.exe` to read live APO heartbeat & telemetry.
    pub fn read_apo_telemetry(&self) -> ApoLiveTelemetry {
        let shm = self.inner();
        let waveform = (0..32)
            .map(|i| f32::from_bits(shm.waveform_bits[i].load(Ordering::Relaxed)))
            .collect();
        ApoLiveTelemetry {
            heartbeat: shm.apo_heartbeat.load(Ordering::Acquire),
            sample_rate: shm.apo_sample_rate.load(Ordering::Relaxed),
            channels: shm.apo_channels.load(Ordering::Relaxed),
            telemetry: MicTelemetry {
                peak: f32::from_bits(shm.peak_bits.load(Ordering::Relaxed)),
                rms: f32::from_bits(shm.rms_bits.load(Ordering::Relaxed)),
                vad_probability: f32::from_bits(shm.vad_bits.load(Ordering::Relaxed)),
                gate_open: shm.gate_open.load(Ordering::Relaxed) != 0,
                effective_gate_threshold_db: f32::from_bits(
                    shm.eff_gate_db_bits.load(Ordering::Relaxed),
                ),
                compressor_gr_db: f32::from_bits(shm.comp_gr_bits.load(Ordering::Relaxed)),
            },
            waveform,
        }
    }
}

impl Drop for MappedMicIpc {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Memory::{UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr as *mut _,
            });
            let _ = CloseHandle(self.mapping_handle);
            let _ = CloseHandle(self.file_handle);
        }
    }
}

// ============================================================================
// Cross-session Lock-Free Soundboard Audio Ring Buffer (jimpee.exe -> jimpee_apo.dll)
// ============================================================================

pub const SOUNDBOARD_IPC_MAGIC: u32 = 0x4A4D_5342; // "JMSB"
pub const SOUNDBOARD_IPC_VERSION: u32 = 1;
pub const SOUNDBOARD_IPC_PATH: &str = r"C:\ProgramData\JIMPEE\soundboard_ipc.bin";
pub const SOUNDBOARD_RING_CAP: usize = 16_384; // ~341 ms @ 48 kHz mono (power of 2)
const SOUNDBOARD_RING_MASK: usize = SOUNDBOARD_RING_CAP - 1;

/// Fixed-layout lock-free SPSC mono 48 kHz ring buffer shared between `jimpee.exe` and `jimpee_apo.dll`.
/// Mixed POST-AI-NC & POST-GATE inside `jimpee_apo.dll` so soundboard clips stay 100% crisp.
#[repr(C)]
pub struct SharedSoundboardIpc {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub sample_rate: AtomicU32,
    pub active_flag: AtomicU32,
    pub write_pos: AtomicU64,
    pub read_pos: AtomicU64,
    /// Monotonic counter incremented when APO consumes soundboard frames (lets UI verify APO has soundboard support).
    pub apo_sb_ready: AtomicU32,
    pub _reserved: AtomicU32,
    pub samples: [AtomicU32; SOUNDBOARD_RING_CAP],
}

pub const SHARED_SOUNDBOARD_IPC_SIZE: usize = std::mem::size_of::<SharedSoundboardIpc>();

pub struct MappedSoundboardIpc {
    #[cfg(windows)]
    file_handle: windows::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    mapping_handle: windows::Win32::Foundation::HANDLE,
    ptr: *mut SharedSoundboardIpc,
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
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, OPEN_ALWAYS,
            };
            use windows::Win32::System::Memory::{
                CreateFileMappingW, MapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE,
            };

            let path = PathBuf::from(file_path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }

            let wide: Vec<u16> = file_path
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();

            unsafe {
                let file_handle = CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
                .ok()?;

                let map_size = SHARED_SOUNDBOARD_IPC_SIZE as u32;
                let mapping_handle = match CreateFileMappingW(
                    file_handle,
                    None,
                    PAGE_READWRITE,
                    0,
                    map_size,
                    PCWSTR::null(),
                ) {
                    Ok(h) => h,
                    Err(_) => {
                        let _ = CloseHandle(file_handle);
                        return None;
                    }
                };

                let view =
                    MapViewOfFile(mapping_handle, FILE_MAP_ALL_ACCESS, 0, 0, map_size as usize);
                if view.Value.is_null() {
                    let _ = CloseHandle(mapping_handle);
                    let _ = CloseHandle(file_handle);
                    return None;
                }

                let ptr = view.Value as *mut SharedSoundboardIpc;
                let shm = &*ptr;
                if shm.magic.load(Ordering::Acquire) != SOUNDBOARD_IPC_MAGIC
                    || shm.version.load(Ordering::Acquire) != SOUNDBOARD_IPC_VERSION
                {
                    shm.sample_rate.store(48_000, Ordering::Relaxed);
                    shm.active_flag.store(0, Ordering::Relaxed);
                    shm.write_pos.store(0, Ordering::Relaxed);
                    shm.read_pos.store(0, Ordering::Relaxed);
                    shm.apo_sb_ready.store(0, Ordering::Relaxed);
                    shm.version.store(SOUNDBOARD_IPC_VERSION, Ordering::Release);
                    shm.magic.store(SOUNDBOARD_IPC_MAGIC, Ordering::Release);
                }

                Some(Self {
                    file_handle,
                    mapping_handle,
                    ptr,
                })
            }
        }
    }

    #[inline]
    fn inner(&self) -> &SharedSoundboardIpc {
        unsafe { &*self.ptr }
    }

    /// Producer (`jimpee.exe`): pushes mono 48 kHz f32 samples into the ring buffer.
    /// Returns number of samples written.
    pub fn push_samples(&self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let shm = self.inner();
        let w = shm.write_pos.load(Ordering::Relaxed);
        let r = shm.read_pos.load(Ordering::Acquire);
        let used = w.saturating_sub(r) as usize;
        // Keep latency tight: never buffer more than ~120 ms (5760 samples)
        let max_buf = 5_760usize.min(SOUNDBOARD_RING_CAP);
        let free = max_buf.saturating_sub(used);
        let to_write = samples.len().min(free);
        if to_write == 0 {
            return 0;
        }
        for (i, &s) in samples[..to_write].iter().enumerate() {
            let idx = (w as usize + i) & SOUNDBOARD_RING_MASK;
            shm.samples[idx].store(s.clamp(-1.0, 1.0).to_bits(), Ordering::Relaxed);
        }
        shm.write_pos
            .store(w.wrapping_add(to_write as u64), Ordering::Release);
        shm.active_flag.store(1, Ordering::Release);
        to_write
    }

    /// Producer (`jimpee.exe`): immediately flushes/stops buffered soundboard audio.
    pub fn clear(&self) {
        let shm = self.inner();
        shm.active_flag.store(0, Ordering::Release);
        let w = shm.write_pos.load(Ordering::Acquire);
        shm.read_pos.store(w, Ordering::Release);
    }

    /// Producer (`jimpee.exe`): returns true if the running `jimpee_apo.dll` supports soundboard injection.
    pub fn is_apo_soundboard_ready(&self) -> bool {
        self.inner().apo_sb_ready.load(Ordering::Acquire) != 0
    }

    /// Consumer (`jimpee_apo.dll` inside `APOProcess`): marks soundboard support ready and pops up to `dst.len()` samples.
    /// Returns the number of non-silent soundboard samples read (0 when idle).
    #[inline]
    pub fn pop_samples(&self, dst: &mut [f32]) -> usize {
        let shm = self.inner();
        if shm.apo_sb_ready.load(Ordering::Relaxed) == 0 {
            shm.apo_sb_ready.store(1, Ordering::Release);
        }
        if shm.active_flag.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let r = shm.read_pos.load(Ordering::Relaxed);
        let w = shm.write_pos.load(Ordering::Acquire);
        let mut avail = w.saturating_sub(r) as usize;
        if avail == 0 {
            return 0;
        }
        // If backlog drifted too far ahead, catch up cleanly to keep latency < 40 ms
        let mut cur_r = r;
        if avail > 3_840 {
            let skip = avail - 1_920;
            cur_r = cur_r.wrapping_add(skip as u64);
            avail -= skip;
        }
        let n = dst.len().min(avail);
        for (i, slot) in dst[..n].iter_mut().enumerate() {
            let idx = (cur_r as usize + i) & SOUNDBOARD_RING_MASK;
            *slot = f32::from_bits(shm.samples[idx].load(Ordering::Relaxed));
        }
        for slot in &mut dst[n..] {
            *slot = 0.0;
        }
        shm.read_pos
            .store(cur_r.wrapping_add(n as u64), Ordering::Release);
        n
    }
}

impl Drop for MappedSoundboardIpc {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Memory::{UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr as *mut _,
            });
            let _ = CloseHandle(self.mapping_handle);
            let _ = CloseHandle(self.file_handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_mic_ipc_layout_and_offsets_match_installer() {
        assert!(SHARED_IPC_SIZE <= 4096, "SharedMicIpc exceeds 4KB page");
        assert_eq!(std::mem::offset_of!(SharedMicIpc, magic), 0);
        assert_eq!(std::mem::offset_of!(SharedMicIpc, config_seq), 8);
        assert_eq!(std::mem::offset_of!(SharedMicIpc, apo_heartbeat), 24);
        assert_eq!(std::mem::offset_of!(SharedMicIpc, apo_sample_rate), 32);
        assert_eq!(std::mem::offset_of!(SharedMicIpc, apo_channels), 36);
    }

    #[cfg(windows)]
    #[test]
    fn seqlock_config_and_telemetry_roundtrip_on_temp_file() {
        let tmp = std::env::temp_dir().join(format!("jimpee_ipc_test_{}.bin", std::process::id()));
        let tmp_str = tmp.to_string_lossy().to_string();

        let writer = MappedMicIpc::open_or_create_at(&tmp_str).expect("open writer map");
        let reader = MappedMicIpc::open_or_create_at(&tmp_str).expect("open reader map");

        let mut cfg = MicDspConfig::default();
        cfg.ai_noise_cancel.strength = 0.92;
        cfg.noise_gate.threshold_db = -38.5;
        writer.write_mic_config(&cfg, 0.75, true);

        let (vol, muted) = reader.read_gain_and_mute();
        assert!((vol - 0.75).abs() < 1e-5);
        assert!(muted);

        let mut seq = 0u32;
        let polled = reader.poll_mic_config(&mut seq).expect("first poll should return Some");
        assert!((polled.ai_noise_cancel.strength - 0.92).abs() < 1e-5);
        assert!((polled.noise_gate.threshold_db - (-38.5)).abs() < 1e-5);
        assert!(reader.poll_mic_config(&mut seq).is_none(), "second poll without change must be None");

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

        drop(reader);
        drop(writer);
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(windows)]
    #[test]
    fn soundboard_ring_buffer_streams_and_clears_cleanly() {
        let tmp = std::env::temp_dir().join(format!("jimpee_sb_test_{}.bin", std::process::id()));
        let tmp_str = tmp.to_string_lossy().to_string();

        let prod = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open producer");
        let cons = MappedSoundboardIpc::open_or_create_at(&tmp_str).expect("open consumer");
        assert!(!prod.is_apo_soundboard_ready());

        let input: Vec<f32> = (0..480).map(|i| ((i as f32) / 480.0) * 0.5).collect();
        assert_eq!(prod.push_samples(&input), 480);

        let mut out = vec![0.0_f32; 480];
        let popped = cons.pop_samples(&mut out);
        assert_eq!(popped, 480);
        assert!(prod.is_apo_soundboard_ready());
        for (a, b) in input.iter().zip(out.iter()) {
            assert!((a - b).abs() < 1e-6);
        }

        // Push then clear -> consumer should read 0
        assert_eq!(prod.push_samples(&input), 480);
        prod.clear();
        assert_eq!(cons.pop_samples(&mut out), 0);

        drop(cons);
        drop(prod);
        let _ = std::fs::remove_file(&tmp);
    }
}
