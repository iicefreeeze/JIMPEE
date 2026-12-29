//! The last moments of Instant Replay, kept in memory or on disk.
//!
//! FFmpeg sends one fragmented MP4: a header, then a fragment (`moof` + `mdat`) about five times a
//! second. [`FragmentParser`] cuts that stream into its pieces, [`ReplayBuffer`] keeps the most
//! recent ones. The header followed by any run of fragments that begins with a key image is a valid
//! MP4 again, so saving a clip never re-encodes.

use audio_core::ReplayStorage;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Far above any real fragment: a bigger one means the stream is not what we think it is.
const MAX_BOX_BYTES: u64 = 64 * 1024 * 1024;

/// `sample_is_non_sync_sample` in the MP4 sample flags.
const NOT_A_KEY_IMAGE: u32 = 0x0001_0000;

#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    /// What a player needs before any fragment (`ftyp` + `moov`)
    Init(Vec<u8>),
    Fragment(Fragment),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fragment {
    /// Start of its images
    pub start_sec: f64,
    /// End of its longest track
    pub end_sec: f64,
    /// Whether it begins with an image that can be shown without the ones before
    pub keyframe: bool,
    pub bytes: Vec<u8>,
    clocks: Vec<TrackClock>,
}

/// Where a fragment stores the start time of one of its tracks.
#[derive(Debug, Clone, PartialEq)]
struct TrackClock {
    /// Position of the time in the fragment's bytes
    at: usize,
    /// 64-bit time instead of 32-bit
    wide: bool,
    start: u64,
    duration: u64,
    track: Track,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Track {
    id: u32,
    ticks_per_sec: u32,
    video: bool,
}

impl Fragment {
    fn new(bytes: Vec<u8>, keyframe: bool, clocks: Vec<TrackClock>) -> Self {
        let mut fragment = Self {
            start_sec: 0.0,
            end_sec: 0.0,
            keyframe,
            bytes,
            clocks,
        };
        fragment.read_times();
        fragment
    }

    fn read_times(&mut self) {
        let seconds = |ticks: u64, track: &Track| ticks as f64 / f64::from(track.ticks_per_sec);
        self.start_sec = self
            .clocks
            .iter()
            .find(|c| c.track.video)
            .or(self.clocks.first())
            .map_or(0.0, |c| seconds(c.start, &c.track));
        self.end_sec = self
            .clocks
            .iter()
            .map(|c| seconds(c.start + c.duration, &c.track))
            .fold(self.start_sec, f64::max);
    }

    /// Moves the fragment later in time, every track by the same amount.
    fn delay(&mut self, seconds: f64) {
        if seconds <= 0.0 {
            return;
        }
        for clock in &mut self.clocks {
            clock.start += (seconds * f64::from(clock.track.ticks_per_sec)).round() as u64;
            if clock.wide {
                self.bytes[clock.at..clock.at + 8].copy_from_slice(&clock.start.to_be_bytes());
            } else {
                let start = clock.start.min(u64::from(u32::MAX)) as u32;
                self.bytes[clock.at..clock.at + 4].copy_from_slice(&start.to_be_bytes());
            }
        }
        self.read_times();
    }
}

/// Cuts FFmpeg's output into its header and fragments, however the reads happen to fall.
#[derive(Default)]
pub struct FragmentParser {
    unread: Vec<u8>,
    header: Vec<u8>,
    tracks: Vec<Track>,
    moof: Option<Vec<u8>>,
}

impl FragmentParser {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<StreamItem>, String> {
        self.unread.extend_from_slice(bytes);
        let mut items = Vec::new();
        let mut done = 0;
        while let Some(len) = whole_box_len(&self.unread[done..])? {
            let whole = &self.unread[done..done + len];
            match &whole[4..8] {
                b"ftyp" => self.header = whole.to_vec(),
                b"moov" => {
                    self.tracks = read_tracks(whole)?;
                    let mut init = std::mem::take(&mut self.header);
                    init.extend_from_slice(whole);
                    items.push(StreamItem::Init(init));
                }
                b"moof" => self.moof = Some(whole.to_vec()),
                b"mdat" => {
                    let mut fragment = self.moof.take().ok_or("data without a description")?;
                    let (keyframe, clocks) = read_fragment(&fragment, &self.tracks)?;
                    fragment.reserve_exact(whole.len());
                    fragment.extend_from_slice(whole);
                    items.push(StreamItem::Fragment(Fragment::new(
                        fragment, keyframe, clocks,
                    )));
                }
                // The index FFmpeg adds when it stops, and optional extras
                _ => {}
            }
            done += len;
        }
        self.unread.drain(..done);
        Ok(items)
    }
}

/// Length of the box at the start of `bytes` once all of it is there.
fn whole_box_len(bytes: &[u8]) -> Result<Option<usize>, String> {
    if bytes.len() < 8 {
        return Ok(None);
    }
    if !bytes[4..8].iter().all(|b| b.is_ascii_graphic()) {
        return Err("not a video stream".into());
    }
    let short = u64::from(u32_at(bytes, 0)?);
    let len = if short == 1 {
        if bytes.len() < 16 {
            return Ok(None);
        }
        u64_at(bytes, 8)?
    } else {
        short
    };
    if !(8..=MAX_BOX_BYTES).contains(&len) {
        return Err(format!("unexpected box of {len} bytes"));
    }
    Ok((bytes.len() as u64 >= len).then_some(len as usize))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or_else(|| "box cut short".to_string())
}

fn u64_at(bytes: &[u8], at: usize) -> Result<u64, String> {
    Ok(u64::from(u32_at(bytes, at)?) << 32 | u64::from(u32_at(bytes, at + 4)?))
}

/// The boxes named `kind` directly inside a box: where each one's content begins, and the content.
fn children<'a>(parent: &'a [u8], kind: &[u8; 4]) -> Result<Vec<(usize, &'a [u8])>, String> {
    let mut found = Vec::new();
    let mut at = 8;
    while at < parent.len() {
        let len = whole_box_len(&parent[at..])?.ok_or("box cut short")?;
        if &parent[at + 4..at + 8] == kind {
            found.push((at, &parent[at..at + len]));
        }
        at += len;
    }
    Ok(found)
}

fn child<'a>(parent: &'a [u8], kind: &[u8; 4]) -> Result<(usize, &'a [u8]), String> {
    children(parent, kind)?
        .into_iter()
        .next()
        .ok_or_else(|| format!("no {} box", String::from_utf8_lossy(kind)))
}

fn read_tracks(moov: &[u8]) -> Result<Vec<Track>, String> {
    children(moov, b"trak")?
        .into_iter()
        .map(|(_, trak)| {
            // Version 1 boxes store two 64-bit dates before the value we want
            let after_dates = |b: &[u8]| if b.get(8) == Some(&1) { 28 } else { 20 };
            let (_, tkhd) = child(trak, b"tkhd")?;
            let (_, mdia) = child(trak, b"mdia")?;
            let (_, mdhd) = child(mdia, b"mdhd")?;
            let (_, hdlr) = child(mdia, b"hdlr")?;
            Ok(Track {
                id: u32_at(tkhd, after_dates(tkhd))?,
                ticks_per_sec: u32_at(mdhd, after_dates(mdhd))?.max(1),
                video: hdlr.get(16..20) == Some(b"vide"),
            })
        })
        .collect()
}

/// Whether the fragment begins with a key image, and the clock of each of its tracks.
fn read_fragment(moof: &[u8], tracks: &[Track]) -> Result<(bool, Vec<TrackClock>), String> {
    let mut keyframe = false;
    let mut clocks = Vec::new();
    for (traf_at, traf) in children(moof, b"traf")? {
        let (_, tfhd) = child(traf, b"tfhd")?;
        let id = u32_at(tfhd, 12)?;
        let track = *tracks
            .iter()
            .find(|t| t.id == id)
            .ok_or("fragment of an unknown track")?;
        let tfhd_flags = u32_at(tfhd, 8)? & 0x00FF_FFFF;
        let mut at = 16;
        let mut optional = |flag: u32, len: usize| {
            let here = at;
            let present = tfhd_flags & flag != 0;
            at += if present { len } else { 0 };
            present.then_some(here)
        };
        optional(0x1, 8);
        optional(0x2, 4);
        let default_duration = optional(0x8, 4);
        optional(0x10, 4);
        let default_flags = optional(0x20, 4);
        let read = |at: Option<usize>| at.map_or(Ok(0), |at| u32_at(tfhd, at));
        let default_duration = u64::from(read(default_duration)?);
        let default_flags = read(default_flags)?;

        let mut duration = 0u64;
        for (n, (_, trun)) in children(traf, b"trun")?.into_iter().enumerate() {
            let flags = u32_at(trun, 8)?;
            let samples = u32_at(trun, 12)? as usize;
            let mut at = 16 + if flags & 0x1 != 0 { 4 } else { 0 };
            let first_flags = (flags & 0x4 != 0).then_some(at);
            at += if flags & 0x4 != 0 { 4 } else { 0 };
            let field = |flag: u32| if flags & flag != 0 { 4 } else { 0 };
            let sample_len = field(0x100) + field(0x200) + field(0x400) + field(0x800);

            if n == 0 && track.video && samples > 0 {
                let sample_flags = match first_flags {
                    Some(at) => u32_at(trun, at)?,
                    None if flags & 0x400 != 0 => u32_at(trun, at + field(0x100) + field(0x200))?,
                    None => default_flags,
                };
                keyframe = sample_flags & NOT_A_KEY_IMAGE == 0;
            }
            if flags & 0x100 != 0 {
                for sample in 0..samples {
                    duration += u64::from(u32_at(trun, at + sample * sample_len)?);
                }
            } else {
                duration += default_duration * samples as u64;
            }
        }

        let (tfdt_at, tfdt) = child(traf, b"tfdt")?;
        let wide = tfdt.get(8) == Some(&1);
        clocks.push(TrackClock {
            at: traf_at + tfdt_at + 12,
            wide,
            start: if wide {
                u64_at(tfdt, 12)?
            } else {
                u64::from(u32_at(tfdt, 12)?)
            },
            duration,
            track,
        });
    }
    Ok((keyframe, clocks))
}

/// Everything from one key image to just before the next.
struct Group {
    /// The header its fragments need
    init: Arc<Vec<u8>>,
    start_sec: f64,
    bytes: u64,
    pieces: Pieces,
}

enum Pieces {
    Memory(Vec<Arc<Vec<u8>>>),
    Disk(DiskPart),
}

/// A file that disappears with its group.
struct DiskPart {
    path: PathBuf,
    file: Option<File>,
}

impl DiskPart {
    fn create(dir: &PathBuf) -> io::Result<Self> {
        // Never reused: Windows keeps a deleted name busy while a save still reads the file
        static NEXT: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(dir)?;
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("replay_{n:08}.part"));
        let file = Some(File::create(&path)?);
        Ok(Self { path, file })
    }
}

impl Drop for DiskPart {
    fn drop(&mut self) {
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

/// The last seconds of the capture, always beginning with a key image.
pub struct ReplayBuffer {
    storage: ReplayStorage,
    dir: PathBuf,
    keep_seconds: f64,
    max_bytes: u64,
    init: Arc<Vec<u8>>,
    groups: VecDeque<Group>,
    bytes: u64,
    /// Added to the times of the running FFmpeg, whose clock starts at zero
    offset_sec: f64,
    end_sec: f64,
}

impl ReplayBuffer {
    /// `dir` is only used, and only created, when the storage is the disk.
    pub fn new(storage: ReplayStorage, dir: PathBuf, keep_seconds: u32, max_bytes: u64) -> Self {
        Self {
            storage,
            dir,
            keep_seconds: f64::from(keep_seconds),
            max_bytes,
            init: Arc::default(),
            groups: VecDeque::new(),
            bytes: 0,
            offset_sec: 0.0,
            end_sec: 0.0,
        }
    }

    pub fn push(&mut self, item: StreamItem) -> Result<(), String> {
        match item {
            StreamItem::Init(init) => {
                // FFmpeg was restarted: carry on after what is held. With another header (the
                // screen changed size, say) it cannot be the same video, so a new part begins.
                self.offset_sec = self.end_sec;
                if init != *self.init {
                    self.init = Arc::new(init);
                }
            }
            StreamItem::Fragment(fragment) => self
                .push_fragment(fragment)
                .map_err(|e| format!("Cannot keep the replay in {}: {e}", self.dir.display()))?,
        }
        Ok(())
    }

    fn push_fragment(&mut self, mut fragment: Fragment) -> io::Result<()> {
        fragment.delay(self.offset_sec);
        if fragment.keyframe {
            let pieces = match self.storage {
                ReplayStorage::Memory => Pieces::Memory(Vec::new()),
                ReplayStorage::Disk => Pieces::Disk(DiskPart::create(&self.dir)?),
            };
            self.groups.push_back(Group {
                init: self.init.clone(),
                start_sec: fragment.start_sec,
                bytes: 0,
                pieces,
            });
        }
        let Some(group) = self.groups.back_mut() else {
            return Ok(()); // useless without the key image before it
        };
        let len = fragment.bytes.len() as u64;
        match &mut group.pieces {
            Pieces::Memory(pieces) => pieces.push(Arc::new(fragment.bytes)),
            Pieces::Disk(part) => {
                if let Some(file) = &mut part.file {
                    file.write_all(&fragment.bytes)?;
                }
            }
        }
        group.bytes += len;
        self.bytes += len;
        self.end_sec = self.end_sec.max(fragment.end_sec);

        let keep_from = self.end_sec - self.keep_seconds;
        while self.groups.get(1).is_some_and(|g| g.start_sec <= keep_from)
            || self.bytes > self.max_bytes
        {
            let Some(oldest) = self.groups.pop_front() else {
                break;
            };
            self.bytes -= oldest.bytes;
        }
        Ok(())
    }

    pub fn buffered_seconds(&self) -> f32 {
        self.groups
            .front()
            .map_or(0.0, |g| (self.end_sec - g.start_sec) as f32)
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Seconds captured since the buffer was last emptied, those already dropped included.
    pub fn captured_seconds(&self) -> f64 {
        self.end_sec
    }

    /// What would be saved now, untouched by whatever happens to the buffer next. Usually one
    /// video, oldest part first when the picture changed on the way; empty when nothing is held.
    pub fn snapshot(&self) -> Result<Vec<ReplaySnapshot>, String> {
        let mut parts: Vec<ReplaySnapshot> = Vec::new();
        for group in &self.groups {
            let same_video = parts
                .last()
                .is_some_and(|part| Arc::ptr_eq(&part.init, &group.init));
            if !same_video {
                if let Some(previous) = parts.last_mut() {
                    previous.end_sec = group.start_sec;
                }
                parts.push(ReplaySnapshot {
                    init: group.init.clone(),
                    pieces: Vec::new(),
                    start_sec: group.start_sec,
                    end_sec: self.end_sec,
                    buffer_end_sec: self.end_sec,
                });
            }
            let Some(part) = parts.last_mut() else {
                continue;
            };
            match &group.pieces {
                Pieces::Memory(held) => part
                    .pieces
                    .extend(held.iter().cloned().map(SnapshotPiece::Memory)),
                Pieces::Disk(on_disk) => {
                    let file = File::open(&on_disk.path)
                        .map_err(|e| format!("Cannot read {}: {e}", on_disk.path.display()))?;
                    part.pieces.push(SnapshotPiece::Disk(file, group.bytes));
                }
            }
        }
        Ok(parts)
    }

    pub fn clear(&mut self) {
        let had_files = self.storage == ReplayStorage::Disk && !self.groups.is_empty();
        self.groups.clear();
        if had_files {
            let _ = fs::remove_dir(&self.dir);
        }
        self.init = Arc::default();
        self.bytes = 0;
        self.offset_sec = 0.0;
        self.end_sec = 0.0;
    }
}

impl Drop for ReplayBuffer {
    fn drop(&mut self) {
        self.clear();
    }
}

enum SnapshotPiece {
    Memory(Arc<Vec<u8>>),
    /// A file that may still grow, and how much of it counts
    Disk(File, u64),
}

/// A complete fragmented MP4, ready to be written out.
pub struct ReplaySnapshot {
    init: Arc<Vec<u8>>,
    pieces: Vec<SnapshotPiece>,
    start_sec: f64,
    end_sec: f64,
    buffer_end_sec: f64,
}

impl ReplaySnapshot {
    pub fn duration_sec(&self) -> f32 {
        (self.end_sec - self.start_sec) as f32
    }

    /// How long before the end of the buffer this part ends.
    pub fn age_sec(&self) -> f32 {
        (self.buffer_end_sec - self.end_sec) as f32
    }

    pub fn write_to(&mut self, out: &mut dyn Write) -> io::Result<()> {
        out.write_all(&self.init)?;
        for piece in &mut self.pieces {
            match piece {
                SnapshotPiece::Memory(bytes) => out.write_all(bytes)?,
                SnapshotPiece::Disk(file, len) => {
                    file.seek(SeekFrom::Start(0))?;
                    if io::copy(&mut file.take(*len), out)? < *len {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// 12 s of real FFmpeg output: 160x90 H.264 with a key image every 2 s, three AAC tracks.
    const STREAM: &[u8] = include_bytes!("../tests/fixtures/replay_12s.mp4");
    const NO_CAP: u64 = u64::MAX;

    fn parse(bytes: &[u8], read_size: usize) -> Vec<StreamItem> {
        let mut parser = FragmentParser::default();
        bytes
            .chunks(read_size)
            .flat_map(|chunk| parser.push(chunk).expect("valid stream"))
            .collect()
    }

    fn feed(buffer: &mut ReplayBuffer, items: Vec<StreamItem>) {
        for item in items {
            buffer.push(item).expect("buffer accepts the stream");
        }
    }

    fn saved_bytes(buffer: &ReplayBuffer) -> Vec<u8> {
        let mut out = Vec::new();
        let mut parts = buffer.snapshot().expect("snapshot");
        assert_eq!(parts.len(), 1);
        parts[0].write_to(&mut out).expect("snapshot is readable");
        out
    }

    fn fragments(items: &[StreamItem]) -> Vec<&Fragment> {
        items
            .iter()
            .filter_map(|item| match item {
                StreamItem::Fragment(f) => Some(f),
                StreamItem::Init(_) => None,
            })
            .collect()
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jimpee_buffer_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn files_in(dir: &Path) -> usize {
        fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
    }

    const BOTH: [ReplayStorage; 2] = [ReplayStorage::Memory, ReplayStorage::Disk];

    #[test]
    fn parser_gives_the_same_items_whatever_the_read_size() {
        let whole = parse(STREAM, STREAM.len());
        assert!(matches!(whole[0], StreamItem::Init(_)));
        let frags = fragments(&whole);
        assert_eq!(frags.len(), 61);
        assert_eq!(frags.iter().filter(|f| f.keyframe).count(), 6);
        assert!(frags[0].keyframe && frags[0].start_sec == 0.0);
        assert!((frags[60].end_sec - 12.0).abs() < 0.1);
        // Nothing lost: everything but FFmpeg's closing index
        let kept: usize = whole
            .iter()
            .map(|item| match item {
                StreamItem::Init(b) => b.len(),
                StreamItem::Fragment(f) => f.bytes.len(),
            })
            .sum();
        let index = u32::from_be_bytes(STREAM[STREAM.len() - 4..].try_into().unwrap()) as usize;
        assert_eq!(kept + index, STREAM.len());

        for read_size in [1, 7, 65_536] {
            assert!(parse(STREAM, read_size) == whole, "reads of {read_size}");
        }
    }

    #[test]
    fn parser_refuses_a_corrupt_stream() {
        let refused = |bytes: &[u8]| FragmentParser::default().push(bytes).is_err();
        assert!(refused(b"ffmpeg version 7.1 Copyright"));
        assert!(refused(&[0, 0, 0, 2, b'm', b'o', b'o', b'f']));
        // A box announcing 2 GB
        assert!(refused(&[0x80, 0, 0, 0, b'm', b'd', b'a', b't']));
        // Fragments without the header that describes them
        let StreamItem::Init(init) = &parse(STREAM, STREAM.len())[0] else {
            panic!("stream starts with its header");
        };
        assert!(refused(&STREAM[init.len()..]));
        // A header cut short but announced as complete
        let mut cut = STREAM.to_vec();
        let moof = init.len();
        cut[moof..moof + 4].copy_from_slice(&40u32.to_be_bytes());
        assert!(refused(&cut));
    }

    #[test]
    fn buffer_keeps_the_last_seconds_and_starts_on_a_key_image() {
        for storage in BOTH {
            let dir = scratch_dir("keeps");
            let mut buffer = ReplayBuffer::new(storage, dir.clone(), 4, NO_CAP);
            assert!(buffer.snapshot().unwrap().is_empty());
            feed(&mut buffer, parse(STREAM, 65_536));
            let held = buffer.buffered_seconds();
            assert!((4.0..=6.1).contains(&held), "{storage:?} holds {held} s");

            let duration = buffer.snapshot().unwrap()[0].duration_sec();
            assert_eq!(duration, held);
            let saved = parse(&saved_bytes(&buffer), 65_536);
            let frags = fragments(&saved);
            assert!(frags[0].keyframe);
            assert!((frags[0].start_sec - 8.0).abs() < 0.01);
            let all = parse(STREAM, 65_536);
            assert!(*fragments(&all).last().unwrap() == *frags.last().unwrap());
            drop(buffer);
            assert_eq!(files_in(&dir), 0);
        }
    }

    #[test]
    fn memory_mode_never_touches_the_disk() {
        let dir = scratch_dir("memory");
        let mut buffer = ReplayBuffer::new(ReplayStorage::Memory, dir.clone(), 4, NO_CAP);
        feed(&mut buffer, parse(STREAM, 65_536));
        saved_bytes(&buffer);
        assert!(!dir.exists());
    }

    #[test]
    fn disk_mode_deletes_what_leaves_and_everything_on_clear() {
        let dir = scratch_dir("disk");
        let mut buffer = ReplayBuffer::new(ReplayStorage::Disk, dir.clone(), 4, NO_CAP);
        let mut most = 0;
        for item in parse(STREAM, 65_536) {
            buffer.push(item).unwrap();
            most = most.max(files_in(&dir));
        }
        assert_eq!(files_in(&dir), 2);
        assert!(most <= 4, "{most} files at once");
        // Read back: Windows lists a file as empty until the program writing it closes it
        let on_disk: usize = fs::read_dir(&dir)
            .unwrap()
            .map(|f| fs::read(f.unwrap().path()).unwrap().len())
            .sum();
        assert_eq!(on_disk as u64, buffer.bytes());

        buffer.clear();
        assert_eq!(files_in(&dir), 0);
        assert_eq!(buffer.buffered_seconds(), 0.0);
        assert!(buffer.snapshot().unwrap().is_empty());
    }

    #[test]
    fn disk_mode_reports_a_refused_folder() {
        let not_a_folder = scratch_dir("refused");
        fs::write(&not_a_folder, b"in the way").unwrap();
        let mut buffer = ReplayBuffer::new(ReplayStorage::Disk, not_a_folder.clone(), 4, NO_CAP);
        let error = parse(STREAM, 65_536)
            .into_iter()
            .find_map(|item| buffer.push(item).err())
            .expect("the folder is refused");
        assert!(error.contains(&*not_a_folder.to_string_lossy()), "{error}");
        assert!(buffer.snapshot().unwrap().is_empty());
        let _ = fs::remove_file(not_a_folder);
    }

    #[test]
    fn memory_stays_capped_without_key_images() {
        let mut items = parse(STREAM, 65_536);
        for item in items.iter_mut().skip(2) {
            if let StreamItem::Fragment(f) = item {
                f.keyframe = false;
            }
        }
        let cap = 60_000;
        let mut buffer = ReplayBuffer::new(ReplayStorage::Memory, PathBuf::from("unused"), 60, cap);
        for item in items {
            buffer.push(item).unwrap();
            assert!(buffer.bytes() <= cap, "{} bytes held", buffer.bytes());
        }
        // Nothing usable is left, and that is said rather than saved as a broken file
        assert!(buffer.snapshot().unwrap().is_empty());

        // The next key image starts it again
        feed(&mut buffer, parse(STREAM, 65_536));
        assert!(buffer.bytes() <= cap);
        assert!(buffer.buffered_seconds() >= 2.0);
        assert!(fragments(&parse(&saved_bytes(&buffer), 65_536))[0].keyframe);
    }

    #[test]
    fn same_stream_restarting_keeps_what_was_there() {
        for storage in BOTH {
            let dir = scratch_dir("restart");
            let mut buffer = ReplayBuffer::new(storage, dir, 20, NO_CAP);
            feed(&mut buffer, parse(STREAM, 65_536));
            feed(&mut buffer, parse(STREAM, 65_536));
            let held = buffer.buffered_seconds();
            assert!((20.0..=22.1).contains(&held), "{storage:?} holds {held} s");
            let saved = parse(&saved_bytes(&buffer), 65_536);
            let frags = fragments(&saved);
            assert_eq!(frags[0].start_sec, 4.0);
            for pair in frags.windows(2) {
                let step = pair[1].start_sec - pair[0].start_sec;
                assert!(step > 0.0 && step < 0.5, "{storage:?} step of {step} s");
            }
        }
    }

    #[test]
    fn a_different_stream_becomes_a_part_of_its_own() {
        for storage in BOTH {
            let dir = scratch_dir("parts");
            let mut buffer = ReplayBuffer::new(storage, dir, 15, NO_CAP);
            feed(&mut buffer, parse(STREAM, 65_536));
            let mut other = parse(STREAM, 65_536);
            if let StreamItem::Init(init) = &mut other[0] {
                *init.last_mut().unwrap() ^= 1;
            }
            let other_init = other[0].clone();
            feed(&mut buffer, other.clone());
            feed(&mut buffer, other[..12].to_vec());

            // 12 s, then 12 s and 2 s of the other: 11 s ago is in the second part
            let mut parts = buffer.snapshot().unwrap();
            assert_eq!(parts.len(), 2, "{storage:?}");
            let ages: Vec<f32> = parts.iter().map(|p| p.age_sec().round()).collect();
            assert_eq!(ages, [14.0, 0.0]);
            let held: f32 = parts.iter().map(|p| p.duration_sec()).sum();
            assert!((held - buffer.buffered_seconds()).abs() < 0.2);
            assert!((15.0..=17.2).contains(&held), "{storage:?} holds {held} s");

            let mut newest = Vec::new();
            parts[1].write_to(&mut newest).unwrap();
            let newest = parse(&newest, 65_536);
            assert!(newest[0] == other_init);
            assert_eq!(fragments(&newest).len(), 61 + 11);
        }
    }

    #[test]
    fn snapshot_is_not_disturbed_by_later_pushes() {
        for storage in BOTH {
            let dir = scratch_dir("undisturbed");
            let mut buffer = ReplayBuffer::new(storage, dir, 4, NO_CAP);
            let items = parse(STREAM, 65_536);
            // In the middle of a group, so the last file still grows
            let half = items.len() / 2 + 4;
            feed(&mut buffer, items[..half].to_vec());
            let expected = saved_bytes(&buffer);
            let mut snapshot = buffer.snapshot().unwrap().remove(0);
            feed(&mut buffer, items[half..].to_vec());
            buffer.clear();
            let mut out = Vec::new();
            snapshot.write_to(&mut out).unwrap();
            assert!(out == expected, "{storage:?} snapshot changed");
        }
    }
}
