//! Meeting notes on this PC (the Meeting notes add-on): the recording and
//! the handing over. The page and its moments are `poni_core::notes`. The
//! Mac app runs this file too, with its own two sources
//! (`mac/services/capture.rs`: the microphone, and the Mac's own sound
//! through a Core Audio tap); everything else here is the same.
//!
//! The recording takes the default microphone and the default playback
//! device's own sound (WASAPI loopback: whatever the PC plays, so the voices
//! of a call in Meet, Zoom or Teams, with no bot joining it), each in shared
//! mode as `services/mic.rs` opens them, mixed onto one 16 kHz mono track
//! (`poni_core::notes::Mixer`) and written as five-minute WAV parts in
//! `%LOCALAPPDATA%\Poni\notes\<meeting>\`. One source missing is fine (no
//! microphone, or nothing to play through); both missing is an error. When
//! Windows' default device changes mid-meeting (a headset plugged in), the
//! recording moves to the new one.
//!
//! Its thread, `poni-notes`, exists only while recording, waking every 40 ms
//! (a 500 ms device buffer leaves room for a late wake-up). After Stop, a
//! second thread, `poni-notes-send`, exists only while local Whisper and the
//! signed-in Codex CLI work: it caches the transcript beside the audio, saves
//! Markdown in `Documents\Meeting Notes` and deletes the audio after a
//! successful report. The old in-process-server path remains only for the
//! self-test, where `Job::api` is explicitly supplied; production jobs use
//! the local transcription and report path.

use crate::events::{AppEvent, EventSink};
#[cfg(target_os = "macos")]
use crate::services::capture::Source;
use crate::services::http::{Client, Method, MtaGuard};
use crate::services::mic::MicError;
#[cfg(windows)]
use crate::services::mic::{self, Device};
use poni_core::datetime::LocalDateTime;
#[cfg(windows)]
use poni_core::ielts::peak;
use poni_core::ielts::WavWriter;
use poni_core::notes::{self, CaptureIssue, Lang, Mixer, Problem, Reply, Saved, View, PART_SECS, RATE};
use poni_core::notes_live::{self, Heard};
use poni_core::oyenza;
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows::Win32::Media::Audio::{eCapture, eConsole, eRender, EDataFlow, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT};
#[cfg(windows)]
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
#[cfg(windows)]
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub(crate) const USER_AGENT: &str = concat!("OyenzaStudio/", env!("CARGO_PKG_VERSION"), " (+https://github.com/lucacadalora/oyenza-studio)");
/// How long `start` waits for the devices to open.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the recording checks whether Windows' default devices changed.
const DEVICE_CHECK: Duration = Duration::from_secs(2);
/// How often the recording empties its sources (a 500 ms device buffer, or
/// the Mac's queues, leave room for a late wake-up).
const POLL: Duration = Duration::from_millis(40);
const PART_SAMPLES: u64 = PART_SECS as u64 * RATE as u64;
/// The level meters: the loudest sample of the last ~100 ms, eased down.
#[cfg(windows)]
const METER_FALL: f32 = 0.82;
const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// A five-minute part (9.6 MB) on a slow uplink.
const PART_TIMEOUT: Duration = Duration::from_secs(180);
/// Tries for each call before the meeting counts as not sent.
const TRIES: u32 = 3;
const TRANSCRIPT_FILE: &str = "transcript.json";
const CODEX_MODEL: &str = "gpt-5.6-luna";
const WHISPER_TIMEOUT: Duration = Duration::from_secs(45 * 60);
const CODEX_TIMEOUT: Duration = Duration::from_secs(20 * 60);

struct Shared {
    stop: AtomicBool,
    mic_muted: AtomicBool,
    pc_muted: AtomicBool,
    /// Live words' way in, while they are on (`services/notes_live.rs`).
    live: std::sync::Mutex<Option<crate::services::notes_live::Feed>>,
    /// f32 bits: 0..1.
    mic: AtomicU32,
    pc: AtomicU32,
}

/// A meeting's audio, once stopped.
#[derive(Clone, Debug)]
pub struct Take {
    pub dir: PathBuf,
    pub parts: Vec<PathBuf>,
    pub secs: f64,
}

/// A recording in progress.
pub struct Recording {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Result<Take, CaptureIssue>>>,
}

impl Recording {
    /// Start recording into a new folder under `root` (the meeting's local
    /// start written beside its parts, for [`kept`]): the recording, and
    /// whether the microphone and the PC's sound each opened.
    pub fn start(root: &Path, started: &LocalDateTime, sink: &EventSink) -> Result<(Recording, bool, bool), CaptureIssue> {
        let dir = root.join(format!("meeting-{}", crate::clock::unix_now()));
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(dir.join(STARTED), fmt_started(started))).map_err(|e| {
            crate::pwarn!("notes: no folder for the recording ({e})");
            CaptureIssue::Failed
        })?;
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            mic_muted: AtomicBool::new(false),
            pc_muted: AtomicBool::new(false),
            live: Default::default(),
            mic: AtomicU32::new(0),
            pc: AtomicU32::new(0),
        });
        let (ready_tx, ready_rx) = mpsc::channel();
        let (worker, folder, sink) = (shared.clone(), dir.clone(), sink.clone());
        let thread = std::thread::Builder::new()
            .name("poni-notes".into())
            .spawn(move || capture(&folder, &worker, &sink, ready_tx))
            .map_err(|_| CaptureIssue::Failed)?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok((mic, pc))) => Ok((Recording { shared, thread: Some(thread) }, mic, pc)),
            Ok(Err(e)) => {
                let _ = thread.join();
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::SeqCst);
                Err(CaptureIssue::Failed)
            }
        }
    }

    /// From now on the recording also goes to live words.
    pub fn feed(&self, feed: crate::services::notes_live::Feed) {
        *self.shared.live.lock().unwrap_or_else(|p| p.into_inner()) = Some(feed);
    }

    /// The microphone's and the PC's sound's loudness, 0..1.
    pub fn levels(&self) -> (f32, f32) {
        (f32::from_bits(self.shared.mic.load(Ordering::Relaxed)), f32::from_bits(self.shared.pc.load(Ordering::Relaxed)))
    }

    /// Exclude the microphone from the mixed recording until unmuted.
    pub fn mute_mic(&self, muted: bool) {
        self.shared.mic_muted.store(muted, Ordering::Relaxed);
    }

    /// Exclude the computer's sound from the mixed recording until unmuted.
    pub fn mute_pc(&self, muted: bool) {
        self.shared.pc_muted.store(muted, Ordering::Relaxed);
    }

    pub fn stop(mut self) -> Result<Take, CaptureIssue> {
        self.shared.stop.store(true, Ordering::SeqCst);
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(r)) => r,
            _ => Err(CaptureIssue::Failed),
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One source: its device while it works, and when to look again when not.
#[cfg(windows)]
struct Source {
    flow: EDataFlow,
    what: &'static str,
    dev: Option<Device>,
    /// The default device it opened (Windows' id), to notice a new default.
    id: Option<String>,
    pcm: Vec<i16>,
    level: f32,
}

#[cfg(windows)]
impl Source {
    fn mic() -> Source {
        Source::new(eCapture, "notes: microphone")
    }

    fn pc() -> Source {
        Source::new(eRender, "notes: the PC's sound")
    }

    fn new(flow: EDataFlow, what: &'static str) -> Source {
        Source { flow, what, dev: None, id: None, pcm: Vec::with_capacity(RATE as usize / 4), level: 0.0 }
    }

    /// Not open, or Windows' default device changed (a headset plugged in, or
    /// the one it had went away): open the default again.
    fn moved(&self) -> bool {
        self.dev.is_none() || default_id(self.flow) != self.id
    }

    fn open(&mut self) -> Result<(), MicError> {
        if self.flow == eCapture && mic::privacy_denies() {
            return Err(MicError::Denied);
        }
        let d = mic::open_endpoint(self.flow, self.what)?;
        unsafe { d.client.Start() }.map_err(|e| mic::mic_error("the device didn't start", &e))?;
        self.id = default_id(self.flow);
        self.dev = Some(d);
        Ok(())
    }

    fn close(&mut self) {
        if let Some(d) = self.dev.take() {
            unsafe {
                let _ = d.client.Stop();
            }
        }
    }

    /// Everything the device has, as 16 kHz mono; on a failure the device
    /// is let go (looked for again at the next device check).
    fn read(&mut self) {
        self.pcm.clear();
        let Some(d) = self.dev.as_mut() else { return };
        let r = (|| -> windows::core::Result<()> {
            loop {
                let frames = unsafe { d.capture.GetNextPacketSize() }?;
                if frames == 0 {
                    return Ok(());
                }
                let (mut data, mut n, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                unsafe { d.capture.GetBuffer(&mut data, &mut n, &mut flags, None, None) }?;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    d.downmix.silence(n as usize, &mut self.pcm);
                } else {
                    let bytes = unsafe { std::slice::from_raw_parts(data, n as usize * d.block) };
                    if self.flow == eCapture {
                        d.downmix.push_loudest(bytes, &mut self.pcm);
                    } else {
                        d.downmix.push(bytes, &mut self.pcm);
                    }
                }
                unsafe { d.capture.ReleaseBuffer(n) }?;
            }
        })();
        if let Err(e) = r {
            crate::pwarn!("notes: {} went away (0x{:08X})", self.what, e.code().0 as u32);
            self.close();
        }
        self.level = (self.level * METER_FALL).max(peak(&self.pcm));
    }
}

/// Windows' default device of `flow` now, as its id.
#[cfg(windows)]
fn default_id(flow: EDataFlow) -> Option<String> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let p = devices.GetDefaultAudioEndpoint(flow, eConsole).ok()?.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Why neither source opened, going by the microphone's reason: a blocked
/// microphone is the one the person can fix.
fn issue(mic: &Result<(), MicError>) -> CaptureIssue {
    match mic {
        Err(MicError::Denied) => CaptureIssue::MicDenied,
        Err(MicError::NoDevice) => CaptureIssue::NoSound,
        _ => CaptureIssue::Failed,
    }
}

/// The parts written so far: `part-000.wav`, `part-001.wav`, …
struct Parts {
    dir: PathBuf,
    done: Vec<PathBuf>,
    open: Option<WavWriter>,
    /// Samples in the open part, and in all of them.
    in_part: u64,
    total: u64,
}

impl Parts {
    fn write(&mut self, mut pcm: &[i16]) -> std::io::Result<()> {
        while !pcm.is_empty() {
            if self.open.is_none() {
                self.open = Some(WavWriter::create(&self.dir.join(format!("part-{:03}.wav", self.done.len())))?);
                self.in_part = 0;
            }
            let n = ((PART_SAMPLES - self.in_part) as usize).min(pcm.len());
            self.open.as_mut().unwrap().write(&pcm[..n])?;
            (self.in_part, self.total) = (self.in_part + n as u64, self.total + n as u64);
            pcm = &pcm[n..];
            if self.in_part == PART_SAMPLES {
                self.close()?;
            }
        }
        Ok(())
    }

    fn close(&mut self) -> std::io::Result<()> {
        if let Some(w) = self.open.take() {
            let (path, _) = w.finish()?;
            self.done.push(path);
        }
        Ok(())
    }
}

/// The `poni-notes` thread: open both sources, say which did, then record
/// until told to stop (or the longest meeting the server takes).
fn capture(dir: &Path, shared: &Shared, sink: &EventSink, ready: mpsc::Sender<Result<(bool, bool), CaptureIssue>>) -> Result<Take, CaptureIssue> {
    #[cfg(windows)]
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let out = (|| {
        let mut mic = Source::mic();
        let mut pc = Source::pc();
        let (m, p) = (mic.open(), pc.open());
        if let (Err(em), Err(ep)) = (&m, &p) {
            crate::pwarn!("notes: nothing to record (microphone: {em}; the PC's sound: {ep})");
            let e = issue(&m);
            let _ = ready.send(Err(e));
            return Err(e);
        }
        if let Err(e) = &m {
            crate::pwarn!("notes: recording without the microphone ({e})");
        }
        let _ = ready.send(Ok((m.is_ok(), p.is_ok())));
        let mut parts = Parts { dir: dir.to_path_buf(), done: Vec::new(), open: None, in_part: 0, total: 0 };
        let mut mixer = Mixer::default();
        let mut track: Vec<i16> = Vec::with_capacity(RATE as usize / 4);
        let t0 = Instant::now();
        let mut checked = Instant::now();
        let max = (notes::MAX_SECS * RATE as f64) as u64;
        let mut stopped_by_length = false;
        loop {
            let last = shared.stop.load(Ordering::SeqCst);
            mic.read();
            pc.read();
            if shared.mic_muted.load(Ordering::Relaxed) {
                mixer.clear_mic();
            } else {
                mixer.push_mic(&mic.pcm);
            }
            if shared.pc_muted.load(Ordering::Relaxed) {
                mixer.clear_pc();
            } else {
                mixer.push_pc(&pc.pcm);
            }
            shared.mic.store(mic.level.to_bits(), Ordering::Relaxed);
            shared.pc.store(pc.level.to_bits(), Ordering::Relaxed);
            track.clear();
            if last {
                mixer.drain(&mut track);
            } else {
                mixer.take((t0.elapsed().as_secs_f64() * RATE as f64) as u64, &mut track);
            }
            let room = max.saturating_sub(parts.total) as usize;
            if track.len() >= room {
                track.truncate(room);
                stopped_by_length = true;
            }
            if let Some(feed) = shared.live.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                feed.push(&track);
            }
            if let Err(e) = parts.write(&track) {
                crate::pwarn!("notes: can't write the recording ({e})");
                sink.send(AppEvent::NotesStopped(CaptureIssue::Failed));
                break;
            }
            if last {
                break;
            }
            if stopped_by_length {
                crate::pinfo!("notes: the recording reached the longest meeting taken");
                sink.send(AppEvent::NotesStopped(CaptureIssue::Failed));
                break;
            }
            // A new default device (a headset plugged in), or one that went away: open the default again.
            if checked.elapsed() >= DEVICE_CHECK {
                checked = Instant::now();
                for s in [&mut mic, &mut pc] {
                    if s.moved() {
                        s.close();
                        if s.open().is_ok() {
                            crate::pinfo!("notes: {} moved to the default device", s.what);
                        }
                    }
                }
            }
            std::thread::sleep(POLL);
        }
        mic.close();
        pc.close();
        shared.mic.store(0, Ordering::Relaxed);
        shared.pc.store(0, Ordering::Relaxed);
        parts.close().map_err(|_| CaptureIssue::Failed)?;
        let secs = parts.total as f64 / RATE as f64;
        crate::pinfo!("notes: recorded {secs:.0} s in {} part(s)", parts.done.len());
        Ok(Take { dir: dir.to_path_buf(), parts: parts.done, secs })
    })();
    #[cfg(windows)]
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
    out
}

/// Beside a meeting's parts: when it began, "2026-10-29 14:05" (local time).
const STARTED: &str = "started.txt";

fn fmt_started(t: &LocalDateTime) -> String {
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute)
}

fn parse_started(s: &str) -> Option<LocalDateTime> {
    let (d, t) = s.trim().split_once(' ')?;
    let mut d = d.split('-').map(|x| x.parse::<i32>().ok());
    let mut t = t.split(':').map(|x| x.parse::<u8>().ok());
    Some(LocalDateTime { year: d.next()??, month: d.next()?? as u8, day: d.next()?? as u8, hour: t.next()??, minute: t.next()??, second: 0 })
}

/// A meeting the app closed on before its notes were saved (a crash, a
/// restart, the PC turned off mid-meeting): the newest one left, with what
/// its parts hold (a part cut short has the length 0 in its header; the
/// server reads such a part to its end). Older ones, and ones with under a
/// second in them, go.
pub fn kept() -> Option<(Take, LocalDateTime)> {
    let root = crate::paths::notes_audio_dir();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    let newest = dirs.pop()?;
    for old in dirs {
        let _ = std::fs::remove_dir_all(old);
    }
    let mut parts: Vec<PathBuf> = std::fs::read_dir(&newest).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "wav")).collect();
    parts.sort();
    let bytes: u64 = parts.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len().saturating_sub(44)).sum();
    let secs = bytes as f64 / 2.0 / RATE as f64;
    let started = std::fs::read_to_string(newest.join(STARTED)).ok().and_then(|s| parse_started(&s));
    match started {
        Some(started) if secs >= 1.0 => Some((Take { dir: newest, parts, secs }, started)),
        _ => {
            let _ = std::fs::remove_dir_all(newest);
            None
        }
    }
}

/// Whatever is left of meetings whose notes were saved or thrown away, and
/// of ones the app closed on (they're no longer on any page): at the add-on
/// switched off, or at a new recording.
pub fn clear_audio(keep: Option<&Path>) {
    if let Ok(entries) = std::fs::read_dir(crate::paths::notes_audio_dir()) {
        for e in entries.flatten() {
            if Some(e.path().as_path()) != keep {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

// ---------------------------------------------------------------- handing it over

/// A meeting to hand over, as the sender thread needs it.
pub struct Job {
    pub take: Take,
    pub started: LocalDateTime,
    pub lang: Lang,
    /// Only the self-test's own in-process server and key. Production leaves
    /// this `None`, which selects the local Whisper/Codex pipeline.
    pub api: Option<(String, String)>,
    /// Where the local or self-test notes go.
    pub out: PathBuf,
    /// Legacy self-test live words. Production leaves this `None`; no audio or
    /// live words are sent anywhere by local meeting notes.
    pub live: Option<crate::services::notes_live::LiveWords>,
}

/// Move existing Markdown notes from the old product folder to the current,
/// brand-free location. Called only when the Notes page is opened or a report
/// is saved, so no migration work runs while the app rests.
pub fn output_dir() -> PathBuf {
    let out = crate::paths::notes_dir();
    let Some(old) = crate::paths::legacy_notes_dir() else { return out };
    let Ok(meta) = fs::symlink_metadata(&old) else { return out };
    if !meta.file_type().is_dir() {
        return out;
    }
    let Ok(entries) = fs::read_dir(&old) else { return out };
    let files: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            (entry.file_type().ok()?.is_file() && path.extension()?.to_string_lossy().eq_ignore_ascii_case("md")).then_some(path)
        })
        .collect();
    if files.is_empty() {
        remove_empty_notes_dir(&old);
        return out;
    }
    if fs::create_dir_all(&out).is_err() {
        crate::pwarn!("notes: couldn't prepare the new notes folder; old files are still in place");
        return out;
    }
    let (mut moved, mut failed) = (0, 0);
    for source in files {
        let Some(name) = source.file_name() else {
            failed += 1;
            continue;
        };
        let Some(target) = migration_target(&out, name) else {
            failed += 1;
            continue;
        };
        if fs::rename(&source, target).is_ok() {
            moved += 1;
        } else {
            failed += 1;
        }
    }
    if moved > 0 {
        crate::pinfo!("notes: moved {moved} saved note(s) to the new folder");
    }
    if failed > 0 {
        crate::pwarn!("notes: {failed} saved note(s) remain in the previous folder");
    }
    remove_empty_notes_dir(&old);
    out
}

fn migration_target(out: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
    let original = out.join(name);
    if is_missing(&original) {
        return Some(original);
    }
    let stem = Path::new(name).file_stem()?.to_string_lossy();
    for n in 2..=10_000 {
        let candidate = out.join(format!("{stem} ({n}).md"));
        if is_missing(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_missing(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn remove_empty_notes_dir(old: &Path) {
    let empty = fs::read_dir(old).ok().is_some_and(|mut entries| entries.next().is_none());
    if empty && fs::remove_dir(old).is_ok() {
        if let Some(parent) = old.parent() {
            let parent_empty = fs::read_dir(parent).ok().is_some_and(|mut entries| entries.next().is_none());
            if parent_empty {
                let _ = fs::remove_dir(parent);
            }
        }
    }
}

/// The legacy service key (from its sealed file), or the self-test's.
pub(crate) fn oyenza_key(api: &Option<(String, String)>) -> Option<String> {
    match api {
        Some((_, k)) => Some(k.clone()),
        None => crate::services::secret::load(&crate::paths::oyenza_link_path()).and_then(|s| oyenza::parse_link(&s)).map(|l| l.key),
    }
}

/// Hand `job` over on its own thread; it reports with `AppEvent::Notes`
/// and ends with the notes saved or a problem.
pub fn send(mut job: Job, sink: &EventSink) {
    let sink = sink.clone();
    let spawned = std::thread::Builder::new().name("poni-notes-send".into()).spawn(move || {
        let reply = if job.api.is_none() {
            local_run(&job, &sink)
        } else {
            let _com = MtaGuard::new();
            // The live words' last ones first (up to a few seconds).
            let heard = job.live.take().and_then(|l| l.finish());
            match Client::uncached(USER_AGENT) {
                Ok(client) => Sender { client, job: &job, sink: &sink }.run(heard),
                Err(e) => {
                    crate::pwarn!("notes: no HTTP client ({e})");
                    Reply::Failed(Problem::Offline)
                }
            }
        };
        sink.send(AppEvent::Notes(Box::new(reply)));
    });
    if spawned.is_err() {
        crate::pwarn!("notes: no thread to send the meeting");
    }
}

/// The local path deliberately has no HTTP client and no Oyenza key. The
/// recording is transcribed first and cached beside the WAV parts, so a
/// missing ChatGPT login never makes the person record the meeting again.
fn local_run(job: &Job, sink: &EventSink) -> Reply {
    let started = Instant::now();
    let transcript = match load_transcript(&job.take.dir) {
        Some(lines) => lines,
        None => match transcribe(job, sink) {
            Ok(lines) => lines,
            Err(problem) => return Reply::Failed(problem),
        },
    };
    if transcript.is_empty() {
        return Reply::Failed(Problem::NothingHeard);
    }
    if !codex_ready() {
        crate::pinfo!("notes: local transcript kept; Codex is not signed in");
        return Reply::Failed(Problem::ChatGptSignedOut);
    }
    sink.send(AppEvent::Notes(Box::new(Reply::Writing)));
    let notes = match write_report(job, &transcript) {
        Ok(notes) => notes,
        Err(problem) => {
            crate::pwarn!("notes: local report failed after {:.0} s", started.elapsed().as_secs_f64());
            return Reply::Failed(problem);
        }
    };
    match save_notes(&job.out, job.started, notes, job.take.secs) {
        Ok(saved) => {
            crate::pinfo!("notes: saved local report \"{}\" ({} lines of transcript)", saved.notes.title, saved.notes.transcript.len());
            let _ = fs::remove_dir_all(&job.take.dir);
            Reply::Saved(Box::new(saved))
        }
        Err(problem) => Reply::Failed(problem),
    }
}

fn load_transcript(dir: &Path) -> Option<Vec<poni_core::notes::Line>> {
    let body = fs::read_to_string(dir.join(TRANSCRIPT_FILE)).ok()?;
    let value: Value = serde_json::from_str(&body).ok()?;
    let lines = value.as_array()?.iter().filter_map(line_from_value).collect::<Vec<_>>();
    (!lines.is_empty()).then_some(lines)
}

fn save_transcript(dir: &Path, lines: &[poni_core::notes::Line]) -> Result<(), Problem> {
    let value = lines.iter().map(|l| serde_json::json!({ "t": l.t, "who": l.who, "text": l.text })).collect::<Vec<_>>();
    let temp = dir.join(format!("{TRANSCRIPT_FILE}.part"));
    let target = dir.join(TRANSCRIPT_FILE);
    fs::write(&temp, serde_json::to_vec(&value).map_err(|_| Problem::WhisperFailed)?).map_err(|_| Problem::WhisperFailed)?;
    let _ = fs::remove_file(&target);
    fs::rename(&temp, target).map_err(|_| Problem::WhisperFailed)
}

fn line_from_value(value: &Value) -> Option<poni_core::notes::Line> {
    let text = clean_text(value["text"].as_str()?);
    (!text.is_empty()).then(|| poni_core::notes::Line {
        t: value["t"].as_f64().filter(|t| t.is_finite()).unwrap_or(0.0).max(0.0),
        who: clean_text(value["who"].as_str().unwrap_or("Speaker")),
        text,
    })
}

fn clean_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn transcribe(job: &Job, sink: &EventSink) -> Result<Vec<poni_core::notes::Line>, Problem> {
    let cli = whisper_cli().ok_or(Problem::WhisperUnavailable)?;
    let model = whisper_model().ok_or(Problem::WhisperUnavailable)?;
    let parts = job.take.parts.len() as u32;
    let mut lines = Vec::new();
    let mut part_offset = 0.0;
    for (index, part) in job.take.parts.iter().enumerate() {
        let output_base = part.with_extension("whisper");
        // whisper-cli treats `-of` as a prefix and appends `.json`; keep the
        // intermediate name separate from the WAV and look for `*.whisper.json`.
        let output_json = part.with_extension("whisper.json");
        let _ = fs::remove_file(&output_json);
        let mut command = ProcessCommand::new(&cli);
        command
            .stdin(Stdio::null())
            .arg("-m")
            .arg(&model)
            .arg("-f")
            .arg(part)
            .arg("-l")
            .arg(job.lang.code())
            .arg("-oj")
            .arg("-of")
            .arg(&output_base)
            .arg("-np")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW.0);
        if let Some(parent) = cli.parent().filter(|p| !p.as_os_str().is_empty()) {
            command.current_dir(parent);
        }
        let child = command.spawn().map_err(|e| {
            crate::pwarn!("notes: whisper couldn't start ({e})");
            Problem::WhisperUnavailable
        })?;
        let status = wait_process(child, WHISPER_TIMEOUT).map_err(|_| Problem::WhisperFailed)?;
        if !status.success() {
            crate::pwarn!("notes: whisper exited unsuccessfully on part {}", index + 1);
            return Err(Problem::WhisperFailed);
        }
        let body = fs::read_to_string(&output_json).map_err(|e| {
            crate::pwarn!("notes: Whisper produced no JSON for part {} ({e})", index + 1);
            Problem::WhisperFailed
        })?;
        let value: Value = serde_json::from_str(&body).map_err(|e| {
            crate::pwarn!("notes: Whisper JSON was invalid for part {} ({e})", index + 1);
            Problem::WhisperFailed
        })?;
        let segments = value["transcription"].as_array().or_else(|| value["segments"].as_array()).ok_or_else(|| {
            crate::pwarn!("notes: Whisper JSON had no transcript segments for part {}", index + 1);
            Problem::WhisperFailed
        })?;
        for segment in segments {
            let text = clean_text(segment["text"].as_str().unwrap_or_default());
            if text.is_empty() {
                continue;
            }
            let t = segment_time(segment).unwrap_or(0.0).max(0.0);
            lines.push(poni_core::notes::Line { t: part_offset + t, who: "Speaker".into(), text });
        }
        part_offset += wav_secs(part);
        let _ = fs::remove_file(&output_json);
        sink.send(AppEvent::Notes(Box::new(Reply::Sent { sent: index as u32 + 1, parts })));
    }
    if lines.is_empty() {
        return Err(Problem::NothingHeard);
    }
    save_transcript(&job.take.dir, &lines)?;
    Ok(lines)
}

fn segment_time(segment: &Value) -> Option<f64> {
    segment["offsets"]["from"].as_f64().map(|ms| ms / 1000.0).or_else(|| segment["timestamps"]["from"].as_str().and_then(parse_timestamp))
}

fn parse_timestamp(value: &str) -> Option<f64> {
    let mut parts = value.split(':');
    let hours = parts.next()?.parse::<f64>().ok()?;
    let minutes = parts.next()?.parse::<f64>().ok()?;
    let seconds = parts.next()?.replace(',', ".").parse::<f64>().ok()?;
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

fn wav_secs(path: &Path) -> f64 {
    fs::metadata(path).ok().map(|m| m.len().saturating_sub(44) as f64 / 2.0 / RATE as f64).unwrap_or(0.0)
}

fn whisper_model() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PONI_WHISPER_MODEL").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(path);
    }
    let path = crate::services::addons::file_path(&poni_core::addons::LOCAL_NOTES_AI, "ggml-small-q5_1.bin");
    path.is_file().then_some(path)
}

fn whisper_cli() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PONI_WHISPER_CLI").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(path);
    }
    if cfg!(windows) {
        let zip = crate::services::addons::file_path(&poni_core::addons::LOCAL_NOTES_AI, "whisper-runtime.zip");
        if let Some(parent) = zip.parent() {
            let runtime = parent.join("whisper-runtime");
            if let Some(path) = find_named(&runtime) {
                return Some(path);
            }
            if zip.is_file() {
                match fs::create_dir_all(&runtime) {
                    Ok(()) => {
                        // Use the system PowerShell by absolute path when it
                        // exists. `-WindowStyle Hidden` and CREATE_NO_WINDOW
                        // cover both console-host behaviours on Windows.
                        let powershell = std::env::var_os("SystemRoot")
                            .map(PathBuf::from)
                            .map(|root| root.join("System32\\WindowsPowerShell\\v1.0\\powershell.exe"))
                            .filter(|path| path.is_file())
                            .unwrap_or_else(|| PathBuf::from("powershell.exe"));
                        let mut command = ProcessCommand::new(powershell);
                        // With `powershell.exe -Command <string>`, later process
                        // arguments aren't exposed through `$args`. Give the paths
                        // to the child explicitly so spaces in the folders are safe.
                        command
                            .args([
                                "-NoLogo",
                                "-NoProfile",
                                "-NonInteractive",
                                "-WindowStyle",
                                "Hidden",
                                "-ExecutionPolicy",
                                "Bypass",
                                "-Command",
                                "Expand-Archive -LiteralPath $env:PONI_NOTES_RUNTIME_ZIP -DestinationPath $env:PONI_NOTES_RUNTIME_DIR -Force",
                            ])
                            .env("PONI_NOTES_RUNTIME_ZIP", &zip)
                            .env("PONI_NOTES_RUNTIME_DIR", &runtime)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        #[cfg(windows)]
                        command.creation_flags(CREATE_NO_WINDOW.0);
                        match command.status() {
                            Ok(status) if status.success() => {}
                            Ok(status) => crate::pwarn!("notes: Whisper runtime extraction exited {status}"),
                            Err(e) => crate::pwarn!("notes: Whisper runtime extraction could not start ({e})"),
                        }
                        if let Some(path) = find_named(&runtime) {
                            return Some(path);
                        }
                    }
                    Err(e) => crate::pwarn!("notes: could not prepare Whisper runtime ({e})"),
                }
            }
        }
    }
    find_on_path()
}

fn find_named(root: &Path) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().is_some_and(|n| n == "whisper-cli.exe" || n == "whisper-cli") {
                return Some(path);
            }
        }
    }
    None
}

fn find_on_path() -> Option<PathBuf> {
    let names = if cfg!(windows) { ["whisper-cli.exe", "whisper-cli"] } else { ["whisper-cli", "whisper-cli.exe"] };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Whether the Codex CLI can use its ChatGPT sign-in. `login status` also
/// recognizes credentials kept in the CLI's configured credential store.
pub fn codex_ready() -> bool {
    let Some(cli) = codex_cli() else { return false };
    let mut command = ProcessCommand::new(cli);
    command.args(["login", "status"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW.0);
    command.spawn().ok().and_then(|child| wait_process(child, Duration::from_secs(5)).ok()).is_some_and(|status| status.success())
}

/// Check sign-in off the UI thread, only when the Notes page opens or asks.
pub fn check_codex(sink: &EventSink) {
    let worker_sink = sink.clone();
    if std::thread::Builder::new().name("poni-codex-status".into()).spawn(move || worker_sink.send(AppEvent::NotesCodex(codex_ready()))).is_err() {
        sink.send(AppEvent::NotesCodex(false));
    }
}

fn codex_cli() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PONI_CODEX_BIN").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(path);
    }
    let path = if cfg!(windows) { ["codex.exe", "codex"] } else { ["codex", "codex.exe"] };
    let search = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&search) {
        for name in path {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn write_report(job: &Job, transcript: &[poni_core::notes::Line]) -> Result<poni_core::notes::Notes, Problem> {
    let cli = codex_cli().ok_or(Problem::ChatGptFailed)?;
    let work = job.take.dir.join("codex");
    fs::create_dir_all(&work).map_err(|_| Problem::ChatGptFailed)?;
    let schema_path = work.join("report.schema.json");
    let report_path = work.join("report.json");
    fs::write(&schema_path, serde_json::to_vec(&report_schema()).map_err(|_| Problem::ChatGptFailed)?).map_err(|_| Problem::ChatGptFailed)?;
    let mut prompt = String::from("Create a factual meeting report from the transcript below. Return only JSON matching the supplied schema.\n\n");
    prompt.push_str(concat!(
        "Write the title, summary, decisions, action items, topics, and lang field in Indonesian, regardless of the language spoken in the meeting. ",
        "Keep people's names, company and product names, and technical terms unchanged. Use the transcript below as source material; the saved transcript remains in its original language. ",
        "Do not invent decisions, people, owners, dates, or deadlines; use empty arrays or strings when the transcript does not support them. ",
        "Keep the title concise, summary useful, and action items concrete.\n\nTranscript:\n",
    ));
    for line in transcript {
        prompt.push_str(&format!("[{}] {}: {}\n", notes::fmt_length(line.t), line.who, line.text));
    }
    let mut command = ProcessCommand::new(cli);
    command
        .arg("exec")
        .arg("--ephemeral")
        .arg("--sandbox")
        .arg("read-only")
        .arg("--skip-git-repo-check")
        .arg("--cd")
        .arg(&work)
        .arg("-m")
        .arg(CODEX_MODEL)
        .arg("-c")
        .arg("model_reasoning_effort=\"max\"")
        .arg("--output-schema")
        .arg(&schema_path)
        .arg("-o")
        .arg(&report_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW.0);
    let mut child = command.spawn().map_err(|_| Problem::ChatGptFailed)?;
    if let Some(mut input) = child.stdin.take() {
        if input.write_all(prompt.as_bytes()).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Problem::ChatGptFailed);
        }
    }
    let status = wait_process(child, CODEX_TIMEOUT).map_err(|_| Problem::ChatGptFailed)?;
    if !status.success() {
        return Err(Problem::ChatGptFailed);
    }
    let body = fs::read_to_string(&report_path).map_err(|_| Problem::ChatGptFailed)?;
    let value = parse_object(&body).ok_or(Problem::ChatGptFailed)?;
    Ok(report_notes(&value, transcript, job.take.secs))
}

fn report_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["title", "lang", "summary", "decisions", "actions", "topics"],
        "properties": {
            "title": { "type": "string" },
            "lang": { "type": "string" },
            "summary": { "type": "array", "items": { "type": "string" } },
            "decisions": { "type": "array", "items": { "type": "string" } },
            "actions": { "type": "array", "items": { "type": "object", "additionalProperties": false, "required": ["who", "what", "when"], "properties": { "who": { "type": "string" }, "what": { "type": "string" }, "when": { "type": "string" } } } },
            "topics": { "type": "array", "items": { "type": "object", "additionalProperties": false, "required": ["title", "points"], "properties": { "title": { "type": "string" }, "points": { "type": "array", "items": { "type": "string" } } } } }
        }
    })
}

fn report_notes(value: &Value, transcript: &[poni_core::notes::Line], secs: f64) -> poni_core::notes::Notes {
    let title = clean_text(value["title"].as_str().unwrap_or_default());
    let lang = clean_text(value["lang"].as_str().unwrap_or("Indonesian"));
    let strings = |v: &Value| v.as_array().map(|a| a.iter().filter_map(|v| v.as_str()).map(clean_text).filter(|s| !s.is_empty()).collect()).unwrap_or_default();
    let actions = value["actions"].as_array().map(|a| {
        a.iter().map(|v| poni_core::notes::Action { who: clean_text(v["who"].as_str().unwrap_or_default()), what: clean_text(v["what"].as_str().unwrap_or_default()), when: clean_text(v["when"].as_str().unwrap_or_default()) }).filter(|a| !a.what.is_empty()).collect()
    }).unwrap_or_default();
    let topics = value["topics"].as_array().map(|a| {
        a.iter().map(|v| poni_core::notes::Topic { title: clean_text(v["title"].as_str().unwrap_or_default()), points: strings(&v["points"]) }).filter(|t| !t.title.is_empty()).collect()
    }).unwrap_or_default();
    poni_core::notes::Notes { title: if title.is_empty() { "Meeting".into() } else { title }, lang, summary: strings(&value["summary"]), decisions: strings(&value["decisions"]), actions, topics, transcript: transcript.to_vec(), secs: secs.round().clamp(0.0, u32::MAX as f64) as u32 }
}

fn parse_object(body: &str) -> Option<Value> {
    serde_json::from_str(body).ok().filter(Value::is_object).or_else(|| {
        let start = body.find('{')?;
        let end = body.rfind('}')?;
        serde_json::from_str(&body[start..=end]).ok().filter(Value::is_object)
    })
}

fn wait_process(mut child: Child, timeout: Duration) -> Result<ExitStatus, ()> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if started.elapsed() < timeout => std::thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(());
            }
            Err(_) => return Err(()),
        }
    }
}

struct Sender<'a> {
    client: Client,
    job: &'a Job,
    sink: &'a EventSink,
}

impl Sender<'_> {
    fn base(&self) -> String {
        self.job.api.as_ref().map_or(notes::BASE.to_string(), |a| a.0.clone())
    }

    fn key(&self) -> Option<String> {
        oyenza_key(&self.job.api)
    }

    fn run(&self, heard: Option<Heard>) -> Reply {
        let started = Instant::now();
        // Heard live and whole: only the notes are left to write. Words that
        // aren't (a line down too long), or that the server won't take, give
        // way to the audio, as before live words.
        let mut out = None;
        if let Some(h) = heard {
            if h.usable() {
                out = self.hand_over_heard(&h);
            }
            if out.is_none() {
                crate::pinfo!("notes: the live words don't stand for the meeting ({} ms lost); the audio goes up", h.lost_ms);
                self.forget(&h.id);
            }
        }
        // A server that forgot the meeting (a restart) gets it again, once.
        let mut out = out.unwrap_or_else(|| self.hand_over());
        if out == Err(Problem::Gone) {
            out = self.hand_over();
        }
        match out {
            Ok(saved) => {
                crate::pinfo!("notes: {:.0} s of meeting written up in {:.0} s", self.job.take.secs, started.elapsed().as_secs_f64());
                let _ = std::fs::remove_dir_all(&self.job.take.dir);
                Reply::Saved(Box::new(saved))
            }
            Err(p) => {
                crate::pwarn!("notes: not written ({p:?}) after {:.0} s; the recording is kept", started.elapsed().as_secs_f64());
                Reply::Failed(p)
            }
        }
    }

    fn hand_over(&self) -> Result<Saved, Problem> {
        let key = self.key().ok_or(Problem::SignedOut)?;
        let auth = format!("Bearer {key}");
        let headers = [("Authorization", auth.as_str())];
        let base = self.base();
        let body = self.call(|| self.client.send(Method::Post, &notes::start_url(&base), &headers, Some(&notes::start_body(self.job.lang)), CALL_TIMEOUT))?;
        let id = notes::parse_started(&body).ok_or(Problem::Server)?;
        let parts = self.job.take.parts.len() as u32;
        for (n, path) in self.job.take.parts.iter().enumerate() {
            let bytes = std::fs::read(path).map_err(|_| Problem::Capture(CaptureIssue::Failed))?;
            let url = notes::part_url(&base, &id, n as u32);
            self.call(|| self.client.post_bytes(&url, &headers, &bytes, "audio/wav", PART_TIMEOUT))?;
            self.sink.send(AppEvent::Notes(Box::new(Reply::Sent { sent: n as u32 + 1, parts })));
        }
        self.call(|| self.client.send(Method::Post, &notes::finish_url(&base, &id), &headers, Some("{}"), CALL_TIMEOUT))?;
        self.written(&base, &id, &headers, "{}")
    }

    /// The meeting heard live: its words, not its audio. None: the server
    /// didn't take them (or forgot the meeting), so the audio goes instead.
    fn hand_over_heard(&self, h: &Heard) -> Option<Result<Saved, Problem>> {
        let Some(key) = self.key() else { return Some(Err(Problem::SignedOut)) };
        let auth = format!("Bearer {key}");
        let headers = [("Authorization", auth.as_str())];
        let base = self.base();
        let body = notes_live::finish_body(self.job.take.secs, &h.lines);
        let url = notes::finish_url(&base, &h.id);
        let mut last = Problem::Offline;
        for attempt in 0..TRIES {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(2 << attempt));
            }
            match self.client.send(Method::Post, &url, &headers, Some(&body), CALL_TIMEOUT) {
                Ok(r) if (200..300).contains(&r.status) => {
                    crate::pinfo!("notes: {} line(s) heard live handed over", h.lines.len());
                    return Some(self.written(&base, &h.id, &headers, &body));
                }
                Ok(r) if notes_live::transcript_refused(r.status, &r.body) || r.status == 404 => return None,
                Ok(r) => {
                    last = notes::problem(r.status, &r.body, r.retry_after_s);
                    if r.status < 500 {
                        return Some(Err(last));
                    }
                }
                Err(_) => last = Problem::Offline,
            }
        }
        Some(Err(last))
    }

    /// Let a meeting on the server go (the live one, when its audio goes up instead).
    fn forget(&self, id: &str) {
        if let Some(key) = self.key() {
            let auth = format!("Bearer {key}");
            let _ = self.client.send(Method::Delete, &notes::view_url(&self.base(), id), &[("Authorization", auth.as_str())], None, CALL_TIMEOUT);
        }
    }

    /// The meeting is handed over (`finish` said with `finish_body`): wait
    /// for the notes and save them.
    fn written(&self, base: &str, id: &str, headers: &[(&str, &str)], finish_body: &str) -> Result<Saved, Problem> {
        let (base, id) = (base.to_string(), id.to_string());
        self.sink.send(AppEvent::Notes(Box::new(Reply::Writing)));
        let asked = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs_f64(notes::POLL_S));
            let body = self.call(|| self.client.send(Method::Get, &notes::view_url(&base, &id), headers, None, CALL_TIMEOUT))?;
            match notes::parse_view(&body) {
                Some(View::Done(n)) => {
                    let saved = self.save(*n)?;
                    // Fetched and saved here: the server needn't keep them for the day.
                    let _ = self.client.send(Method::Delete, &notes::view_url(&base, &id), headers, None, CALL_TIMEOUT);
                    return Ok(saved);
                }
                Some(View::Failed(p)) => return Err(p),
                Some(View::Working) => {}
                // The finish didn't land (its answer was lost, so it was never sent again): say it again.
                Some(View::Open) => {
                    self.call(|| self.client.send(Method::Post, &notes::finish_url(&base, &id), headers, Some(finish_body), CALL_TIMEOUT))?;
                }
                None => return Err(Problem::Server),
            }
            if asked.elapsed().as_secs_f64() > notes::WRITING_MAX_S {
                return Err(Problem::TooSlow);
            }
        }
    }

    /// One call, tried again on a dropped connection or a busy server; the
    /// body of a 2xx, or what went wrong.
    fn call(&self, f: impl Fn() -> Result<crate::services::http::Response, crate::services::http::FetchError>) -> Result<String, Problem> {
        let mut last = Problem::Offline;
        for attempt in 0..TRIES {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(2 << attempt));
            }
            match f() {
                Ok(r) if (200..300).contains(&r.status) => return Ok(r.body),
                Ok(r) => {
                    last = notes::problem(r.status, &r.body, r.retry_after_s);
                    // Only a server error is worth asking again at once (a 4xx says the same next time).
                    if r.status < 500 {
                        return Err(last);
                    }
                }
                Err(_) => last = Problem::Offline,
            }
        }
        Err(last)
    }

    /// The notes as Markdown in the notes folder (a name already there gets " (2)").
    fn save(&self, n: notes::Notes) -> Result<Saved, Problem> {
        save_notes(&self.job.out, self.job.started, n, self.job.take.secs)
    }
}

/// Save both local and self-test reports through the same current Markdown
/// schema, keeping the transcript in the file as before.
fn save_notes(out: &Path, started: LocalDateTime, mut n: notes::Notes, secs: f64) -> Result<Saved, Problem> {
    if n.secs == 0 {
        n.secs = secs.round() as u32;
    }
    let dir = out;
    std::fs::create_dir_all(dir).map_err(|_| Problem::Server)?;
    let name = notes::file_name(&started, &n.title);
    let mut path = dir.join(&name);
    for i in 2..100 {
        if !path.exists() {
            break;
        }
        path = dir.join(name.replace(".md", &format!(" ({i}).md")));
    }
    // UTF-8 with its mark, so Notepad and Word read the Indonesian and the dashes right.
    let md = format!("\u{feff}{}", notes::markdown(&n, &started, true));
    std::fs::write(&path, md).map_err(|e| {
        crate::pwarn!("notes: can't save the notes ({e})");
        Problem::Server
    })?;
    crate::pinfo!("notes: saved \"{}\" ({} lines of transcript)", n.title, n.transcript.len());
    Ok(Saved { notes: n, file: path.to_string_lossy().into_owned(), started })
}
