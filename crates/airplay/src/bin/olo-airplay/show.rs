//! `olo-airplay show`: a window, a display, a workspace or an agent
//! screen shown live
//! on a receiver, with what the computer plays ([`olo_airplay::mirror`],
//! or a Chromecast's, [`olo_airplay::cast::mirror`]).
//!
//! Frames come from app_server's capture (`olo_capture`, as the screen
//! recorder's do), asked for at most `--fps` times a second and given
//! only once what's captured has changed, so a still screen costs
//! nothing here and sends nothing but the receiver's heartbeat. The
//! newest frame waits for the encoder's worker (one that comes while the
//! last is being encoded takes its place). Frames come at the size the
//! receiver takes (`Screen::fit`: a 2× display made smaller, its shape
//! kept), drawn so by app_server on the GPU (`Capture::fit`; an older
//! app_server's are made smaller by the worker); the worker encodes
//! each (`olo_video::Encoder`: the Intel or AMD GPU through VA-API where
//! frames are drawn on it and its driver encodes H.264, else NVIDIA's,
//! else the processor; a picture out for each in, no B-frames) and sends
//! it stamped with its capture's moment. Frames for an encoder on the GPU
//! that draws them are lent to it as they are (`Capture::lend_frames`:
//! dmabufs made NV12 by its video processor), never copied through the
//! processor; the rest are copied out. The sound is what's shown's, on
//! the receiver only (`sound`: an output of the showing's own, the
//! window's app's sound, or the computer's, moved to it), sent as it
//! comes; while paused, it plays here again, the receiver keeps the last
//! picture and hears silence. Where that output can't be made (no
//! PipeWire, a window whose process app_server doesn't know), the
//! computer's sound as it plays here (`olo_system::recording`, the
//! default output's monitor).
//!
//! When app_server goes (a reload, an upgrade), the showing waits for it
//! and captures again what `Capture::again` says (`reconnect`); the
//! receiver keeps the last picture meanwhile. Ctrl-C or SIGTERM stops it.
//! Each live show takes Pause and Resume in order through a private pipe.
//! Earlier controllers can still send SIGUSR1 and SIGUSR2. Deskbar reads
//! "showing" or "paused" in this play's file (`olo_protocol::airplay`).

use std::{
    fs::{File, Metadata},
    io::{self, Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
        unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use olo_airplay::{
    Speaks, cast,
    kept::{self, Proof},
    mirror::{End, Mirror, Options, Screen, Shows},
    older, our_name,
};
use olo_capture::{Capture, Source};
use olo_protocol::airplay::{self, Playing};

use super::{Target, USAGE, arguments, called, find, flag, option, sound, tracer};

static STOP: AtomicBool = AtomicBool::new(false);
/// The last frame came to nothing (the encoder couldn't take it from the
/// GPU): the screen is captured afresh, as its next frame comes only
/// once something on it changes.
static AFRESH: AtomicBool = AtomicBool::new(false);
/// As [`told`] last had it.
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Where the signals sent to this come (`signalfd`).
static SIGNALS: OnceLock<OwnedFd> = OnceLock::new();

/// Linux keeps only one pending signal of each number. Two pending
/// signals cannot distinguish Pause, Resume from Pause, Resume, Pause.
static ORDERS: OnceLock<File> = OnceLock::new();

fn orders_path(pid: u32, started: u64) -> PathBuf {
    airplay::dir().join(format!("{pid}.{started}.controls"))
}

fn private_fifo(meta: &Metadata) -> bool {
    // SAFETY: geteuid has no arguments.
    meta.file_type().is_fifo() && meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == 0o600
}

fn orders_file(path: &Path, expected: &Metadata, listen: bool) -> io::Result<File> {
    if private_fifo(expected) {
        // Linux lets the reader hold both ends, so it gets no hangup
        // between writers. Neither end waits for the other to open.
        let file = File::options().read(listen).write(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY).open(path)?;
        let actual = file.metadata()?;
        if private_fifo(&actual) && (expected.dev(), expected.ino()) == (actual.dev(), actual.ino()) {
            return Ok(file);
        }
    }
    Err(io::Error::other("not this live show's private control pipe"))
}

struct Orders(PathBuf, Metadata);

impl Orders {
    fn listen(pid: u32, started: u64) -> io::Result<Self> {
        std::fs::create_dir_all(airplay::dir())?;
        let path = orders_path(pid, started);
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
        // SAFETY: the terminated path lives through mkfifo. A previous
        // show's pipe, even after a crash, must never be opened for input.
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let meta = path.symlink_metadata()?;
        let guard = Self(path, meta);
        let file = orders_file(&guard.0, &guard.1, true)?;
        ORDERS.set(file).map_err(|_| io::Error::other("already showing a screen"))?;
        Ok(guard)
    }
}

impl Drop for Orders {
    fn drop(&mut self) {
        if self.1.file_type().is_fifo() && self.0.symlink_metadata().is_ok_and(|m| (m.dev(), m.ino()) == (self.1.dev(), self.1.ino())) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Stop, films and earlier live shows still take signals.
pub(super) fn order(play: &Playing, signal: i32) -> io::Result<bool> {
    if !play.live || !matches!(signal, libc::SIGUSR1 | libc::SIGUSR2) {
        return Ok(false);
    }
    let path = orders_path(play.pid, play.started);
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if airplay::all().iter().any(|p| p.pid == play.pid && p.live && p.started == play.started) {
                return Ok(false);
            }
            return Err(io::Error::other("that live show has ended"));
        }
        result => result?,
    };
    orders_file(&path, &meta, false)?.write_all(&[signal as u8])?;
    Ok(true)
}

/// Count transitions, including those the waiting thread has not read
/// yet. An odd count means paused. Any transition invalidates a frame
/// captured before the request, even when the show resumes immediately.
fn told() -> u32 {
    static TIMES: Mutex<u32> = Mutex::new(0);
    let mut times = TIMES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(signals) = SIGNALS.get() else { return *times };
    let mut pause = |signal| {
        if (signal == libc::SIGUSR1) == times.is_multiple_of(2) {
            *times = times.wrapping_add(1);
        }
    };
    loop {
        // SAFETY: a signal read into one of ours, whole or not at all.
        let mut signal: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&signal);
        if unsafe { libc::read(signals.as_raw_fd(), (&raw mut signal).cast(), size) } != size as isize {
            break;
        }
        match signal.ssi_signo as i32 {
            sig @ (libc::SIGUSR1 | libc::SIGUSR2) => pause(sig),
            _ => STOP.store(true, SeqCst),
        }
    }
    if let Some(mut orders) = ORDERS.get() {
        let mut bytes = [0; 256];
        while let Ok(n @ 1..) = orders.read(&mut bytes) {
            for &byte in &bytes[..n] {
                if let sig @ (libc::SIGUSR1 | libc::SIGUSR2) = i32::from(byte) {
                    pause(sig);
                }
            }
        }
    }
    PAUSED.store(!times.is_multiple_of(2), SeqCst);
    *times
}

fn wait_for_control() {
    wait(SIGNALS.get().unwrap().as_raw_fd(), ORDERS.get().unwrap().as_raw_fd(), None);
    told();
}

/// What is shown, and how it's named to the person.
pub(crate) struct What {
    /// The app_server to capture from (None: this one's).
    display: Option<String>,
    pub(crate) source: Source,
    pub(crate) title: String,
    /// Whether sound goes with it (an agent screen without sound has
    /// none).
    sound: bool,
    /// The agent screen's name, for one.
    screen: Option<String>,
}

/// An agent screen's Wayland display and whether it has sound, by its
/// name (as Agent Screens list them).
fn agent_screen(name: &str) -> Option<(String, bool)> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let file = olo_xdg::screens_runtime_dir(&runtime).join(format!("{name}.json"));
    let said: serde_json::Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    Some((said.get("wayland_display")?.as_str()?.to_owned(), said.get("sound").and_then(serde_json::Value::as_bool).unwrap_or(false)))
}

pub(crate) fn what_of(args: &[String]) -> Result<What, String> {
    // Only an omitted source means the first display. A misspelled or
    // incomplete option must never turn a window into a whole display.
    let mut source = None;
    let mut display = None;
    let mut titled = None;
    for (word, value) in arguments(args) {
        let required = || value.filter(|v| !v.trim().is_empty() && !v.starts_with("--")).ok_or(USAGE);
        match word {
            "--window" | "--screen" | "--workspace" if source.is_none() => source = Some((word, required()?)),
            "--display" if display.is_none() => display = Some(required()?.to_owned()),
            "--title" if titled.is_none() => titled = Some(value.ok_or(USAGE)?.to_owned()),
            "--fps" | "--encoder" | "--lead" => {
                required()?;
            }
            "--on" | "--at" | "--id" | "--json" | "--trace" | "--notify" | "--no-sound" => {}
            _ if !word.starts_with("--") => {}
            _ => return Err(USAGE.into()),
        }
    }
    match source {
        Some(("--window", id)) if display.is_none() => {
            let id = id.parse::<u64>().map_err(|_| format!("{id} isn't a window's number"))?;
            Ok(What { display: None, source: Source::Window { id, app_id: String::new(), title: String::new() }, title: titled.unwrap_or_else(|| format!("Window {id}")), sound: true, screen: None })
        }
        Some(("--screen", name)) if display.is_none() => {
            let (display, sound) = agent_screen(name).ok_or_else(|| format!("no agent screen {name} is running (olo-screen list says which are)"))?;
            Ok(What { display: Some(display), source: Source::Output(None), title: titled.unwrap_or_else(|| format!("Agent screen {name}")), sound, screen: Some(name.to_owned()) })
        }
        Some(("--workspace", n)) => {
            let n = n.parse::<u32>().ok().filter(|n| *n >= 1).ok_or("--workspace is a number from 1")?;
            let title = titled.unwrap_or_else(|| format!("Workspace {n}"));
            Ok(What { display: None, source: Source::Workspace { output: display, index: n - 1 }, title, sound: true, screen: None })
        }
        None => {
            let title = titled.unwrap_or_else(|| display.as_ref().map_or_else(|| "The screen".to_owned(), |d| format!("Display {d}")));
            Ok(What { display: None, source: Source::Output(display), title, sound: true, screen: None })
        }
        _ => Err(USAGE.into()),
    }
}

/// Whose sound goes with what's shown: a window's app's, an agent
/// screen's programs', else the computer's. None: a window app_server
/// doesn't know the process of.
fn whose(what: &What, capture: &Capture) -> Option<sound::Whose> {
    if let Some(name) = &what.screen {
        return Some(sound::Whose::Screen(name.clone()));
    }
    match what.source {
        // (By the window captured: after a reload it has another number.)
        Source::Window { .. } => window_pid(capture.name().strip_prefix("olo-")?.parse().ok()?).map(sound::Whose::Process),
        _ => Some(sound::Whose::Computer),
    }
}

/// The process window `id` is of, as app_server knows it.
fn window_pid(id: u64) -> Option<u32> {
    let mut c = olo_protocol::Client::connect().ok()?;
    let Ok(olo_protocol::Reply::Windows { windows }) = c.request(&olo_protocol::Request::ListWindows) else { return None };
    windows.iter().find(|w| w.id == id)?.pid.and_then(|p| u32::try_from(p).ok())
}

/// The sound shown with a picture: moved to the TV's output of its own
/// (`sound`), or, where that can't be (no PipeWire; a window whose
/// process isn't known), the computer's as it plays, recorded from the
/// default output's monitor (heard here and on the TV).
enum Heard {
    Tv(sound::TvSound),
    Both(#[allow(dead_code)] olo_system::recording::Capture),
}

/// Samples as the receiver takes them, sent (silence while paused).
fn feed(mirror: Arc<dyn Shows>) -> impl FnMut(&[f32], Instant) + Send + 'static {
    let mut pcm: Vec<i16> = Vec::with_capacity(1024);
    move |samples: &[f32], at: Instant| {
        pcm.clear();
        let paused = PAUSED.load(SeqCst);
        pcm.extend(samples.iter().map(|s| if paused { 0 } else { (s.clamp(-1.0, 1.0) * 32767.0) as i16 }));
        mirror.sound(&pcm, at);
    }
}

/// A pipe signals and the receiver's end write to, waking the capture's
/// wait.
struct Wake {
    read: OwnedFd,
    write: RawFd,
}

impl Wake {
    fn new() -> Result<Wake, String> {
        let mut fds = [0; 2];
        // SAFETY: pipe2 into two ints; the read end is ours from here on
        // (the write end lives as long as the program: signals write it).
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(Wake { read: unsafe { OwnedFd::from_raw_fd(fds[0]) }, write: fds[1] })
    }

    fn poker(&self) -> impl Fn() + Send + Sync + Clone + 'static {
        let fd = self.write;
        move || {
            // SAFETY: a byte to our pipe's write end (full: it's awake anyway).
            unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        // SAFETY: reading our own non-blocking pipe.
        while unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }
}

/// Wait on the capture's connection and the wake pipe, `at_most` (None:
/// till one of them).
fn wait(conn: RawFd, wake: RawFd, at_most: Option<Duration>) {
    let mut fds = [libc::pollfd { fd: conn, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 }];
    let ms = at_most.map_or(-1, |d| d.as_millis().clamp(1, i32::MAX as u128) as i32);
    // SAFETY: poll on two pollfds of ours.
    unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
}

/// How long after app_server ends a capture the connection is waited on
/// to say whether app_server is going (a reload: shown again once it's
/// back) or only what was shown went (a window closed: the end).
const GONE_AFTER: Duration = Duration::from_secs(2);

/// The capture again once app_server is back (a reload takes a second or
/// two; windows come back a little later): tried every quarter second
/// for half a minute, or until stopped. Fitted to the receiver's screen
/// again.
fn reconnect(old: &Capture, display: Option<&str>, screen: Screen, wake: &Wake) -> Result<Capture, String> {
    let source = old.again();
    source.check_retry()?;
    let until = Instant::now() + Duration::from_secs(30);
    let mut why = String::from("stopped");
    while Instant::now() < until && !STOP.load(SeqCst) {
        wait(-1, wake.read.as_raw_fd(), Some(Duration::from_millis(250)));
        wake.drain();
        if STOP.load(SeqCst) {
            break;
        }
        // (This display's by its direct socket, as at first.)
        let opened = match display {
            Some(display) => Capture::on(Some(display), &source, true),
            None => Capture::new(&source, true),
        };
        match opened {
            Ok(mut c) => {
                let _ = c.fit(screen.most().0, screen.most().1);
                return Ok(c);
            }
            Err(e) => why = e,
        }
    }
    Err(format!("the shared source did not return after the reload ({why})"))
}

/// A frame waiting for the encoder: its rows (or, lent, its buffer on
/// the GPU), and when it was captured.
struct Waiting {
    data: Vec<u8>,
    lent: Option<olo_capture::Lent>,
    width: u32,
    height: u32,
    at: Instant,
}

/// The frame waiting, and a buffer the encoder is done with.
#[derive(Default)]
struct Held {
    waiting: Option<Waiting>,
    spare: Option<Vec<u8>>,
}

type Slot = Arc<(Mutex<Held>, Condvar)>;

/// Keep the words of a receiver name together. In particular, if
/// --title takes "--window" as its text, a following 42 cannot be
/// part of the name. That would share the first display.
fn receiver(args: &[String]) -> Result<(Target<'_>, String), String> {
    let target = super::target(args)?;
    let mut words = Vec::new();
    let mut finished = false;
    for (word, value) in arguments(args) {
        if word.starts_with("--") {
            finished |= !words.is_empty() || (word == "--title" && value.is_some_and(|title| title.starts_with("--")));
        } else if finished || word.trim().is_empty() {
            return Err(USAGE.into());
        } else {
            words.push(word);
        }
    }
    let name = match (target.on, words.is_empty()) {
        (Some(key), true) => key.to_owned(),
        (None, false) => words.join(" "),
        _ => return Err(USAGE.into()),
    };
    Ok((target, name))
}

pub fn show(args: &[String], tell: impl FnOnce(&str, &str, &str)) -> Result<(), String> {
    let (result, on) = match receiver(args) {
        Ok((target, name)) => (shown(args, &name, &target), target.on),
        Err(why) => (Err(why), None),
    };
    report(args, on, result, tell)
}

fn report(args: &[String], on: Option<&str>, result: Result<(), String>, tell: impl FnOnce(&str, &str, &str)) -> Result<(), String> {
    if flag(args, "--notify")
        && let Err(why) = &result
    {
        let receiver = on.map(|key| called(&kept::all(), key));
        let title = what_of(args).map(|w| w.title).unwrap_or_else(|_| "it".into());
        tell(receiver.as_deref().unwrap_or("The receiver"), &title, why);
    }
    result
}

fn shown(args: &[String], receiver: &str, target: &Target<'_>) -> Result<(), String> {
    let (trace, json) = (flag(args, "--trace"), flag(args, "--json"));
    let what = what_of(args)?;
    let with_sound = what.sound && !flag(args, "--no-sound");
    let fps_asked = option(args, "--fps").map(|f| f.parse::<u32>().map_err(|_| format!("{f} isn't a number of frames a second"))).transpose()?.map(|f| f.clamp(1, 120));
    let choice = match option(args, "--encoder") {
        Some(e) => olo_video::Choice::parse(e).ok_or("--encoder is auto, vaapi, nvidia or cpu")?,
        None => olo_video::Choice::Auto,
    };
    let lead = option(args, "--lead").map(|ms| ms.parse::<u64>().map(Duration::from_millis).map_err(|_| format!("{ms} isn't milliseconds"))).transpose()?;
    let found = find(receiver, target, false)?;
    let name = found.name.clone();
    let proof = super::proof(&found)?;
    if found.blind {
        return Err(format!("{name} has no screen: it plays sound only"));
    }

    // Signals, blocked in every thread (made after this) and read from a
    // file ([`told`]). A thread of their own waits for them: stop, pause,
    // go on, each waking the capture's wait.
    let wake = Wake::new()?;
    let poke = wake.poker();
    // SAFETY: a set of ours, and the file made for it, which is ours.
    let signals = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGUSR1, libc::SIGUSR2] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        OwnedFd::from_raw_fd(fd)
    };
    SIGNALS.get_or_init(|| signals);
    let (pid, started) = (std::process::id(), airplay::now_ms() / 1000);
    let _orders = Orders::listen(pid, started).map_err(|e| format!("couldn't open the live screen controls: {e}"))?;
    {
        let poke = poke.clone();
        std::thread::spawn(move || {
            loop {
                wait_for_control();
                poke();
            }
        });
    }

    // What's shown, first: a window that isn't there is said before the
    // receiver is woken.
    // (On this display, by its direct socket, as `Capture::new` finds it.)
    let mut capture = match &what.display {
        Some(display) => Capture::on(Some(display), &what.source, true)?,
        None => Capture::new(&what.source, true)?,
    };
    let ended = {
        let poke = poke.clone();
        Arc::new(poke) as Arc<dyn Fn() + Send + Sync>
    };
    // The receiver's volume: the computer's (followed as it changes:
    // `sound`).
    let volume = if with_sound { olo_system::audio::volume().map_or(1.0, |v| if v.muted { 0.0 } else { v.level }) } else { 1.0 };
    // (The encoder's worker, waiting for room at the receiver, is woken
    // when there is.)
    let slot: Slot = Arc::default();
    let ready = {
        let slot = slot.clone();
        Arc::new(move || {
            let _held = slot.0.lock().unwrap_or_else(|e| e.into_inner());
            slot.1.notify_one();
        }) as Arc<dyn Fn() + Send + Sync>
    };
    let options = Options { name: our_name(), sound: with_sound, lead, ended: Some(ended), ready: Some(ready), trace: trace.then(tracer), volume, ..Options::default() };
    let mirror: Arc<dyn Shows> = match &proof {
        Some(Proof::Older(credentials)) => {
            let live = older::live::Live::begin(found.at, credentials, &options).map_err(|e| e.to_string())?;
            if let Some(why) = live.silent() {
                eprintln!("olo-airplay: showing without sound: {why}");
            }
            Arc::new(live)
        }
        Some(Proof::HomeKit(credentials)) => Arc::new(Mirror::begin(found.at, credentials, found.features, &found.version, &options).map_err(|e| e.to_string())?),
        None => Arc::new(cast::mirror::Mirror::begin(found.at, &options).map_err(|e| e.to_string())?),
    };
    let (screen, lead_ms, sounds) = (mirror.screen(), mirror.lead().as_millis() as u64, mirror.sounds().is_some());
    // Frames the receiver's size, made so by app_server as it draws them
    // (on the GPU), not shrunk here each frame (an older app_server: here).
    let (most_wide, most_high) = screen.most();
    match capture.fit(most_wide, most_high) {
        Ok(true) if trace => eprintln!("  frames fitted to {most_wide}×{most_high} by app_server"),
        Ok(_) => {}
        Err(e) => eprintln!("olo-airplay: frames made smaller here: {e}"),
    }
    let say = |state: &str, why: Option<&str>| {
        if json {
            println!("{}", serde_json::json!({ "state": state, "receiver": name, "what": what.title, "screen": screen, "lead_ms": lead_ms, "sound": sounds, "why": why }));
        } else {
            match state {
                "showing" => println!(
                    "Showing {} on {name}{}.",
                    what.title,
                    if !sounds {
                        ""
                    } else if matches!(what.source, Source::Output(_) | Source::Workspace { .. }) && what.screen.is_none() {
                        ", with the computer's sound"
                    } else {
                        ", with its sound"
                    }
                ),
                "paused" => println!("Paused: {name} shows the last picture."),
                "stopped" => println!("Stopped."),
                _ => println!("{name} stopped showing it{}.", why.map(|w| format!(": {w}")).unwrap_or_default()),
            }
        }
    };
    let publish = |paused: bool| {
        let p = Playing {
            pid,
            receiver: name.clone(),
            speaks: found.speaks,
            receiver_id: found.says(target),
            title: what.title.clone(),
            path: None,
            state: if paused { "paused" } else { "showing" }.into(),
            position: None,
            duration: None,
            rate: if paused { 0.0 } else { 1.0 },
            as_of: airplay::now_ms(),
            started,
            screen: Some((screen.width, screen.height)),
            live: true,
            source: Some(if what.screen.is_some() { airplay::LiveSource::AgentScreen } else { airplay::LiveSource::Desktop }),
        };
        p.write().map_err(|e| format!("couldn't publish the live screen status: {e}"))
    };
    let mut conn = capture.fd()?;
    struct Published(u32, u64);
    impl Drop for Published {
        fn drop(&mut self) {
            airplay::unpublish(self.0, self.1);
        }
    }
    publish(false)?;
    let published = Published(pid, started);
    if what.screen.is_none() {
        olo_kit_base::notify::before_sharing()?;
    }

    // The encoder's worker, on the GPU that draws the frames if it can
    // (they're lent to it then, never copied).
    let fps = Arc::new(AtomicU32::new(fps_asked.unwrap_or(30).min(screen.fps)));
    let drawn_on = capture.render_device();
    let prime = Arc::new(AtomicU64::new(0));
    let worker = {
        let (slot, mirror, fps, poke, prime) = (slot.clone(), mirror.clone(), fps.clone(), poke.clone(), prime.clone());
        std::thread::Builder::new()
            .name("airplay encoder".into())
            .spawn(move || {
                // Wake capture even if the encoder unwinds. The caller
                // collects its result after it stops feeding the worker.
                struct Done<'a>(&'a dyn Fn());
                impl Drop for Done<'_> {
                    fn drop(&mut self) {
                        STOP.store(true, SeqCst);
                        (self.0)();
                    }
                }
                let _done = Done(&poke);
                encode(&slot, &*mirror, screen, (choice, drawn_on), fps_asked, &fps, &prime, &poke, trace)
            })
            .map_err(|e| e.to_string())?
    };

    // Anyone acting on the first line must be able to stop this showing.
    say("showing", None);

    // The sound, as it comes: on the TV only, else the computer's as it
    // plays (silence while paused).
    let sound = if let Some(rate) = mirror.sounds() {
        let tv = match whose(&what, &capture) {
            Some(w) => {
                let told = mirror.clone();
                let called = format!("{name} ({})", if found.speaks == Speaks::Cast { "Chromecast" } else { "AirPlay" });
                sound::TvSound::start(called, w, rate, trace, volume, move |level| told.set_volume(level), feed(mirror.clone()))
                    .map_err(|e| eprintln!("olo-airplay: the computer's sound as it plays, here and on the TV: {e}"))
                    .ok()
            }
            None => None,
        };
        match tv {
            Some(tv) => Some(Heard::Tv(tv)),
            None => {
                let mut fed = feed(mirror.clone());
                let got = move |samples: &[f32]| fed(samples, Instant::now() - Duration::from_secs_f64(samples.len() as f64 / 2.0 / f64::from(rate)));
                match olo_system::recording::Capture::start_as(Some(olo_system::recording::COMPUTER), 2, rate, 10, "AirPlay", got) {
                    Ok(c) => Some(Heard::Both(c)),
                    Err(e) => {
                        eprintln!("olo-airplay: showing without sound: {e}");
                        None
                    }
                }
            }
        }
    } else {
        None
    };

    // Frames, as they come.
    let mut asked_at: Option<Instant> = None;
    // Whether it's paused, by how often it was told.
    let (mut paused, mut times) = (false, 0);
    // app_server went (a reload, an upgrade: it comes back), and when it
    // ended the capture (what was shown went, or app_server is going,
    // which the connection soon says).
    let mut lost = false;
    let mut stopped_at: Option<Instant> = None;
    // Frames lent to the encoder (its GPU's, at the receiver's size).
    let mut lending = false;
    let result: Result<Option<String>, String> = (|| {
        loop {
            wake.drain();
            let now = told();
            if STOP.load(SeqCst) || mirror.end_reason().is_some() {
                return Ok(None);
            }
            let afresh = AFRESH.swap(false, SeqCst);
            if lost || afresh {
                // The receiver keeps the last picture meanwhile.
                if lost {
                    eprintln!("olo-airplay: app_server went away; showing again once it's back");
                }
                let again = match reconnect(&capture, what.display.as_deref(), screen, &wake) {
                    Ok(again) => again,
                    Err(_) if STOP.load(SeqCst) => return Ok(None),
                    Err(why) => return Err(why),
                };
                capture = again;
                conn = capture.fd()?;
                // (A window's app may be another process now.)
                if let (Some(Heard::Tv(tv)), Some(w)) = (&sound, whose(&what, &capture)) {
                    tv.follow(w);
                }
                (lost, stopped_at, asked_at, lending) = (false, None, None, false);
                if trace {
                    eprintln!("  capturing {} again", capture.name());
                }
                continue;
            }
            if capture.stopped() {
                let since = *stopped_at.get_or_insert_with(Instant::now);
                let left = GONE_AFTER.saturating_sub(since.elapsed());
                if left.is_zero() {
                    return Ok(Some("what was shown went away".into()));
                }
                wait(conn.as_raw_fd(), wake.read.as_raw_fd(), Some(left));
                lost = capture.poll().is_err();
                continue;
            }
            if now != times {
                times = now;
                let was = std::mem::replace(&mut paused, !now.is_multiple_of(2));
                if paused != was {
                    if let Some(Heard::Tv(tv)) = &sound {
                        tv.pause(paused);
                    }
                    publish(paused)?;
                    say(if paused { "paused" } else { "showing" }, None);
                }
                // (What waits for the encoder is from before.)
                slot.0.lock().unwrap_or_else(|e| e.into_inner()).waiting = None;
                asked_at = None;
                if !paused {
                    // Begun again: the screen as it is now, at once. (The
                    // next frame of the same capture comes only once
                    // something changes, and one asked for before may be
                    // of what the person paused to do.)
                    lost = capture.anew().is_err();
                    continue;
                }
            }
            if paused {
                wait(conn.as_raw_fd(), wake.read.as_raw_fd(), None);
                lost = capture.poll().is_err();
                continue;
            }
            // Frames lent from the next asked for, if the encoder is on the
            // GPU they're drawn on; copied again if it can't take them.
            let lend = prime.load(SeqCst);
            if lend != 0 && Some(lend) == capture.render_device() && !lending {
                capture.lend_frames(Some(olo_video::vaapi::imports));
                lending = true;
            } else if lend == 0 && lending {
                capture.lend_frames(None);
                lending = false;
            }
            // Ask for the next once its time has come, then wait for it.
            if !capture.waiting() {
                let every = Duration::from_secs_f64(1.0 / f64::from(fps.load(SeqCst).max(1)));
                let due = asked_at.map_or(Duration::ZERO, |a| (a + every).saturating_duration_since(Instant::now()));
                if due > Duration::ZERO {
                    wait(conn.as_raw_fd(), wake.read.as_raw_fd(), Some(due));
                    continue;
                }
                if capture.request().is_err() {
                    lost = true;
                    continue;
                }
                asked_at = Some(Instant::now());
            }
            wait(conn.as_raw_fd(), wake.read.as_raw_fd(), None);
            match capture.poll() {
                Err(_) => lost = true,
                // (Told to pause while this was on its way: it may show
                // what came after, so it's let go, though it was told to
                // go on again since.)
                Ok(Some(Ok(()))) if told() != times => {}
                Ok(Some(Ok(()))) => {
                    let at = Instant::now();
                    let Some((w, h)) = capture.frame_size() else { continue };
                    // Lent as it is when it's the receiver's size (app_server
                    // fitted it) and shape, else copied.
                    let lent = if lending && screen.fit(w, h) == (w, h) && screen.canvas(w, h) == (w, h) { capture.lend() } else { None };
                    let (m, cv) = &*slot;
                    let mut held = m.lock().unwrap_or_else(|e| e.into_inner());
                    // (A buffer used again: one the encoder didn't get to,
                    // or one it's done with.)
                    let mut data = held.waiting.take().map(|w| w.data).filter(|d| d.capacity() > 0).or_else(|| held.spare.take()).unwrap_or_default();
                    if lent.is_none() {
                        data.resize(w as usize * h as usize * 4, 0);
                        capture.copy_into(&mut data, w as usize * 4)?;
                    } else if held.spare.is_none() {
                        held.spare = Some(std::mem::take(&mut data));
                    }
                    held.waiting = Some(Waiting { data, lent, width: w, height: h, at });
                    cv.notify_one();
                }
                Ok(_) => {}
            }
        }
    })();
    {
        // (With the slot held: the encoder's thread looks whether to stop
        // and then waits, and told in between it would wait for ever.)
        let _held = slot.0.lock().unwrap_or_else(|e| e.into_inner());
        STOP.store(true, SeqCst);
        slot.1.notify_all();
    }
    drop(sound);
    let encoded = worker.join();
    let reason = mirror.end_reason();
    drop(mirror);
    drop(published);
    match outcome(result, reason, encoded) {
        Ok(None) => {
            say("stopped", None);
            Ok(())
        }
        Ok(Some(why)) => {
            say("ended", Some(&why));
            Ok(())
        }
        Err(why) => {
            if json {
                say("failed", Some(&why));
            }
            Err(why)
        }
    }
}

// A final write can fail because the receiver already stopped. Use its
// reason in that case. Otherwise the encoder's own error must reach --notify.
fn outcome(capture: Result<Option<String>, String>, reason: Option<End>, encoded: std::thread::Result<Result<(), String>>) -> Result<Option<String>, String> {
    let source = capture?;
    match reason {
        Some(End::Failed(why)) => Err(why),
        Some(End::Stopped(why)) => Ok(Some(why)),
        None => {
            encoded.map_err(|_| "the video encoder stopped unexpectedly")??;
            Ok(source)
        }
    }
}

/// The encoder: as asked (`choice`); asked for none, VA-API's where it
/// encodes on the GPU frames are drawn on (`drawn_on`, a render node's
/// device number), else `Auto`'s. As fine as the bits the receiver takes
/// allow (`bits` a second).
fn encoder_for((vw, vh): (u32, u32), fps: u32, bits: Option<u32>, (choice, drawn_on): (olo_video::Choice, Option<u64>)) -> Result<olo_video::Encoder, String> {
    use olo_video::{Choice, Codec, Encoder};
    let open = |choice| match bits {
        Some(most) => Encoder::at_most(vw, vh, fps, choice, most),
        None => Encoder::new(vw, vh, fps, choice, Codec::H264),
    };
    if choice == Choice::Auto
        && let Some(gpu) = drawn_on
        && let Ok(e) = open(Choice::Vaapi)
        && e.prime_device() == Some(gpu)
    {
        return Ok(e);
    }
    open(choice)
}

/// A picture of `size` put in the middle of a black one of `canvas`
/// (four bytes a pixel, packed), kept in `out` from one to the next.
fn centred(out: &mut Vec<u8>, last: &mut (u32, u32), data: &[u8], stride: usize, size: (u32, u32), canvas: (u32, u32)) {
    let (row, wide) = (size.0 as usize * 4, canvas.0 as usize * 4);
    if out.len() != wide * canvas.1 as usize || *last != size {
        out.clear();
        out.resize(wide * canvas.1 as usize, 0);
        *last = size;
    }
    let (left, top) = ((canvas.0 - size.0) as usize / 2 * 4, (canvas.1 - size.1) as usize / 2);
    for (to, from) in out.chunks_exact_mut(wide).skip(top).zip(data.chunks(stride)).take(size.1 as usize) {
        to[left..left + row].copy_from_slice(&from[..row]);
    }
}

/// With --trace: 120 frames' times (resize, encode, captured to sent),
/// said as medians and 95th percentiles, then forgotten.
fn say_timings(t: &mut Vec<[f64; 3]>) {
    let median = |i: usize| {
        let mut v: Vec<f64> = t.iter().map(|s| s[i] * 1000.0).collect();
        v.sort_by(f64::total_cmp);
        (v[v.len() / 2], v[v.len() * 95 / 100])
    };
    let (r, c, l) = (median(0), median(1), median(2));
    eprintln!("  frames: resize {:.1} ms (95%: {:.1}), encode {:.1} ms ({:.1}), captured to sent {:.1} ms ({:.1})", r.0, r.1, c.0, c.1, l.0, l.1);
    t.clear();
}

/// The encoder's worker: each frame made the receiver's size, encoded
/// and sent, until stopped (the last one again where the receiver wants
/// that: [`Shows::again`], [`Shows::wants_key`]); `prime` set to the GPU
/// it encodes frames in that GPU's memory on (0: none, or it took none:
/// `poke` wakes who captures then, for one to copy).
/// An error: no encoder, or the receiver gone.
#[allow(clippy::too_many_arguments)]
fn encode(
    slot: &Slot,
    mirror: &dyn Shows,
    screen: Screen,
    choice: (olo_video::Choice, Option<u64>),
    fps_asked: Option<u32>,
    fps: &AtomicU32,
    prime: &AtomicU64,
    poke: &dyn Fn(),
    trace: bool,
) -> Result<(), String> {
    use fast_image_resize::{
        PixelType, ResizeAlg, ResizeOptions, Resizer,
        images::{Image, ImageRef},
    };
    let mut encoder: Option<olo_video::Encoder> = None;
    let mut coded = false;
    let mut resizer = Resizer::new();
    let mut small: Option<Image<'static>> = None;
    // (With --trace: how long each frame takes, every 120.)
    let mut timings: Option<Vec<[f64; 3]>> = trace.then(Vec::new);
    // (Where the receiver wants every picture in one shape.)
    let (mut canvas, mut placed) = (Vec::new(), (0, 0));
    let mut last = Instant::now();
    loop {
        let next = {
            let (m, cv) = &**slot;
            let mut held = m.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if STOP.load(SeqCst) {
                    return Ok(());
                }
                // (No room at the receiver: the newest frame waits, and
                // the receiver's news wakes this.)
                let mut wait = None;
                if mirror.room(Instant::now()) {
                    if let Some(frame) = held.waiting.take() {
                        break Some(frame);
                    }
                    // (An encoder that has made none has none to repeat.)
                    if coded {
                        wait = mirror.again().map(|every| every.saturating_sub(last.elapsed()));
                        if mirror.wants_key() || wait.is_some_and(|w| w.is_zero()) {
                            break None;
                        }
                    }
                }
                held = match wait {
                    Some(wait) => cv.wait_timeout(held, wait).unwrap_or_else(|e| e.into_inner()).0,
                    None => cv.wait(held).unwrap_or_else(|e| e.into_inner()),
                };
            }
        };
        let started = Instant::now();
        last = started;
        if let Some(e) = encoder.as_mut().filter(|_| mirror.wants_key()) {
            e.key_next();
        }
        let Some(mut frame) = next else {
            // The last picture, again.
            if let Some(e) = &mut encoder {
                let (annex_b, key) = e.again()?;
                mirror.show(&annex_b, key, e.size(), started)?;
            }
            continue;
        };
        let (vw, vh) = screen.fit(frame.width, frame.height);
        let size = screen.canvas(vw, vh);
        if encoder.as_ref().is_none_or(|e| e.size() != size) {
            // (A window that changed size: an encoder for its new size, its
            // first picture a key frame, the receiver told the new sets.)
            let wanted = fps_asked.unwrap_or(60).min(screen.fps);
            // (The one before let go first: a GPU's encoder is one at a time.)
            drop(encoder.take());
            let e = encoder_for(size, wanted, screen.bits, choice)?;
            // (The processor keeps up with fewer.)
            let rate = if e.choice() == olo_video::Choice::Cpu { fps_asked.unwrap_or(30).min(wanted) } else { wanted };
            fps.store(rate, SeqCst);
            prime.store(e.prime_device().unwrap_or(0), SeqCst);
            let lent = if e.prime_device().is_some_and(|d| Some(d) == choice.1) { ", frames lent from the GPU" } else { "" };
            eprintln!("olo-airplay: {}×{} at up to {rate} a second, encoded on {}{lent}", size.0, size.1, e.name());
            (encoder, coded) = (Some(e), false);
        }
        let e = encoder.as_mut().expect("made above");
        // A frame lent: encoded where it is (made NV12 by the GPU), given
        // back at once. One the encoder can't take: dropped, and the next
        // ones copied.
        if let Some(lent) = frame.lent.take() {
            let picture =
                olo_video::vaapi::Prime { key: lent.key, fd: lent.fd(), modifier: lent.modifier, offset: lent.offset, pitch: lent.pitch, size: lent.size, width: lent.width, height: lent.height };
            let made = e.encode_prime(&picture);
            drop(lent);
            let encoded = Instant::now();
            match made {
                Ok((annex_b, key)) => {
                    coded = true;
                    mirror.show(&annex_b, key, size, frame.at)?;
                    if let Some(t) = timings.as_mut() {
                        t.push([0.0, (encoded - started).as_secs_f64(), (encoded - frame.at).as_secs_f64()]);
                    }
                }
                Err(why) => {
                    eprintln!("olo-airplay: the encoder took no frame from the GPU ({why}): copying them");
                    prime.store(0, SeqCst);
                    AFRESH.store(true, SeqCst);
                    poke();
                }
            }
            if let Some(t) = timings.as_mut().filter(|t| t.len() == 120) {
                say_timings(t);
            }
            if frame.data.capacity() > 0 {
                slot.0.lock().unwrap_or_else(|e| e.into_inner()).spare.get_or_insert(frame.data);
            }
            continue;
        }
        let (data, stride): (&[u8], usize) = if (vw, vh) == (frame.width, frame.height) {
            (&frame.data, frame.width as usize * 4)
        } else {
            let src = ImageRef::new(frame.width, frame.height, &frame.data, PixelType::U8x4).map_err(|e| e.to_string())?;
            let dst = small.get_or_insert_with(|| Image::new(vw, vh, PixelType::U8x4));
            if (dst.width(), dst.height()) != (vw, vh) {
                *dst = Image::new(vw, vh, PixelType::U8x4);
            }
            // (BGRx: the fourth byte isn't alpha, and may be 0. Weighed as
            // alpha, every pixel came out black.)
            let how = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear)).use_alpha(false);
            resizer.resize(&src, dst, &how).map_err(|e| e.to_string())?;
            (dst.buffer(), vw as usize * 4)
        };
        let (data, stride) = if size == (vw, vh) {
            (data, stride)
        } else {
            centred(&mut canvas, &mut placed, data, stride, (vw, vh), size);
            (&canvas[..], size.0 as usize * 4)
        };
        let resized = Instant::now();
        let (annex_b, key) = e.encode(data, stride, olo_video::Order::Bgra)?;
        coded = true;
        let encoded = Instant::now();
        mirror.show(&annex_b, key, size, frame.at)?;
        if let Some(t) = timings.as_mut() {
            t.push([(resized - started).as_secs_f64(), (encoded - resized).as_secs_f64(), (encoded - frame.at).as_secs_f64()]);
            if t.len() == 120 {
                say_timings(t);
            }
        }
        // (Its buffer back, for the next frame.)
        slot.0.lock().unwrap_or_else(|e| e.into_inner()).spare = Some(frame.data);
    }
}

#[cfg(test)]
#[path = "../../../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(test)]
#[path = "../../../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_show_keeps_the_order_of_pause_and_resume() {
        use std::{
            os::unix::{fs::symlink, process::CommandExt as _},
            process::Command,
        };

        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let run = test_invocation::Invocation { marker: "OLO_TEST_SHOW_ORDER", test, args: &["--exact", test, "--nocapture"] };
        // SAFETY: initialize the mask here. Only the isolated child blocks signals.
        let set = unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::sigaddset(&mut set, libc::SIGUSR2);
            libc::sigaddset(&mut set, libc::SIGTERM);
            set
        };
        if !run.is_child() {
            let dir = tempfile::tempdir().unwrap();
            let play = dir.path().join("olo-airplay");
            symlink(std::env::current_exe().unwrap(), &play).unwrap();
            let mut command = Command::new(play);
            command.env_clear().current_dir(dir.path()).env("OLO_AIRPLAY_DIR", dir.path()).env("HOME", dir.path());
            // SAFETY: sigprocmask is async-signal-safe. Every thread libtest
            // starts in this child inherits the mask.
            unsafe {
                command.pre_exec(move || if libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) });
            }
            let mut child = run.prepare(&mut command).spawn().unwrap();
            assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(5)).success());
            assert!(dir.path().join("checked").exists());
            return;
        }
        let pid = std::process::id();
        assert_eq!(airplay::dir(), std::env::current_dir().unwrap());
        assert!(airplay::alive(pid));
        // SAFETY: this process owns the new descriptor and reads only its own signals.
        unsafe {
            let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            assert!(fd >= 0);
            SIGNALS.set(OwnedFd::from_raw_fd(fd)).unwrap();
        }
        let play: Playing = serde_json::from_value(serde_json::json!({
            "pid": pid, "receiver": "Room", "title": "Window", "state": "showing", "started": 1, "live": true
        }))
        .unwrap();
        play.write().unwrap();
        let tell = |signal| super::super::tell_plays(&["--pid".into(), pid.to_string()], signal).unwrap();

        // A controller still reaches an earlier show.
        tell(libc::SIGUSR1);
        assert_eq!(told(), 1);
        tell(libc::SIGUSR2);
        assert_eq!(told(), 2);

        // A stale file or link must neither take the command nor trigger
        // the fallback for an older show.
        let path = orders_path(pid, play.started);
        std::fs::write(&path, b"kept").unwrap();
        assert!(order(&play, libc::SIGUSR1).is_err());
        assert!(Orders::listen(pid, play.started).is_err());
        std::fs::rename(&path, "file").unwrap();
        symlink("file", &path).unwrap();
        assert!(order(&play, libc::SIGUSR1).is_err());
        assert_eq!(std::fs::read("file").unwrap(), b"kept");
        std::fs::remove_file(&path).unwrap();
        let orders = Orders::listen(pid, play.started).unwrap();
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(Orders::listen(pid, play.started + 1).is_err());
        assert!(!orders_path(pid, play.started + 1).exists(), "failed setup left a pipe behind");
        let stale = Playing { started: play.started - 1, ..play.clone() };
        assert!(order(&stale, libc::SIGUSR1).is_err());

        // All three requests arrive before capture can read the first one.
        tell(libc::SIGUSR1);
        tell(libc::SIGUSR2);
        tell(libc::SIGUSR1);
        wait_for_control();
        assert_eq!(told(), 5, "the last Pause left the screen visible");
        // A controller from before the upgrade can still resume this show.
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGUSR2) }, 0);
        assert_eq!(told() % 2, 0);
        tell(libc::SIGTERM);
        wait_for_control();
        assert!(STOP.load(SeqCst));
        drop(orders);
        assert!(!path.exists());
        std::fs::write("checked", []).unwrap();
    }

    #[test]
    fn show_keeps_the_receiver_name_and_literal_title() {
        for title in ["--at", "--id", "--window"] {
            let args = ["--json", "Living", "Room", "--at", "cast:127.0.0.1:8009", "--title", title].map(String::from);
            let (target, name) = receiver(&args).unwrap();
            assert_eq!(name, "Living Room");
            assert_eq!(target.at, Some("cast:127.0.0.1:8009"));
            assert_eq!(what_of(&args).unwrap().title, title);
        }
    }

    #[test]
    fn show_notifies_once_for_failures_and_stays_quiet_on_stop() {
        let args = ["--notify", "--no-sound"].map(String::from);
        for (reason, encoded, expected) in [
            (None, Ok(()), None),
            (Some(End::Stopped("another film".into())), Err("last write".into()), None),
            (Some(End::Failed("no playlist request".into())), Ok(()), Some("no playlist request")),
            (Some(End::Failed("sound stopped".into())), Err("last write".into()), Some("sound stopped")),
            (None, Err("late key frame".into()), Some("late key frame")),
            (None, Err("storage full".into()), Some("storage full")),
        ] {
            let result = outcome(Ok(None), reason, Ok(encoded)).map(|_| ());
            let mut told = None;
            let result = report(&args, None, result, |_, _, why| told = Some(why.to_owned()));
            assert_eq!(result.err().as_deref(), expected);
            assert_eq!(told.as_deref(), expected);
        }
    }

    #[test]
    fn show_notifies_on_bad_receiver_arguments() {
        for words in [["--notify", "--on", "cast:Den", "--at"], ["--notify", "--on", "cast:Den", "extra"], ["--on", "cast:Den", "--at", "--notify"]] {
            let args = words.map(String::from);
            let mut notified = false;
            let result = show(&args, |receiver, _, why| {
                assert_eq!(receiver, "The receiver");
                assert_eq!(why, USAGE);
                notified = true;
            });
            assert_eq!(result.unwrap_err(), USAGE);
            assert!(notified, "{args:?}");
        }
        let args = ["--on", "cast:Den", "--title", "--notify", "--at"].map(String::from);
        assert_eq!(show(&args, |_, _, _| panic!("--notify is the title")).unwrap_err(), USAGE);
    }

    #[test]
    fn a_picture_in_the_middle_of_a_black_one() {
        let (mut out, mut last) = (vec![7; 8], (0, 0));
        // 2 × 2, its rows twelve bytes apart, in 6 × 2; then a 4 × 1 one
        // in 4 × 4, none of the last one left around it.
        let px = |n: u8| [n; 4];
        let data = [px(1), px(2), px(9), px(3), px(4), px(9)].concat();
        centred(&mut out, &mut last, &data, 12, (2, 2), (6, 2));
        assert_eq!(out, [px(0), px(0), px(1), px(2), px(0), px(0), px(0), px(0), px(3), px(4), px(0), px(0)].concat());
        centred(&mut out, &mut last, &[px(5); 4].concat(), 16, (4, 1), (4, 4));
        assert_eq!(out, [[px(0); 4].concat(), [px(5); 4].concat(), [px(0); 8].concat()].concat());
    }
}
