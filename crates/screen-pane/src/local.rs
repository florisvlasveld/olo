//! [`LocalScreenSource`]: [`ScreenSource`] backed by local headless Olo
//! screens (`olo-session`).
//!
//! Live shows the screen's own frames as it draws them, never copied:
//! its app_server captures each into one of a few dmabufs on the GPU
//! (`olo_capture::live`), and the person's compositor shows that over
//! the pane (`Painter::place_external`), at the screen's frame rate
//! with nothing read back. Where the two can't share dmabufs it takes a
//! picture instead when the screen has drawn something new (its
//! app_server says so, `EventKind::Painted`), at most eight a second.
//! Either way a screen at rest costs nothing to watch. Frames come
//! through a worker, input goes out through another (moves run
//! together, over one connection) and the history is followed by a
//! third, so the pane never waits on a screen or a disk.

use std::{
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{RecvTimeoutError, Sender, channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use olo_capture::live::{FrameError, Live, Waker};
use olo_kit::{ExternalBuffer, ExternalPlane};
use olo_protocol::{Client, Event, EventKind, ImageFormat, Reply, Request, SyntheticEvent};
use olo_screen_codec::{Frame, FrameIndex, OwnedPlayer, olof::SegmentCache};
use olo_sync::{Condvar, Mutex};

use crate::{
    clip, export, history, moving,
    picture::Shot,
    record, replay,
    screens::{self, ControlLock, Screen},
    source::{CaptureEvent, CaptureGeneration, HistoryEvent, HistoryHandle, LiveEvent, LiveHandle, PaneCapabilities, ScreenId, ScreenInfo, ScreenLocation, ScreenSource, ScreenState},
};

/// Pictures a second, at most, where frames can't be shown live.
const FPS: f64 = 8.0;
/// A live view that ended (the screen's app_server restarting) is tried
/// again this often.
const LIVE_RETRY: Duration = Duration::from_millis(500);
/// After a change on disk, how long to gather more before reading; and
/// how often the frames alone are read again (a running screen adds them
/// every second or faster).
const SETTLE: Duration = Duration::from_millis(200);
const FRAMES_EVERY: Duration = Duration::from_secs(1);
/// Maximum time a synthetic input or screenshot IPC request waits on a stalled
/// screen compositor before timing out cleanly.
const INPUT_IPC_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(not(test))]
const SHOT_IPC_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const SHOT_IPC_TIMEOUT: Duration = tests::LONG_ENOUGH;
const LIVE_SETUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Give an in-flight input request and its final releases time to finish.
const RELEASE_WAIT: Duration = screens::CONTROL_WAIT;
static CONTROL_ATTEMPT: AtomicU64 = AtomicU64::new(1);

/// Moves one after another: only the last counts.
pub(crate) fn run_together(events: &mut Vec<SyntheticEvent>) {
    events.dedup_by(|b, a| {
        let moves = matches!((&*a, &*b), (SyntheticEvent::Move { .. }, SyntheticEvent::Move { .. }));
        if moves {
            *a = b.clone();
        }
        moves
    });
}

/// Width, height (little-endian u32), then straight RGBA rows (opaque).
#[cfg(test)]
pub(crate) fn decode_rgba_shot(mut bytes: Vec<u8>) -> Option<Shot> {
    let w = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
    let h = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
    let pixel_bytes = w.checked_mul(h)?.checked_mul(4)?;
    let end = 8usize.checked_add(pixel_bytes)?;
    if bytes.len() < end {
        return None;
    }
    bytes.drain(..8);
    bytes.truncate(pixel_bytes);
    Some(Shot { size: [w, h], rgba: bytes })
}

/// Build a [`ScreenInfo`] snapshot for a local screen.
pub fn screen_info_for(name: &str, running: Option<&Screen>, title: Option<String>, archived: bool, last_used_ms: Option<u64>) -> ScreenInfo {
    let (state, size, scale, sound) = match running {
        Some(s) => (ScreenState::Running, Some((s.width, s.height)), s.scale, s.sound),
        None => (if archived { ScreenState::Archived } else { ScreenState::Stopped }, None, 1.0, false),
    };
    ScreenInfo {
        id: ScreenId::local(name),
        title,
        state,
        size,
        scale,
        sound,
        // Local header derives "up …" from history's own start action, matching
        // `apps/screen/src/viewer.rs`.
        started_ms: None,
        last_used_ms,
        disconnected_at_ms: None,
        actions: None,
        controlled: false,
        owner: None,
        capabilities: PaneCapabilities::local(name),
    }
}

enum LocalInputCmd {
    Events(Vec<SyntheticEvent>),
    Text(String),
    Release { final_events: Vec<SyntheticEvent>, lock: Option<ControlLock>, done: Arc<(Mutex<bool>, Condvar)> },
}

/// Pinned identity of the exact local headless session that granted Take
/// Control, preventing a late key-up or reconnect from reaching a replacement
/// session that reused the same `wayland-N` socket path.
struct PinnedSession {
    pid: i32,
    start_ticks: Option<u64>,
    pidfd: Option<OwnedFd>,
    olo_socket: PathBuf,
    uid: u32,
}

impl PinnedSession {
    fn pin(pid: i32, olo_socket: PathBuf) -> PinnedSession {
        // SAFETY: `geteuid()` has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let start_ticks = screens::proc_start_ticks(pid);
        let pidfd = open_pidfd(pid);
        PinnedSession { pid, start_ticks, pidfd, olo_socket, uid }
    }

    /// True only while the exact originally pinned session process is alive.
    fn is_alive(&self) -> bool {
        if self.pid <= 0 {
            return false;
        }
        if let Some(fd) = &self.pidfd {
            let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: valid owned pidfd; non-blocking poll. Readable pidfd means process exited.
            if unsafe { libc::poll(&mut pfd, 1, 0) } != 0 {
                return false;
            }
        }
        if let Some(exp) = self.start_ticks
            && screens::proc_start_ticks(self.pid) != Some(exp)
        {
            return false;
        }
        true
    }

    /// Connect to `olo_socket` and verify via `SO_PEERCRED` and `pidfd` that
    /// the peer belongs to this exact pinned session (same UID and in the
    /// pinned session's process tree/group, never a replacement session).
    fn connect_verified(&self, deadline: Instant) -> Option<Client> {
        if !self.is_alive() {
            return None;
        }
        let client = Client::connect_to_until(&self.olo_socket, deadline).ok()?;
        let sock = client.closer().ok()?;
        let cred = peer_cred(&sock)?;
        if cred.uid != self.uid || !peer_belongs_to_session(cred.pid, self.pid) || !self.is_alive() {
            return None;
        }
        Some(client)
    }
}

fn open_pidfd(pid: i32) -> Option<OwnedFd> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: Linux `pidfd_open(2)` syscall with valid flags; fd wrapped immediately.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, libc::PIDFD_NONBLOCK as libc::c_uint) as libc::c_int };
    if fd < 0 { None } else { Some(unsafe { OwnedFd::from_raw_fd(fd) }) }
}

fn peer_cred(sock: &UnixStream) -> Option<libc::ucred> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: valid unix socket fd and properly sized `ucred` out-param.
    let rc = unsafe { libc::getsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (rc == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(cred)
}

/// True if `peer_pid` is `session_pid`, shares its process group (`pgrp ==
/// session_pid`), or descends from `session_pid` via `/proc/*/stat` `ppid`.
fn peer_belongs_to_session(peer_pid: i32, session_pid: i32) -> bool {
    if peer_pid <= 0 || session_pid <= 0 {
        return false;
    }
    if peer_pid == session_pid {
        return true;
    }
    let mut cur = peer_pid;
    for _ in 0..8 {
        let Ok(stat) = std::fs::read(format!("/proc/{cur}/stat")) else { return false };
        let Some(rest) = screens::stat_tail(&stat) else { return false };
        let mut fields = rest.split_ascii_whitespace();
        let _state = fields.next();
        let ppid = fields.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
        let pgrp = fields.next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
        if pgrp == session_pid || ppid == session_pid {
            return true;
        }
        if ppid <= 1 || ppid == cur {
            return false;
        }
        cur = ppid;
    }
    false
}

/// Only pointer moves and key/button releases are safe to retry if a reply is
/// lost after writing; duplicating a click, a key press or a key's repeat can
/// trigger unintended double clicks or double typing.
fn is_retry_safe(events: &[SyntheticEvent]) -> bool {
    events.iter().all(|e| matches!(e, SyntheticEvent::Move { .. } | SyntheticEvent::Key { pressed: false, .. } | SyntheticEvent::Button { pressed: false, .. }))
}

/// What the connection sends of `input`: all of it but the person's repeats
/// where the screen didn't take `Request::OwnRepeats` on it (`owns_repeats`
/// false). Such a screen repeats held keys itself, and one from before the
/// request refuses a request with a repeat in it whole, releases included.
/// None where nothing is left to send.
fn as_sent(input: &Request, owns_repeats: bool) -> Option<std::borrow::Cow<'_, Request>> {
    let repeat = |e: &SyntheticEvent| matches!(e, SyntheticEvent::Repeat { .. });
    match input {
        Request::Synthetic { events } if !owns_repeats && events.iter().any(repeat) => {
            let events: Vec<SyntheticEvent> = events.iter().filter(|e| !repeat(e)).cloned().collect();
            (!events.is_empty()).then_some(std::borrow::Cow::Owned(Request::Synthetic { events }))
        }
        input => Some(std::borrow::Cow::Borrowed(input)),
    }
}

struct ControlSession {
    attempt: Option<u64>,
    lock: Option<ControlLock>,
    wayland_display: String,
    input_tx: Sender<LocalInputCmd>,
    /// Whether the input worker's connection took `Request::OwnRepeats`
    /// (`ScreenSource::forwards_repeats`): set by the worker at each
    /// connection, false while it has none.
    repeats: Arc<AtomicBool>,
    _input_join: JoinHandle<()>,
}

/// Spawn one input worker bound exclusively to `pinned` (verifying `pidfd` and
/// `SO_PEERCRED` on every connection so a replacement session can never receive
/// late events), with bounded socket timeouts, serializing final release events
/// strictly before dropping `ControlLock`. `repeats` says whether its
/// connection took `Request::OwnRepeats`.
fn spawn_bound_input_worker(name: String, pinned: PinnedSession, repeats: Arc<AtomicBool>, timeout: Duration) -> std::io::Result<(Sender<LocalInputCmd>, JoinHandle<()>)> {
    let (tx, rx) = channel::<LocalInputCmd>();
    let worker = move || {
        let mut client: Option<Client> = None;
        let mut pending: Option<LocalInputCmd> = None;
        loop {
            let cmd = match pending.take() {
                Some(c) => c,
                None => match rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                },
            };
            match cmd {
                LocalInputCmd::Events(mut events) => {
                    while let Ok(next) = rx.try_recv() {
                        match next {
                            LocalInputCmd::Events(more) => events.extend(more),
                            other => {
                                pending = Some(other);
                                break;
                            }
                        }
                    }
                    send_input_batch_to(&mut client, &repeats, &pinned, &name, events, timeout);
                }
                LocalInputCmd::Text(text) => {
                    // (Once: a reply that was lost is no reason to type it
                    // twice.)
                    send_input_to(&mut client, &repeats, &pinned, &name, &Request::InsertText { text }, 1, timeout);
                }
                LocalInputCmd::Release { final_events, mut lock, done } => {
                    if (client.is_some() || !final_events.is_empty())
                        && let Some(c) = input_client(&mut client, &repeats, &pinned, Instant::now() + timeout)
                    {
                        // Only the compositor knows which presses still
                        // belong to us. A lost reply must not replay them.
                        let result = match c.request(&Request::ReleaseInput) {
                            Err(olo_protocol::ClientError::Server(m)) if m == "unknown request" || m.starts_with("bad request: unknown variant `release_input`") => {
                                if final_events.is_empty() {
                                    Ok(Reply::Ok)
                                } else {
                                    c.request(&Request::Synthetic { events: final_events })
                                }
                            }
                            reply => reply,
                        };
                        if let Err(e) = result {
                            tracing::warn!("releasing input on screen {name}: {e}");
                        }
                    }
                    drop(client);
                    // Drop the exclusive flock only AFTER final release events
                    // have been delivered to the bound screen session.
                    if let Some(mut l) = lock.take() {
                        l.release();
                    }
                    *done.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    done.1.notify_all();
                    break;
                }
            }
        }
    };
    let builder = std::thread::Builder::new().name("screen-input".into());
    #[cfg(not(test))]
    let spawned = builder.spawn(worker);
    #[cfg(test)]
    let spawned = tests::spawn_input_for_test(builder, worker);
    Ok((tx, spawned?))
}

fn send_input_batch_to(client: &mut Option<Client>, repeats: &AtomicBool, pinned: &PinnedSession, name: &str, mut events: Vec<SyntheticEvent>, timeout: Duration) -> bool {
    run_together(&mut events);
    if events.is_empty() {
        return true;
    }
    let max_attempts = if is_retry_safe(&events) { 2 } else { 1 };
    send_input_to(client, repeats, pinned, name, &Request::Synthetic { events }, max_attempts, timeout)
}

/// The input connection, made if there is none: it says its input is its own
/// (`Request::OwnInput`), then that its keys repeat only when it says so
/// (`Request::OwnRepeats`), and `repeats` keeps whether the screen took that.
fn input_client<'a>(client: &'a mut Option<Client>, repeats: &AtomicBool, pinned: &PinnedSession, deadline: Instant) -> Option<&'a mut Client> {
    if Instant::now() >= deadline || !pinned.is_alive() {
        *client = None;
        repeats.store(false, Ordering::Release);
        return None;
    }
    if client.is_none() {
        repeats.store(false, Ordering::Release);
        let mut fresh = pinned.connect_verified(deadline)?;
        // A screen started before OwnInput still accepts ordinary input. It
        // repeats the keys it is sent itself, as a screen from before
        // OwnRepeats does, and isn't asked for OwnRepeats, which it doesn't
        // know either.
        let owns_repeats = match fresh.request(&Request::OwnInput) {
            Ok(_) => match fresh.request(&Request::OwnRepeats) {
                Ok(reply) => matches!(reply, Reply::Ok),
                Err(olo_protocol::ClientError::Server(_)) => false,
                Err(_) => return None,
            },
            Err(olo_protocol::ClientError::Server(_)) => false,
            Err(_) => return None,
        };
        repeats.store(owns_repeats, Ordering::Release);
        *client = Some(fresh);
    }
    let c = client.as_mut()?;
    c.set_deadline(deadline);
    Some(c)
}

fn send_input_to(client: &mut Option<Client>, repeats: &AtomicBool, pinned: &PinnedSession, name: &str, input: &Request, max_attempts: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    for _ in 0..max_attempts {
        let Some(c) = input_client(client, repeats, pinned, deadline) else { return false };
        let Some(sent) = as_sent(input, repeats.load(Ordering::Acquire)) else { return true };
        match c.request(&sent) {
            Ok(Reply::Ok) => return true,
            Err(olo_protocol::ClientError::Server(message)) => {
                // Explicit server refusal: never retry.
                tracing::warn!("input to screen {name} refused: {message}");
                return false;
            }
            Ok(_) => return true,
            Err(e) => {
                tracing::warn!("input to screen {name}: {e}");
                *client = None;
                repeats.store(false, Ordering::Release);
            }
        }
    }
    false
}

type ReleaseGate = Arc<(Mutex<bool>, Condvar)>;

/// Unified active control session + in-flight asynchronous release gate guarded
/// under a single mutex so transitioning `active -> pending_release` is atomic
/// with zero race window (Neon #3).
#[derive(Default)]
struct ControlSlot {
    acquiring: Option<(u64, SessionBinding)>,
    active: Option<ControlSession>,
    pending_release: Option<ReleaseGate>,
}

impl ControlSlot {
    fn can_install(&self, attempt: Option<u64>) -> bool {
        self.active.is_none() && self.acquiring.map(|(ticket, _)| ticket) == attempt
    }
}

/// Local desktop implementation of [`ScreenSource`].
pub struct LocalScreenSource {
    id: ScreenId,
    info: Mutex<ScreenInfo>,
    session: Arc<Mutex<SessionBinding>>,
    control: Mutex<ControlSlot>,
    control_worker: Mutex<()>,
    player: Arc<Mutex<OwnedPlayer>>,
    seg_cache: Arc<Mutex<SegmentCache>>,
    history_following: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SessionBinding {
    revision: u64,
    started: Option<u64>,
    launch: Option<screens::LaunchIdentity>,
}

impl SessionBinding {
    fn has_expectation(self) -> bool {
        self.launch.is_some() || self.started.is_some()
    }

    fn matches(self, screen: &Screen) -> bool {
        self.launch.map_or_else(|| self.started.is_none_or(|started| started == screen.started), |launch| screen.launch_identity() == launch)
    }
}

impl LocalScreenSource {
    /// Create a source from a prepared [`ScreenInfo`].
    pub fn new(info: ScreenInfo) -> LocalScreenSource {
        debug_assert_eq!(info.id.location, ScreenLocation::Local);
        LocalScreenSource {
            id: info.id.clone(),
            info: Mutex::new(info),
            session: Arc::default(),
            control: Mutex::new(ControlSlot::default()),
            control_worker: Mutex::new(()),
            player: Arc::new(Mutex::new(OwnedPlayer::new(Vec::new()))),
            seg_cache: Arc::new(Mutex::new(SegmentCache::new())),
            history_following: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Create a source for a running local screen.
    pub fn from_running(screen: &Screen, title: Option<String>, last_used_ms: Option<u64>) -> LocalScreenSource {
        let src = Self::new(screen_info_for(&screen.name, Some(screen), title, false, last_used_ms));
        src.set_launch_identity(Some(screen.launch_identity()));
        src
    }

    /// Create a source for a stopped or archived local screen.
    pub fn from_stopped(name: impl Into<String>, title: Option<String>, archived: bool, last_used_ms: Option<u64>) -> LocalScreenSource {
        let name = name.into();
        Self::new(screen_info_for(&name, None, title, archived, last_used_ms))
    }

    /// Update the expected running session's `started` generation (seconds).
    pub fn set_session_started(&self, started: Option<u64>) {
        let mut binding = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if binding.started != started {
            *binding = SessionBinding { revision: binding.revision.wrapping_add(1), started, launch: None };
        }
    }

    pub fn set_launch_identity(&self, launch: Option<screens::LaunchIdentity>) {
        let started = launch.map(|running| running.started);
        let mut binding = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if (binding.started, binding.launch) != (started, launch) {
            *binding = SessionBinding { revision: binding.revision.wrapping_add(1), started, launch };
        }
    }

    /// Replace the cached metadata snapshot (called by the host when its
    /// background screen watcher observes changes).
    pub fn set_info(&self, info: ScreenInfo) {
        *self.info.lock().unwrap_or_else(|e| e.into_inner()) = info;
    }

    fn begin_control_session(&self, pinned: PinnedSession, wayland_display: String, lock: ControlLock, timeout: Duration, attempt: Option<u64>) -> Result<(), String> {
        let repeats = Arc::new(AtomicBool::new(false));
        let (input_tx, input_join) = spawn_bound_input_worker(self.id.name.clone(), pinned, repeats.clone(), timeout).map_err(|e| format!("couldn’t start screen input: {e}"))?;
        let mut slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.can_install(attempt) {
            return Err("Take Control was canceled.".into());
        }
        slot.acquiring = None;
        slot.active = Some(ControlSession { attempt, lock: Some(lock), wayland_display, input_tx, repeats, _input_join: input_join });
        self.info.lock().unwrap_or_else(|e| e.into_inner()).controlled = true;
        Ok(())
    }

    /// Wait up to `timeout` on an in-flight release gate, clearing it from
    /// `self.control` ONLY once the worker has finished draining held input and
    /// dropped `ControlLock`. On timeout, leaves the unfinished gate in place
    /// and returns an error so callers do not proceed with Stop (Astra #3 / Neon #3).
    fn wait_release_gate(&self, done: &ReleaseGate, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut finished = done.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("Timed out waiting to release control of this screen.".to_owned());
            }
            let (next, _) = done.1.wait_timeout(finished, rem).unwrap_or_else(|e| e.into_inner());
            finished = next;
        }
        drop(finished);
        let mut slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if slot.pending_release.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, done)) {
            slot.pending_release = None;
        }
        Ok(())
    }

    /// Queue final input releases + `ControlLock` drop onto the `screen-input`
    /// worker. When `wait == false` (normal UI path: tab switch / Stop
    /// Controlling / pane close), returns immediately without blocking the
    /// window thread while the worker holds `ControlLock` until final releases
    /// complete. When `wait == true` (worker-thread Stop / tests), waits up to
    /// `timeout` for the worker to finish unlocking and returns an error on timeout.
    fn finish_control_session_with_timeout(&self, final_events: Vec<SyntheticEvent>, wait: bool, timeout: Duration) -> Result<(), String> {
        self.finish_control_attempt(final_events, wait, timeout, None, None)
    }

    fn finish_control_attempt(&self, final_events: Vec<SyntheticEvent>, wait: bool, timeout: Duration, attempt: Option<u64>, launch: Option<screens::LaunchIdentity>) -> Result<(), String> {
        let (session, in_flight) = {
            let binding = launch.map(|_| self.session.lock().unwrap_or_else(|e| e.into_inner()));
            if launch.is_some() && binding.as_ref().and_then(|binding| binding.launch) != launch {
                return Err(replaced_message(&self.id.name));
            }
            let mut slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(attempt) = attempt {
                if slot.acquiring.is_some_and(|(ticket, _)| ticket == attempt) {
                    slot.acquiring = None;
                }
                if slot.active.as_ref().is_none_or(|session| session.attempt != Some(attempt)) {
                    return Ok(());
                }
            } else {
                slot.acquiring = None;
            }
            self.info.lock().unwrap_or_else(|e| e.into_inner()).controlled = false;
            if let Some(session) = slot.active.take() {
                let done = Arc::new((Mutex::new(false), Condvar::new()));
                slot.pending_release = Some(done.clone());
                (Some((session, done)), None)
            } else if wait {
                (None, slot.pending_release.clone())
            } else {
                (None, None)
            }
        };
        let done = if let Some((mut session, done)) = session {
            let lock = session.lock.take();
            if let Err(error) = session.input_tx.send(LocalInputCmd::Release { final_events, lock, done: done.clone() }) {
                let finished = done.clone();
                std::thread::spawn(move || {
                    drop(error);
                    *finished.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    finished.1.notify_all();
                });
            }
            done
        } else if let Some(in_flight) = in_flight {
            in_flight
        } else {
            return Ok(());
        };
        if wait { self.wait_release_gate(&done, timeout) } else { Ok(()) }
    }

    fn finish_control_session(&self, final_events: Vec<SyntheticEvent>, wait: bool) -> Result<(), String> {
        self.finish_control_session_with_timeout(final_events, wait, RELEASE_WAIT)
    }
}

impl Drop for LocalScreenSource {
    fn drop(&mut self) {
        let _ = self.finish_control_session(Vec::new(), false);
    }
}

/// A screen being watched for the Live tab, until it's dropped: its
/// frames shown live, or a picture taken each time it draws something
/// new, at most [`FPS`] a second.
struct LocalLiveHandle {
    watch: Arc<LiveWatch>,
    reopen_on_resume: bool,
}

#[derive(Default)]
struct LiveWatch {
    stop: AtomicBool,
    /// Publish fallback frames and terminal failures in order.
    delivery: Mutex<()>,
    /// True while hidden or stopped.
    paused: AtomicBool,
    /// What wakes the live view's worker to end.
    live: Mutex<Option<olo_capture::live::Waker>>,
    /// The connection the screen's events come on (shut to stop).
    events: Mutex<Option<UnixStream>>,
    /// Closer for an in-flight fallback `Request::Screenshot` IPC socket.
    shot_closer: Mutex<Option<UnixStream>>,
    /// Something new to take a picture of.
    dirty: (Mutex<CaptureWake>, Condvar),
}

#[derive(Default)]
struct CaptureWake {
    dirty: bool,
    generation: CaptureGeneration,
    #[cfg(test)]
    waiting: bool,
}

impl LiveWatch {
    fn connect(&self, screen: &Screen, generation: &CaptureGeneration) -> Result<Client, String> {
        let deadline = Instant::now() + SHOT_IPC_TIMEOUT;
        #[cfg(test)]
        if let Some(error) = tests::pending_connection(&screen.olo_socket, &generation.0) {
            return Err(error.to_string());
        }
        crate::rex_sock::connect_compositor_cancellable(&screen.olo_socket, deadline, &generation.0)
            .and_then(|socket| Client::from_connected_until(socket, deadline))
            .map_err(|e| format!("can't reach screen {}: {e}", screen.name))
    }

    fn generation(&self) -> CaptureGeneration {
        self.dirty.0.lock().unwrap_or_else(|e| e.into_inner()).generation.clone()
    }

    fn install_closer(&self, client: &Client, slot: &Mutex<Option<UnixStream>>, generation: &CaptureGeneration) -> std::io::Result<()> {
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if !generation.is_current() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "capture paused or stopped"));
        }
        *slot = Some(client.closer()?);
        Ok(())
    }

    fn shutdown(&self) -> bool {
        // Update `stop` and notify under `dirty.0` so the worker can never miss
        // a wakeup between checking the predicate and entering `wait`.
        {
            let dirty = self.dirty.0.lock().unwrap_or_else(|e| e.into_inner());
            if self.stop.swap(true, Ordering::AcqRel) {
                return false;
            }
            self.paused.store(true, Ordering::Release);
            dirty.generation.cancel();
            self.dirty.1.notify_all();
        }
        if let Some(w) = self.live.lock().unwrap_or_else(|e| e.into_inner()).take() {
            w.stop();
        }
        if let Some(s) = self.events.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(s) = self.shot_closer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        true
    }

    fn wait_pacing(&self, delay: Duration) {
        if delay.is_zero() {
            return;
        }
        let deadline = Instant::now() + delay;
        let mut g = self.dirty.0.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        {
            g.waiting = true;
            self.dirty.1.notify_all();
        }
        while !self.stop.load(Ordering::Acquire) && !self.paused.load(Ordering::Acquire) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
            let (next, _) = self.dirty.1.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
            g = next;
        }
        #[cfg(test)]
        {
            g.waiting = false;
        }
    }

    fn fail_closed(&self, message: String, on_event: &(dyn Fn(LiveEvent) + Send + Sync)) {
        let _delivery = self.delivery.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutdown() {
            on_event(LiveEvent::Failed(message));
        }
    }

    fn retire(&self, name: &str, on_event: &(dyn Fn(LiveEvent) + Send + Sync)) {
        self.fail_closed(replaced_message(name), on_event);
    }

    fn publish(&self, event: CaptureEvent, on_event: &(dyn Fn(LiveEvent) + Send + Sync), generation: &CaptureGeneration) -> bool {
        let _delivery = self.delivery.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.load(Ordering::Acquire) || !generation.is_current() {
            if let CaptureEvent::Dmabuf(buffer) = event {
                (buffer.released)(buffer.id);
            }
            return false;
        }
        on_event(LiveEvent::Capture { generation: generation.clone(), event });
        true
    }

    fn report_failure(&self, message: String, on_event: &(dyn Fn(LiveEvent) + Send + Sync), generation: &CaptureGeneration, reported: &mut Option<CaptureGeneration>) {
        if !reported.as_ref().is_some_and(CaptureGeneration::is_current) && self.publish(CaptureEvent::Failed(message), on_event, generation) {
            *reported = Some(generation.clone());
        }
    }

    fn wait_for_events(&self, delay: Duration, previous: Option<&CaptureGeneration>) -> bool {
        let dirty = self.dirty.0.lock().unwrap_or_else(|e| e.into_inner());
        let (mut dirty, _) = self
            .dirty
            .1
            .wait_timeout_while(dirty, delay, |_| !self.paused.load(Ordering::Acquire) && !self.stop.load(Ordering::Acquire) && previous.is_none_or(CaptureGeneration::is_current))
            .unwrap_or_else(|e| e.into_inner());
        while self.paused.load(Ordering::Acquire) && !self.stop.load(Ordering::Acquire) {
            dirty = self.dirty.1.wait(dirty).unwrap_or_else(|e| e.into_inner());
        }
        !self.stop.load(Ordering::Acquire)
    }

    fn wait_for_capture(&self, retry: bool) -> Option<CaptureGeneration> {
        let mut dirty = self.dirty.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.stop.load(Ordering::Acquire) {
                return None;
            }
            if self.paused.load(Ordering::Acquire) || (!retry && !dirty.dirty) {
                dirty = self.dirty.1.wait(dirty).unwrap_or_else(|e| e.into_inner());
            } else if dirty.dirty {
                dirty.dirty = false;
                return Some(dirty.generation.clone());
            } else {
                let (next, timeout) = self.dirty.1.wait_timeout(dirty, LIVE_RETRY).unwrap_or_else(|e| e.into_inner());
                dirty = next;
                if timeout.timed_out() && !self.paused.load(Ordering::Acquire) && !self.stop.load(Ordering::Acquire) {
                    dirty.dirty = false;
                    return Some(dirty.generation.clone());
                }
            }
        }
    }
}

impl LiveHandle for LocalLiveHandle {
    fn stop(&mut self) {
        self.watch.shutdown();
    }

    fn reopen_on_resume(&self) -> bool {
        self.reopen_on_resume
    }

    fn set_paused(&mut self, paused: bool) {
        let watch = &self.watch;
        {
            let mut dirty = watch.dirty.0.lock().unwrap_or_else(|e| e.into_inner());
            if watch.stop.load(Ordering::Acquire) || watch.paused.swap(paused, Ordering::AcqRel) == paused {
                return;
            }
            if paused {
                dirty.generation.cancel();
            } else {
                dirty.generation = CaptureGeneration::default();
                dirty.dirty = true;
            }
            watch.dirty.1.notify_all();
        }
        if paused {
            // Drop any active GPU dmabuf screencopy session while hidden so
            // the compositor does zero capture work until Live is shown again.
            if let Some(w) = watch.live.lock().unwrap_or_else(|e| e.into_inner()).take() {
                w.stop();
            }
            if let Some(events) = watch.events.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = events.shutdown(std::net::Shutdown::Both);
            }
            if let Some(shot) = watch.shot_closer.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = shot.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

impl Drop for LocalLiveHandle {
    fn drop(&mut self) {
        self.watch.shutdown();
    }
}

fn spawn_live_worker(name: &str, worker: impl FnOnce() + Send + 'static) -> std::io::Result<JoinHandle<()>> {
    #[cfg(test)]
    if tests::refuse_live_worker(name) {
        return Err(std::io::Error::other("fixture refused the live worker"));
    }
    std::thread::Builder::new().name(name.into()).spawn(worker)
}

fn mark(dirty: &(Mutex<CaptureWake>, Condvar)) {
    dirty.0.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
    dirty.1.notify_all();
}

#[derive(Clone)]
struct WatchedScreen {
    name: String,
    session: Arc<Mutex<SessionBinding>>,
    expected: SessionBinding,
}

#[derive(Debug)]
enum WatchError {
    Unavailable(String),
    Replaced,
}

fn replaced_message(name: &str) -> String {
    format!("screen {name} was replaced by a newer session")
}

fn unverified_message(name: &str) -> String {
    format!("the session for screen {name} could not be verified")
}

impl WatchedScreen {
    fn new(name: String, session: Arc<Mutex<SessionBinding>>) -> Self {
        let expected = *session.lock().unwrap_or_else(|e| e.into_inner());
        Self { name, session, expected }
    }

    fn resolve(&self) -> Result<Screen, WatchError> {
        let screen = screens::get(&self.name).map_err(WatchError::Unavailable)?;
        let mut binding = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if binding.revision != self.expected.revision || !self.expected.matches(&screen) || !binding.matches(&screen) {
            return Err(WatchError::Replaced);
        }
        if binding.launch.is_none() {
            binding.started = Some(screen.started);
            binding.launch = Some(screen.launch_identity());
        }
        Ok(screen)
    }

    fn while_current<T>(&self, capture: impl FnOnce(&Screen) -> Result<T, String>) -> Result<T, WatchError> {
        let screen = self.resolve()?;
        let result = capture(&screen).map_err(WatchError::Unavailable)?;
        self.resolve()?;
        Ok(result)
    }
}

fn connect_wayland(screen: &Screen, deadline: Instant, generation: &CaptureGeneration) -> std::io::Result<UnixStream> {
    let display = Path::new(&screen.wayland_display);
    let connect = |path: &Path| crate::rex_sock::connect_compositor_cancellable(path, deadline, &generation.0);
    if display.is_absolute() {
        return connect(display);
    }
    let runtime = screens::runtime_dir();
    if !screen.wayland_display.contains('/') {
        let direct = olo_xdg::legacy::runtime_file(&runtime, &format!("olo-{}-direct", screen.wayland_display));
        if let Ok(socket) = connect(&direct) {
            return Ok(socket);
        }
    }
    connect(&runtime.join(display))
}

#[cfg(not(test))]
type CaptureAttempt = Live;
#[cfg(test)]
use tests::CaptureAttempt;

fn start_live(screen: &WatchedScreen, modifiers: &[u64], watch: &LiveWatch, generation: &CaptureGeneration) -> Result<CaptureAttempt, WatchError> {
    let deadline = Instant::now() + LIVE_SETUP_TIMEOUT;
    #[cfg(test)]
    let deadline = if tests::HOLD_LIVE_SETUP.load(Ordering::Acquire) { Instant::now() + Duration::from_secs(120) } else { deadline };
    let waker = Waker::new().map_err(WatchError::Unavailable)?;
    {
        let mut slot = watch.live.lock().unwrap_or_else(|e| e.into_inner());
        if !generation.is_current() {
            return Err(WatchError::Unavailable("capture paused or stopped".into()));
        }
        *slot = Some(waker.clone());
    }
    let result = screen.while_current(|screen| {
        #[cfg(test)]
        if tests::REFUSE_FIRST_BUFFER.load(Ordering::Acquire) {
            tests::FIXTURE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            return Ok(CaptureAttempt::RefusedBuffer(waker));
        }
        let socket = connect_wayland(screen, deadline, generation).map_err(|error| format!("can't reach app_server: {error}"))?;
        let live = Live::start_output(socket, true, modifiers, deadline, waker)?;
        #[cfg(test)]
        let live = CaptureAttempt::Real(Box::new(live));
        Ok(live)
    });
    if result.is_err() {
        *watch.live.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    result
}

fn fallback_after_frame_error(error: &FrameError, streamed: bool, generation: &CaptureGeneration) -> bool {
    matches!(error, FrameError::Allocation(_)) && !streamed && generation.is_current()
}

/// Show screen `name`'s frames live until the watch stops (true), or
/// false at once if they can't come that way (pictures are taken then).
/// A view that ends (the screen's app_server restarting) starts again.
fn stream_live(screen: &WatchedScreen, sink: &Arc<dyn Fn(LiveEvent) + Send + Sync>, modifiers: &[u64], watch: &Arc<LiveWatch>) -> bool {
    let on_event = sink.as_ref();
    let name = &screen.name;
    let (stop, slot) = (&watch.stop, &watch.live);
    #[cfg(not(test))]
    let mut streamed = false;
    #[cfg(test)]
    let mut streamed = tests::LIVE_PREVIOUSLY_STREAMED.swap(false, Ordering::AcqRel);
    let mut reported = None;
    loop {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        let generation = watch.generation();
        if !generation.is_current() {
            if !watch.wait_for_events(Duration::ZERO, Some(&generation)) {
                return true;
            }
            continue;
        }
        let mut live = match start_live(screen, modifiers, watch, &generation) {
            Ok(live) => live,
            Err(WatchError::Replaced) => {
                watch.retire(name, on_event);
                return true;
            }
            Err(WatchError::Unavailable(_)) if !generation.is_current() => continue,
            Err(WatchError::Unavailable(e)) if !streamed => {
                tracing::info!("screen {name}: no live view ({e}); taking pictures");
                return false;
            }
            Err(WatchError::Unavailable(message)) => {
                watch.report_failure(message, on_event, &generation, &mut reported);
                if !watch.wait_for_events(LIVE_RETRY, Some(&generation)) {
                    return true;
                }
                continue;
            }
        };
        let waker = live.waker();
        if stop.load(Ordering::Acquire) {
            return true;
        }
        if !generation.is_current() {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            continue;
        }
        let released: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |id| waker.released(id));
        let mut retry_sleep = false;
        loop {
            match live.next_frame() {
                Ok(Some(f)) => {
                    let planes = f.planes.into_iter().map(|(fd, offset, stride)| ExternalPlane { fd, offset, stride }).collect();
                    let buffer = ExternalBuffer { id: f.id, width: f.width, height: f.height, fourcc: f.fourcc, modifier: f.modifier, planes, released: released.clone(), refused: None };
                    if !watch.publish(CaptureEvent::Dmabuf(buffer), on_event, &generation) {
                        break;
                    }
                    // Once the first buffer arrives, this watch stays on
                    // dmabuf. The buffers carry pixel sizes only.
                    if !streamed && let Err(e) = follow_display(screen.clone(), watch.clone(), sink.clone(), None) {
                        watch.fail_closed(format!("couldn't follow screen {name}: {e}"), on_event);
                        return true;
                    }
                    streamed = true;
                    reported = None;
                }
                Ok(None) => {
                    // Treat a Waker stop as termination ONLY when `stop` is set:
                    // a quick History -> Live toggle can clear `paused` before
                    // this thread consumes the wake, so loop and reopen cleanly.
                    if stop.load(Ordering::Acquire) {
                        return true;
                    }
                    break;
                }
                Err(e) => {
                    if fallback_after_frame_error(&e, streamed, &generation) {
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        tracing::info!("screen {name}: no live buffer ({e}); taking pictures");
                        return false;
                    }
                    tracing::info!("screen {name}: the live view ended ({e}); starting it again");
                    watch.report_failure(e.to_string(), on_event, &generation, &mut reported);
                    retry_sleep = true;
                    break;
                }
            }
        }
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if retry_sleep && !watch.wait_for_events(LIVE_RETRY, Some(&generation)) {
            return true;
        }
    }
}

/// Follow the scale of this Agent Screen's single output. Only the
/// picture fallback needs a wakeup for every new frame.
fn follow_display(screen: WatchedScreen, watch: Arc<LiveWatch>, on_event: Arc<dyn Fn(LiveEvent) + Send + Sync>, period: Option<Duration>) -> std::io::Result<JoinHandle<()>> {
    spawn_live_worker("screen-events", move || {
        let mut previous = None;
        while watch.wait_for_events(previous.as_ref().map_or(Duration::ZERO, |_| LIVE_RETRY), previous.as_ref()) {
            if period.is_some() && previous.as_ref().is_some_and(CaptureGeneration::is_current) {
                // Keep pictures current between subscription attempts.
                mark(&watch.dirty);
            }
            let generation = watch.generation();
            previous = Some(generation.clone());
            let mut client = match screen.while_current(|s| watch.connect(s, &generation)) {
                Ok(client) => client,
                Err(WatchError::Replaced) => return watch.retire(&screen.name, on_event.as_ref()),
                Err(WatchError::Unavailable(_)) => continue,
            };
            if watch.install_closer(&client, &watch.events, &generation).is_err() {
                continue;
            }
            let events = if period.is_some() { vec![EventKind::Painted, EventKind::Outputs] } else { vec![EventKind::Outputs] };
            match client.request(&Request::SubscribeTo { events }) {
                // Subscribe before taking the snapshot so a change during
                // setup or resume can't fall between the two requests.
                Ok(Reply::Ok) if generation.is_current() && client.send(&Request::Outputs).is_ok() && client.clear_deadline().is_ok() => {
                    if period.is_some() {
                        mark(&watch.dirty);
                    }
                    let mut last = None;
                    while let Ok(reply) = client.read() {
                        if !generation.is_current() {
                            break;
                        }
                        match reply {
                            Reply::Outputs { outputs } | Reply::Event { event: Event::OutputsChanged { outputs } } => {
                                let mut shown = outputs.iter().filter(|o| o.in_desktop());
                                if let Some(output) = shown.next()
                                    && shown.next().is_none()
                                    && output.scale.is_finite()
                                    && output.scale > 0.0
                                    && last.replace(output.scale) != Some(output.scale)
                                {
                                    watch.publish(CaptureEvent::Scale(output.scale), on_event.as_ref(), &generation);
                                }
                            }
                            Reply::Event { event: Event::Painted { .. } } if period.is_some() => mark(&watch.dirty),
                            _ => {}
                        }
                    }
                }
                Err(olo_protocol::ClientError::Server(_)) if generation.is_current() => {
                    watch.events.lock().unwrap_or_else(|e| e.into_inner()).take();
                    drop(client);
                    // Older compositors explicitly reject the subscription.
                    let Some(period) = period else { return };
                    while watch.wait_for_events(period, Some(&generation)) && generation.is_current() {
                        mark(&watch.dirty);
                    }
                }
                _ => {}
            }
            watch.events.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    })
}

struct LocalHistoryHandle {
    watch: Option<olo_kit::watch::Watch>,
    stop: Arc<AtomicBool>,
    following: Arc<AtomicBool>,
}

impl HistoryHandle for LocalHistoryHandle {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.following.store(false, Ordering::Release);
        self.watch = None;
    }
}

impl Drop for LocalHistoryHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn take_picture_bounded(screen: &Screen, views: &Path, watch: &LiveWatch, generation: &CaptureGeneration) -> Result<Shot, String> {
    let mut client = watch.connect(screen, generation)?;
    // The compositor can finish saving after its socket is closed. Each
    // request owns the folder for both its picture and its .part file.
    let (_folder, path) = record::private_picture(views, "view-").map_err(|e| e.to_string())?;
    watch.install_closer(&client, &watch.shot_closer, generation).map_err(|e| e.to_string())?;
    let res = client.request(&crate::screens::picture_request(&path, None, true, ImageFormat::Rgba));
    watch.shot_closer.lock().unwrap_or_else(|e| e.into_inner()).take();
    match res {
        Ok(Reply::Ok) => {
            // Validate 8-byte header & exact file size before allocating/reading pixels.
            let frame = record::read_rgba_frame_bounded(&path)?;
            Ok(Shot { size: [frame.width, frame.height], rgba: frame.rgba })
        }
        Ok(Reply::Error { message }) => Err(message),
        Ok(_) => Err(format!("unexpected answer from screen {}", screen.name)),
        Err(e) => Err(format!("screen {}: {e}", screen.name)),
    }
}

fn frame_at_in(dir: &Path, player: &Mutex<OwnedPlayer>, seg_cache: &Mutex<SegmentCache>, following: bool, at_ms: u64) -> Result<Option<(u64, Frame)>, String> {
    let mut p = player.lock().unwrap_or_else(|e| e.into_inner());
    if !following || p.segments().is_empty() {
        // Incremental stat-keyed scan: 0 record reads when unchanged, detects
        // appends, equal-size inode replacements, and full clears even within
        // the previously cached time range.
        let scan = seg_cache.lock().unwrap_or_else(|e| e.into_inner()).scan(dir);
        if scan.changed || scan.replaced || scan.segments.is_empty() != p.segments().is_empty() {
            p.update(scan.segments);
        }
    }
    Ok(p.at(at_ms).map(|(when, frame)| (when, frame.clone())))
}

impl LocalScreenSource {
    pub(crate) fn set_controlled_in(&self, rt_dir: &Path, on: bool) -> Result<(), String> {
        if on {
            self.acquire_control_in(rt_dir, None).map(|_| ())
        } else {
            let _ = self.finish_control_session(Vec::new(), false);
            Ok(())
        }
    }

    pub(crate) fn reserve_control(&self) -> Result<(u64, u64), String> {
        let binding = *self.session.lock().unwrap_or_else(|e| e.into_inner());
        if !binding.has_expectation() {
            return Err(unverified_message(&self.id.name));
        }
        let mut slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.can_install(None) {
            return Err("Someone else is controlling or acting on this screen.".into());
        }
        let attempt = CONTROL_ATTEMPT.fetch_add(1, Ordering::Relaxed);
        slot.acquiring = Some((attempt, binding));
        Ok((attempt, binding.revision))
    }

    pub(crate) fn acquire_reserved_control(&self, attempt: u64) -> Result<screens::LaunchIdentity, String> {
        let result = self.acquire_control_in(&screens::dir(), Some(attempt));
        if result.is_err() {
            self.cancel_control_attempt(attempt);
        }
        result
    }

    pub(crate) fn cancel_control_attempt(&self, attempt: u64) {
        let _ = self.finish_control_attempt(Vec::new(), false, RELEASE_WAIT, Some(attempt), None);
    }

    fn has_control_attempt(&self, attempt: u64) -> bool {
        self.control.lock().unwrap_or_else(|e| e.into_inner()).active.as_ref().is_some_and(|session| session.attempt == Some(attempt))
    }

    pub(crate) fn accepts_control_result(&self, attempt: u64, revision: u64, launch: Option<screens::LaunchIdentity>) -> bool {
        let binding = self.session.lock().unwrap_or_else(|e| e.into_inner());
        binding.revision == revision && launch.is_none_or(|launch| binding.launch == Some(launch) && self.has_control_attempt(attempt))
    }

    fn acquire_control_in(&self, rt_dir: &Path, attempt: Option<u64>) -> Result<screens::LaunchIdentity, String> {
        // A cancelled worker can still be holding the filesystem lease as it exits.
        let _worker = self.control_worker.lock().unwrap_or_else(|e| e.into_inner());
        let name = &self.id.name;
        let unverified = || unverified_message(name);
        let binding = *self.session.lock().unwrap_or_else(|e| e.into_inner());
        let (pending, expected) = {
            let slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
            if slot.active.is_some() && attempt.is_none() {
                return binding.launch.ok_or_else(unverified);
            }
            if !slot.can_install(attempt) {
                return Err("Take Control was canceled.".into());
            }
            (slot.pending_release.clone(), slot.acquiring.map_or(binding, |(_, expected)| expected))
        };
        if !expected.has_expectation() {
            return Err(unverified());
        }
        if let Some(gate) = pending {
            self.wait_release_gate(&gate, RELEASE_WAIT)?;
        }
        if !self.control.lock().unwrap_or_else(|e| e.into_inner()).can_install(attempt) {
            return Err("Take Control was canceled.".into());
        }
        // A reserved request runs on the Take Control worker. Keep direct
        // callers nonblocking.
        let (_pending, _life) = if attempt.is_some() {
            let (pending, life) = screens::control_turn(rt_dir, name, || self.control.lock().unwrap_or_else(|e| e.into_inner()).can_install(attempt))?;
            (Some(pending), life)
        } else {
            (None, screens::try_lock_lifecycle_in(rt_dir, name)?)
        };
        if !self.control.lock().unwrap_or_else(|e| e.into_inner()).can_install(attempt) {
            return Err("Take Control was canceled.".into());
        }
        let screen = screens::get_in(rt_dir, name)?;
        let binding = *self.session.lock().unwrap_or_else(|e| e.into_inner());
        if binding.revision != expected.revision || !expected.matches(&screen) || !binding.matches(&screen) {
            return Err(format!("{}; refusing to take control", replaced_message(name)));
        }
        let launch = binding.launch.ok_or_else(unverified)?;
        let lock = screens::try_acquire_control_in(rt_dir, name)?;
        let pinned = PinnedSession::pin(screen.pid, screen.olo_socket);
        self.begin_control_session(pinned, screen.wayland_display, lock, INPUT_IPC_TIMEOUT, attempt)?;
        Ok(launch)
    }
}

impl ScreenSource for LocalScreenSource {
    fn id(&self) -> &ScreenId {
        &self.id
    }

    fn info(&self) -> ScreenInfo {
        self.info.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Watch screen `name`: its frames shown live where the window's
    /// compositor takes dmabufs with `modifiers` (`stream_live`); else one
    /// worker hears when it draws something new (`Painted`; from an
    /// app_server before those, every frame's time), the other takes the
    /// picture then.
    fn watch_live(&self, modifiers: Vec<u64>, on_event: Box<dyn Fn(LiveEvent) + Send + Sync>) -> Box<dyn LiveHandle> {
        let watch = Arc::new(LiveWatch { dirty: (Mutex::new(CaptureWake { dirty: true, ..CaptureWake::default() }), Condvar::new()), ..LiveWatch::default() });
        let mut handle = LocalLiveHandle { watch: watch.clone(), reopen_on_resume: false };
        let period = Duration::from_secs_f64(1.0 / FPS);
        let screen = WatchedScreen::new(self.id.name.clone(), self.session.clone());
        let on_event: Arc<dyn Fn(LiveEvent) + Send + Sync> = on_event.into();
        let report_failure = on_event.clone();
        let name = screen.name.clone();
        let spawned = spawn_live_worker("screen-picture", move || {
            let mut reported = None;
            loop {
                let Some(generation) = watch.wait_for_capture(true) else { return };
                match screen.resolve() {
                    Ok(_) => break,
                    Err(WatchError::Unavailable(message)) => watch.report_failure(message, on_event.as_ref(), &generation, &mut reported),
                    Err(WatchError::Replaced) => return watch.retire(&screen.name, on_event.as_ref()),
                }
            }
            if !modifiers.is_empty() && stream_live(&screen, &on_event, &modifiers, &watch) {
                return;
            }
            let mut events_error = follow_display(screen.clone(), watch.clone(), on_event.clone(), Some(period)).err().map(|e| format!("couldn't follow screen {}: {e}", screen.name));
            let poll_for_pictures = events_error.is_some();
            // Keep capture activity out of the directory watched by screen inventory.
            let views = screens::dir().join("views");
            let _ = std::fs::create_dir_all(&views);
            mark(&watch.dirty);
            let mut retry = false;
            while let Some(generation) = watch.wait_for_capture(retry || poll_for_pictures) {
                let began = Instant::now();
                if let Some(message) = &events_error {
                    watch.report_failure(message.clone(), on_event.as_ref(), &generation, &mut reported);
                }
                let shot = screen.while_current(|s| take_picture_bounded(s, &views, &watch, &generation));
                if watch.stop.load(Ordering::Acquire) {
                    break;
                }
                if !generation.is_current() {
                    continue;
                }
                match shot {
                    Ok(shot) => {
                        retry = false;
                        #[cfg(test)]
                        tests::pause_fallback_delivery(|| {
                            if matches!(screen.resolve(), Err(WatchError::Replaced)) {
                                watch.retire(&screen.name, on_event.as_ref());
                            }
                        });
                        if watch.publish(CaptureEvent::Rgba(Arc::new(shot)), on_event.as_ref(), &generation) {
                            events_error = None;
                            reported = None;
                        }
                    }
                    Err(WatchError::Unavailable(message)) => {
                        retry = true;
                        watch.report_failure(message, on_event.as_ref(), &generation, &mut reported);
                    }
                    Err(WatchError::Replaced) => return watch.retire(&screen.name, on_event.as_ref()),
                }
                watch.wait_pacing(period.saturating_sub(began.elapsed()));
            }
        });
        if let Err(e) = spawned {
            handle.reopen_on_resume = true;
            handle.watch.fail_closed(format!("couldn't watch screen {name}: {e}"), report_failure.as_ref());
        }
        Box::new(handle)
    }

    fn set_controlled(&self, on: bool) -> Result<(), String> {
        self.set_controlled_in(&screens::dir(), on)
    }

    fn local_control_source(&self) -> Option<&LocalScreenSource> {
        Some(self)
    }

    fn release_control(&self, final_events: Vec<SyntheticEvent>) -> Result<(), String> {
        // Non-blocking on the UI thread: `screen-input` retains `ControlLock`
        // until final releases finish on the pinned session, then unlocks.
        self.finish_control_session(final_events, false)
    }

    fn release_control_and_wait(&self, final_events: Vec<SyntheticEvent>) -> Result<(), String> {
        // Worker-thread path (e.g. before `stop()`): wait for `screen-input`
        // to finish releasing held keys and drop `ControlLock`, returning Err on
        // timeout (Astra #3 / Neon #3).
        self.finish_control_session(final_events, true)
    }

    fn send_input(&self, events: Vec<SyntheticEvent>) {
        if events.is_empty() {
            return;
        }
        if let Some(session) = self.control.lock().unwrap_or_else(|e| e.into_inner()).active.as_ref() {
            let _ = session.input_tx.send(LocalInputCmd::Events(events));
        }
    }

    fn takes_text(&self) -> bool {
        true
    }

    fn send_text(&self, text: String) {
        if let Some(session) = self.control.lock().unwrap_or_else(|e| e.into_inner()).active.as_ref() {
            let _ = session.input_tx.send(LocalInputCmd::Text(text));
        }
    }

    /// Whether the input connection of the control going on took
    /// `Request::OwnRepeats` (false before the first key makes it).
    fn forwards_repeats(&self) -> bool {
        self.control.lock().unwrap_or_else(|e| e.into_inner()).active.as_ref().is_some_and(|session| session.repeats.load(Ordering::Acquire))
    }

    fn join_clipboard(&self) -> Option<Box<dyn Send>> {
        let display = self.control.lock().unwrap_or_else(|e| e.into_inner()).active.as_ref().map(|s| s.wayland_display.clone())?;
        Some(Box::new(clip::join_display(display)))
    }

    /// Read screen `name`'s history and frames, and again whenever its folder
    /// changes: only what was added, on a worker, for as long as the returned
    /// handle is kept.
    fn follow_history(&self, on_event: Box<dyn Fn(HistoryEvent) + Send + Sync>) -> Box<dyn HistoryHandle> {
        let (tx, rx) = channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        // Install the folder watch BEFORE spawning the worker so no write in
        // the gap between the initial scan and watch setup can be missed.
        let watch = olo_kit::watch::watch([history::dir(&self.id.name)], move |_| {
            let _ = tx.send(());
        });
        self.history_following.store(true, Ordering::Release);
        let stop_bg = stop.clone();
        let following_bg = self.history_following.clone();
        let name = self.id.name.clone();
        let player = self.player.clone();
        let seg_cache = self.seg_cache.clone();
        let failed: Arc<dyn Fn(HistoryEvent) + Send + Sync> = on_event.into();
        let on_event = failed.clone();
        let spawned = std::thread::Builder::new().name("screen-history".into()).spawn(move || {
            let mut reader = history::Reader::default();
            let mut first = true;
            let mut was_unavailable = false;
            let mut frames_read: Option<Instant> = None;
            let mut last_index = Arc::new(FrameIndex::default());
            loop {
                if stop_bg.load(Ordering::Relaxed) {
                    following_bg.store(false, Ordering::Release);
                    return;
                }
                // Astra #10 / Neon #7: emit `HistoryEvent::Failed` when
                // `actions.jsonl` is unreadable or corrupt so `ScreenPane::ask_stop`
                // fails closed instead of treating unreadable history as verified empty.
                let read_frames = match reader.more_checked(&name) {
                    Err(reason) => {
                        if first || !was_unavailable {
                            on_event(HistoryEvent::Failed(reason));
                            was_unavailable = true;
                        }
                        first = false;
                        true
                    }
                    Ok((actions, reset)) => {
                        let recovered = was_unavailable;
                        was_unavailable = false;
                        // The frames: with new actions, or now and then as they come.
                        let due = frames_read.is_none_or(|t| t.elapsed() >= FRAMES_EVERY);
                        let read_frames = first || recovered || reset || !actions.is_empty() || due;
                        let mut frames_changed = false;
                        let mut index_replaced = false;
                        if read_frames {
                            frames_read = Some(Instant::now());
                            if let Ok(dir) = history::dir_checked(&name) {
                                let scan = seg_cache.lock().unwrap_or_else(|e| e.into_inner()).scan(&dir);
                                if first || recovered || scan.changed || scan.replaced {
                                    let frames = scan.segments.iter().flat_map(|s| s.frames.iter().map(|e| olo_screen_codec::FrameMark { at: e.at, key: e.key })).collect();
                                    last_index = Arc::new(FrameIndex { frames, last_size: scan.last_size });
                                    player.lock().unwrap_or_else(|e| e.into_inner()).update(scan.segments);
                                    frames_changed = scan.changed || scan.replaced;
                                    index_replaced = scan.replaced;
                                }
                            }
                        }
                        if first || recovered || reset || !actions.is_empty() || frames_changed {
                            let texts = actions.iter().map(replay::search_text).collect();
                            on_event(HistoryEvent::Loaded {
                                actions,
                                first_action: 0,
                                texts,
                                reset: first || recovered || reset,
                                index_reset: first || recovered || reset || index_replaced,
                                frames: last_index.clone(),
                            });
                        }
                        first = false;
                        read_frames
                    }
                };
                // Until the folder changes (or the watch is dropped: done), or
                // frames left unread are due.
                let changed =
                    if read_frames { rx.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { rx.recv_timeout(FRAMES_EVERY.saturating_sub(frames_read.map_or(Duration::ZERO, |t| t.elapsed()))) };
                match changed {
                    Ok(()) => {
                        std::thread::sleep(SETTLE);
                        while rx.try_recv().is_ok() {}
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        following_bg.store(false, Ordering::Release);
                        return;
                    }
                }
            }
        });
        let watch = if spawned.is_ok() {
            watch
        } else {
            self.history_following.store(false, Ordering::Release);
            failed(HistoryEvent::Failed(olo_kit::tr!("{}: {}", olo_kit::tr!("History"), olo_kit::tr!("Unavailable"))));
            None
        };
        Box::new(LocalHistoryHandle { watch, stop, following: self.history_following.clone() })
    }

    fn frame_at(&self, at_ms: u64) -> Result<Option<(u64, Frame)>, String> {
        let dir = history::screen_dir_in(&history::root_dir(), &self.id.name)?;
        frame_at_in(&dir, &self.player, &self.seg_cache, self.history_following.load(Ordering::Acquire), at_ms)
    }

    fn export_video(&self, actions: Option<&[usize]>, zoom: usize, out: &Path, progress: &mut dyn FnMut(f32) -> bool) -> Result<export::Made, String> {
        export::export(&self.id.name, actions, zoom, olo_video::Choice::Auto, out, progress)
    }

    fn session_started(&self) -> Option<u64> {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).started
    }

    fn launch_identity(&self) -> Option<screens::LaunchIdentity> {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).launch
    }

    fn start(&self) -> Result<ScreenInfo, String> {
        let opts = screens::kept(&self.id.name).unwrap_or_default();
        let screen = screens::start(&self.id.name, &opts)?;
        self.set_launch_identity(Some(screen.launch_identity()));
        let mut info = self.info.lock().unwrap_or_else(|e| e.into_inner());
        info.state = ScreenState::Running;
        info.size = Some((screen.width, screen.height));
        info.scale = screen.scale;
        info.sound = screen.sound;
        Ok(info.clone())
    }

    fn stop(&self) -> Result<(), String> {
        let expected_started = self.session_started();
        self.stop_if_expected(expected_started, None)
    }

    fn stop_if_generation(&self, expected_started: Option<u64>) -> Result<(), String> {
        self.stop_if_expected(expected_started, None)
    }

    fn stop_if_expected(&self, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
        screens::require_valid_name(&self.id.name)?;
        let launch = self.launch_identity().ok_or_else(|| unverified_message(&self.id.name))?;
        if expected_started.is_some_and(|started| started != launch.started) {
            return Err(replaced_message(&self.id.name));
        }
        self.stop_if_launch(launch, expected_last_used)
    }

    fn stop_if_launch(&self, launch: screens::LaunchIdentity, expected_last_used: Option<u64>) -> Result<(), String> {
        self.release_control_for_launch(launch, Vec::new())?;
        screens::stop_confirmed(&self.id.name, launch, expected_last_used)?;
        let mut binding = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if binding.launch == Some(launch) {
            *binding = SessionBinding { revision: binding.revision.wrapping_add(1), ..SessionBinding::default() };
            let mut info = self.info.lock().unwrap_or_else(|e| e.into_inner());
            info.state = ScreenState::Stopped;
            info.controlled = false;
        }
        Ok(())
    }

    fn release_control_for_launch(&self, launch: screens::LaunchIdentity, final_events: Vec<SyntheticEvent>) -> Result<(), String> {
        self.finish_control_attempt(final_events, true, RELEASE_WAIT, None, Some(launch))
    }

    fn clear_history(&self) -> Result<(), String> {
        self.clear_history_expected(None, None)
    }

    fn clear_history_expected(&self, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
        screens::clear_history_if_stopped_expected(&self.id.name, expected_started, expected_last_used)?;
        self.player.lock().unwrap_or_else(|e| e.into_inner()).reset();
        *self.seg_cache.lock().unwrap_or_else(|e| e.into_inner()) = SegmentCache::new();
        self.info.lock().unwrap_or_else(|e| e.into_inner()).last_used_ms = None;
        Ok(())
    }

    fn rename(&self, title: Option<&str>) -> Result<(), String> {
        history::set_title(&self.id.name, title)?;
        let clean = title.map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned);
        self.info.lock().unwrap_or_else(|e| e.into_inner()).title = clean;
        Ok(())
    }

    fn archive(&self, on: bool) -> Result<(), String> {
        let used = self.info().last_used_ms;
        let history = history::ListedHistory::read(&history::root(), &self.id.name)?.filter(|seen| seen.last_used == used);
        screens::archive_listed(&self.id.name, on, history)?;
        let mut info = self.info.lock().unwrap_or_else(|e| e.into_inner());
        info.state = if on { ScreenState::Archived } else { ScreenState::Stopped };
        Ok(())
    }

    fn delete(&self) -> Result<(), String> {
        screens::delete(&self.id.name)
    }

    fn delete_expected(&self, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
        screens::delete_if_stopped_expected(&self.id.name, expected_started, expected_last_used)
    }

    fn give_windows(&self, expected_launch: Option<screens::LaunchIdentity>, to: Option<(u32, String)>) -> Result<moving::Outcome, String> {
        let expected_launch = expected_launch.ok_or_else(|| format!("the session for screen {} could not be verified", self.id.name))?;
        // Keep Stop and Start from replacing the source while Give waits
        // for the two compositors or for an application's answer.
        let _life = screens::try_lock_lifecycle_in(&screens::dir(), &self.id.name)?;
        let screen = screens::get(&self.id.name)?;
        if screen.launch_identity() != expected_launch {
            return Err(format!("screen {} was replaced by a newer session; refusing to move its windows", self.id.name));
        }
        let (index, output) = to.map_or((None, None), |(i, o)| (Some(i), Some(o)));
        moving::give(&screen, None, index, output)
    }

    fn person_workspaces(&self) -> Result<Vec<(String, u32, String)>, String> {
        moving::person_workspaces()
    }
}

#[cfg(test)]
mod tests {
    use crate::screens::fixture_request as next_view_request;
    use std::{
        io::{BufRead as _, BufReader, Read as _, Write as _},
        os::unix::net::UnixListener,
        os::unix::process::CommandExt as _,
        process::{Child, Command},
    };

    use super::*;

    /// How long a test waits for something that must happen, where how soon isn't
    /// what it is about: a deadline so that it can't hang, far past what a busy
    /// machine takes.
    pub(super) const LONG_ENOUGH: Duration = Duration::from_secs(30);

    struct HeldFrame {
        verified: Sender<()>,
        replaced: std::sync::mpsc::Receiver<()>,
    }

    static HOLD_FRAME: Mutex<Option<HeldFrame>> = Mutex::new(None);

    pub(super) fn pause_fallback_delivery(check_replacement: impl FnOnce() + Send) {
        let hold = HOLD_FRAME.lock().unwrap().take();
        if let Some(hold) = hold {
            hold.verified.send(()).unwrap();
            hold.replaced.recv_timeout(LONG_ENOUGH).unwrap();
            std::thread::scope(|scope| scope.spawn(check_replacement).join().unwrap());
        }
    }

    thread_local! {
        static REFUSE_INPUT_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    static REFUSE_LIVE_WORKER: Mutex<Option<&'static str>> = Mutex::new(None);
    pub(super) static HOLD_LIVE_SETUP: AtomicBool = AtomicBool::new(false);
    pub(super) static LIVE_PREVIOUSLY_STREAMED: AtomicBool = AtomicBool::new(false);
    pub(super) static REFUSE_FIRST_BUFFER: AtomicBool = AtomicBool::new(false);
    pub(super) static FIXTURE_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
    static REFUSE_CAPTURE_READ: AtomicBool = AtomicBool::new(false);
    struct ImportGate {
        entered: Sender<()>,
        finish: std::sync::mpsc::Receiver<()>,
    }
    static IMPORT_GATE: Mutex<Option<ImportGate>> = Mutex::new(None);

    pub(super) enum CaptureAttempt {
        Real(Box<Live>),
        RefusedBuffer(Waker),
    }

    impl CaptureAttempt {
        pub(super) fn waker(&self) -> Waker {
            match self {
                Self::Real(live) => live.waker(),
                Self::RefusedBuffer(waker) => waker.clone(),
            }
        }

        pub(super) fn next_frame(&mut self) -> Result<Option<olo_capture::live::LiveFrame>, FrameError> {
            match self {
                Self::Real(live) => live.next_frame(),
                Self::RefusedBuffer(_) => {
                    let gate = IMPORT_GATE.lock().unwrap().take();
                    if let Some(gate) = gate {
                        gate.entered.send(()).unwrap();
                        gate.finish.recv_timeout(LONG_ENOUGH).unwrap();
                    }
                    if REFUSE_CAPTURE_READ.load(Ordering::Acquire) {
                        return Err(FrameError::Capture("fixture capture read failed".into()));
                    }
                    olo_capture::live::fixture_first_buffer_import()
                }
            }
        }
    }
    type PendingConnection = dyn Fn(&Path, &AtomicBool) -> Option<std::io::Error> + Send + Sync;
    static PENDING_CONNECTION: Mutex<Option<Arc<PendingConnection>>> = Mutex::new(None);

    pub(super) fn pending_connection(path: &Path, cancelled: &AtomicBool) -> Option<std::io::Error> {
        let fixture = PENDING_CONNECTION.lock().unwrap().clone()?;
        fixture(path, cancelled)
    }

    pub(super) fn refuse_live_worker(name: &str) -> bool {
        let mut refuse = REFUSE_LIVE_WORKER.lock().unwrap();
        if refuse.as_ref().is_some_and(|wanted| *wanted == name) {
            refuse.take();
            true
        } else {
            false
        }
    }

    pub(super) fn spawn_input_for_test(builder: std::thread::Builder, worker: impl FnOnce() + Send + 'static) -> std::io::Result<JoinHandle<()>> {
        if REFUSE_INPUT_SPAWN.with(|next| next.replace(false)) {
            return Err(std::io::Error::other("fixture refused the input worker"));
        }
        builder.spawn(worker)
    }

    struct WatchFixture {
        session: Child,
        screen: Screen,
    }

    fn fixture_in_private_cwd(test: &str) -> bool {
        if crate::private_test_process(test, "screen-fixture-") {
            return true;
        }
        screens::keep_in_test_folders("screens".into());
        false
    }

    #[test]
    fn safety_fix1_watch_fixture_rejects_mismatched_child_paths() {
        let test = "local::tests::safety_fix1_watch_fixture_rejects_mismatched_child_paths";
        let scratch = crate::test_dir::new("watch-bad-marker-");
        if olo_kit::lint::own_program_with(test, |cmd| {
            cmd.current_dir(scratch.path())
                .env("TMPDIR", scratch.path())
                .env("XDG_CONFIG_HOME", scratch.path().join("other-config"))
                .env("OLO_SCREEN_TEST_DIR", scratch.path())
                .env("OLO_SCREEN_TEST_NAME", test);
        })
        .is_some()
        {
            return;
        }
        let result = std::panic::catch_unwind(|| fixture_in_private_cwd(concat!(module_path!(), "::safety_fix1_watch_fixture_rejects_mismatched_child_paths")));
        assert!(result.is_err());
        assert!(!Path::new("screens").exists());
    }

    impl WatchFixture {
        fn new(name: &str, socket: &str) -> Self {
            let session = Command::new("/usr/bin/sleep").arg0("olo-session").arg("75").env_clear().env("OLO_SCREEN", name).env("XDG_RUNTIME_DIR", screens::runtime_dir()).spawn().unwrap();
            Self::from_child(name, socket, session)
        }

        fn from_child(name: &str, socket: &str, session: Child) -> Self {
            let screen = Screen {
                name: name.into(),
                wayland_display: format!("{socket}.wayland"),
                olo_socket: format!("{socket}.sock").into(),
                pid: session.id() as i32,
                width: 800,
                height: 600,
                scale: 1.0,
                sound: false,
                started: 1000,
                launch_token: Some([1; 16]),
                bus: None,
                a11y: None,
            };
            Self { session, screen }
        }

        fn descriptor(&self) -> PathBuf {
            screens::dir().join(format!("{}.json", self.screen.name))
        }

        fn publish(&self) {
            let dir = screens::dir();
            std::fs::create_dir_all(&dir).unwrap();
            let until = Instant::now() + LONG_ENOUGH;
            while !screens::is_screen_session_alive_in(&dir, self.screen.pid, &self.screen.name, None) {
                assert!(Instant::now() < until, "the fixture session did not become visible in procfs");
                std::thread::sleep(Duration::from_millis(5));
            }
            olo_protocol::updates::write_atomic(&self.descriptor(), &serde_json::to_vec(&self.screen).unwrap()).unwrap();
            assert_eq!(screens::get(&self.screen.name).unwrap().launch_identity(), self.screen.launch_identity());
        }
    }

    impl Drop for WatchFixture {
        fn drop(&mut self) {
            let _ = self.session.kill();
            let _ = self.session.wait();
            let _ = std::fs::remove_file(self.descriptor());
        }
    }

    #[test]
    fn ownership_followup_non_utf8_process_name_keeps_identity_and_peer() {
        const CHILD: &str = "OLO_SCREEN_RAW_COMM_FIXTURE";
        const TEST: &str = "local::tests::ownership_followup_non_utf8_process_name_keeps_identity_and_peer";
        const ARGS: [&str; 3] = ["--exact", TEST, "--test-threads=1"];
        // SAFETY: getppid() has no preconditions.
        let parent = unsafe { libc::getppid() };
        if std::env::var(CHILD).ok().and_then(|marker| marker.parse::<libc::pid_t>().ok()) == Some(parent)
            && std::env::args_os().eq(std::iter::once("olo-session").chain(ARGS).map(std::ffi::OsString::from))
        {
            let pid = std::process::id();
            // libtest may execute this function on a worker thread. Set the
            // process leader's comm, which /proc/PID/stat reports.
            std::fs::write(format!("/proc/self/task/{pid}/comm"), b"olo)\xff (x)").unwrap();
            let _ = std::io::stdin().read(&mut [0]);
            return;
        }
        if fixture_in_private_cwd(TEST) {
            return;
        }
        let session = Command::new(std::env::current_exe().unwrap())
            .arg0("olo-session")
            .args(ARGS)
            .env_clear()
            .env(CHILD, std::process::id().to_string())
            .env("OLO_SCREEN", "raw-comm")
            .env("XDG_RUNTIME_DIR", screens::runtime_dir())
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let fixture = WatchFixture::from_child("raw-comm", "raw", session);
        fixture.publish();
        let pid = fixture.screen.pid;
        let until = Instant::now() + LONG_ENOUGH;
        while !std::fs::read(format!("/proc/{pid}/stat")).is_ok_and(|stat| std::str::from_utf8(&stat).is_err()) {
            assert!(Instant::now() < until, "fixture comm did not contain raw bytes");
            std::thread::sleep(Duration::from_millis(5));
        }
        let start_ticks_known = screens::proc_start_ticks(pid).is_some();
        let peer_verified = peer_belongs_to_session(pid, std::process::id() as i32);
        assert_eq!((start_ticks_known, peer_verified), (true, true));
        println!("raw comm identity and peer verified");
    }

    #[test]
    fn ownership_fix2_inherited_raw_comm_marker_does_not_skip_assertions() {
        let test = "local::tests::ownership_followup_non_utf8_process_name_keeps_identity_and_peer";
        for marker in ["0".to_owned(), std::process::id().to_string()] {
            let scratch = crate::test_dir::new("raw-comm-parent-");
            let path = scratch.path();
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture", "--include-ignored"])
                .current_dir(path)
                .env("OLO_LINT_OWN_PROGRAM", format!("{} {test}", std::process::id()))
                .env("OLO_SCREEN_TEST_NAME", test)
                .env("OLO_SCREEN_TEST_DIR", path)
                .env("TMPDIR", path)
                .env("HOME", path)
                .env("XDG_RUNTIME_DIR", ".")
                .env("XDG_CONFIG_HOME", path.join("config"))
                .env("XDG_STATE_HOME", path.join("state"))
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .env_remove("OLO_SOCKET")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env("OLO_SCREEN_RAW_COMM_FIXTURE", &marker)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut checked = false;
            let result = olo_kit::lint::follow(child, olo_kit::lint::HANG_GUARD, |line| checked |= line.contains("raw comm identity and peer verified"));
            assert!(matches!(result, Ok(ref followed) if followed.status.success()));
            assert!(checked, "the normal test process entered the helper branch with inherited marker {marker}");
        }
    }

    #[test]
    fn deadlines_local_input_connect_refuses_an_expired_budget() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_local_input_connect_refuses_an_expired_budget")) {
            return;
        }
        let listener = UnixListener::bind("input.sock").unwrap();
        listener.set_nonblocking(true).unwrap();
        let pinned = PinnedSession::pin(std::process::id() as i32, "input.sock".into());
        assert!(pinned.connect_verified(Instant::now()).is_none(), "input connected after its deadline");
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn deadlines_local_input_request_keeps_the_connect_budget() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_local_input_request_keeps_the_connect_budget")) {
            return;
        }
        let listener = UnixListener::bind("reply.sock").unwrap();
        let pinned = PinnedSession::pin(std::process::id() as i32, "reply.sock".into());
        let budget = Duration::from_millis(200);
        let mut client = pinned.connect_verified(Instant::now() + budget).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        writeln!(peer, "{{\"type\":\"ok\"}}").unwrap();
        std::thread::sleep(budget);
        assert!(matches!(client.request(&Request::OwnInput), Err(olo_protocol::ClientError::Io(e)) if e.kind() == std::io::ErrorKind::TimedOut), "input request got a new deadline after connect");
    }

    /// Text and keys reach the screen in the order they were typed, though
    /// keys that wait are sent together.
    #[test]
    fn text_goes_to_the_screen_in_its_place_among_the_keys() {
        if fixture_in_private_cwd(concat!(module_path!(), "::text_goes_to_the_screen_in_its_place_among_the_keys")) {
            return;
        }
        let listener = UnixListener::bind("text.sock").unwrap();
        let pinned = PinnedSession::pin(std::process::id() as i32, "text.sock".into());
        let (input, worker) = spawn_bound_input_worker("text".into(), pinned, Arc::default(), LONG_ENOUGH).unwrap();
        let events = |key| vec![SyntheticEvent::Key { key, pressed: true }, SyntheticEvent::Key { key, pressed: false }];
        for sent in [LocalInputCmd::Events(events(30)), LocalInputCmd::Text("ü".into()), LocalInputCmd::Events(events(48))] {
            input.send(sent).unwrap();
        }
        drop(input);
        let (peer, _) = listener.accept().unwrap();
        let mut said = Vec::new();
        for line in BufReader::new(&peer).lines() {
            said.push(serde_json::from_str::<Request>(&line.unwrap()).unwrap());
            writeln!(&peer, "{{\"type\":\"ok\"}}").unwrap();
        }
        assert_eq!(said, [Request::OwnInput, Request::OwnRepeats, Request::Synthetic { events: events(30) }, Request::InsertText { text: "ü".into() }, Request::Synthetic { events: events(48) }]);
        worker.join().unwrap();
    }

    /// The input connection asks, once its input is its own, that the keys
    /// it presses repeat only when it says so (`OwnRepeats`), and only a
    /// screen that took that is sent the person's repeats. (Faults: the pane
    /// wasn't told that the screen took it, so its held keys repeated by the
    /// screen's timer still; and a screen from before the request, which
    /// refuses a request with a repeat in it whole, lost the release sent
    /// beside the repeat, and the key went on repeating there.)
    #[test]
    fn a_screen_is_sent_the_persons_repeats_only_where_it_takes_them() {
        let folder = crate::test_dir::with_limit("olo-local-repeats-", 107 - "/older.sock".len());
        for takes in [false, true] {
            let dir = folder.path().to_owned();
            crate::test_wait::guarded(move || {
                let name = if takes { "takes" } else { "older" };
                let sock_path = dir.join(format!("{name}.sock"));
                let listener = UnixListener::bind(&sock_path).unwrap();
                let src = LocalScreenSource::from_stopped(name, None, false, None);
                let lock = screens::try_acquire_control_in(&dir.join("rt"), name).unwrap();
                let pinned = PinnedSession::pin(std::process::id() as i32, sock_path);
                src.begin_control_session(pinned, "wayland-test".into(), lock, LONG_ENOUGH, None).unwrap();
                let key = |pressed| SyntheticEvent::Key { key: 30, pressed };
                src.send_input(vec![key(true)]);
                let (peer, _) = listener.accept().unwrap();
                let mut peer = BufReader::new(peer);
                let mut answer = |reply: &str| {
                    let mut line = String::new();
                    peer.read_line(&mut line).unwrap();
                    writeln!(peer.get_mut(), "{reply}").unwrap();
                    serde_json::from_str::<Request>(&line).unwrap()
                };
                let (ok, older) = (r#"{"type":"ok"}"#, r#"{"type":"error","message":"bad request: unknown variant `own_repeats`"}"#);
                assert_eq!(answer(ok), Request::OwnInput);
                assert_eq!(answer(if takes { ok } else { older }), Request::OwnRepeats);
                assert_eq!(answer(ok), Request::Synthetic { events: vec![key(true)] });
                assert_eq!(src.forwards_repeats(), takes, "the pane would forward the person's repeats");
                // (In one request, as the worker sends what waited behind a
                // reply.)
                let repeat = SyntheticEvent::Repeat { key: 30 };
                src.send_input(vec![repeat.clone(), key(false)]);
                let sent = if takes { vec![repeat, key(false)] } else { vec![key(false)] };
                assert_eq!(answer(ok), Request::Synthetic { events: sent });
                src.release_control(Vec::new()).unwrap();
                assert_eq!(answer(ok), Request::ReleaseInput);
                src.finish_control_session_with_timeout(Vec::new(), true, LONG_ENOUGH).unwrap();
            });
        }
    }

    #[test]
    fn deadlines_local_reports_picture_worker_spawn_failure() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_local_reports_picture_worker_spawn_failure")) {
            return;
        }
        let fixture = WatchFixture::new("picture-worker", "unused");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        *REFUSE_LIVE_WORKER.lock().unwrap() = Some("screen-picture");
        let (_watch, rx) = watch_events(&source, Vec::new());
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(LiveEvent::Failed(_))), "no failure followed a refused picture worker");
    }

    #[test]
    fn capture_fix1_first_buffer_failure_requests_a_fallback_picture() {
        if fixture_in_private_cwd(concat!(module_path!(), "::capture_fix1_first_buffer_failure_requests_a_fallback_picture")) {
            return;
        }
        let fixture = WatchFixture::new("first-buffer", "buffer");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        REFUSE_FIRST_BUFFER.store(true, Ordering::Release);
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (_watch, events) = watch_events(&source, vec![0]);
        assert!(answer_view_picture(&listener), "a first-buffer import failure did not request a picture");
        assert!(matches!(events.recv_timeout(LONG_ENOUGH), Ok(LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. })));
    }

    #[test]
    fn safety_frame_errors_keep_the_reconnect_path_after_streaming() {
        if fixture_in_private_cwd(concat!(module_path!(), "::safety_frame_errors_keep_the_reconnect_path_after_streaming")) {
            return;
        }
        let fixture = WatchFixture::new("streamed-buffer", "streamed");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        REFUSE_FIRST_BUFFER.store(true, Ordering::Release);
        for was_streaming in [true, false] {
            LIVE_PREVIOUSLY_STREAMED.store(was_streaming, Ordering::Release);
            REFUSE_CAPTURE_READ.store(!was_streaming, Ordering::Release);
            let (mut watch, events) = watch_events(&source, vec![0]);
            let expected = if was_streaming { "fixture failed to import the first buffer" } else { "fixture capture read failed" };
            assert!(matches!(events.recv_timeout(LONG_ENOUGH), Ok(LiveEvent::Capture { event: CaptureEvent::Failed(message), .. }) if message == expected));
            watch.stop();
        }
    }

    #[test]
    fn safety_a_cancelled_import_failure_retries_live_after_resume() {
        if fixture_in_private_cwd(concat!(module_path!(), "::safety_a_cancelled_import_failure_retries_live_after_resume")) {
            return;
        }
        let fixture = WatchFixture::new("paused-import", "paused");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        REFUSE_FIRST_BUFFER.store(true, Ordering::Release);
        let (entered, importing) = channel();
        let (release, finish) = channel();
        *IMPORT_GATE.lock().unwrap() = Some(ImportGate { entered, finish });
        let (mut watch, events) = watch_events(&source, vec![0]);
        importing.recv_timeout(LONG_ENOUGH).unwrap();
        watch.set_paused(true);
        release.send(()).unwrap();
        watch.set_paused(false);
        assert!(answer_view_picture(&listener));
        assert!(matches!(events.recv_timeout(LONG_ENOUGH), Ok(LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. })));
        assert_eq!(FIXTURE_ATTEMPTS.load(Ordering::Relaxed), 2, "an obsolete import failure skipped the live retry");
    }

    #[test]
    fn capture_cluster_pause_and_stop_cancel_the_wayland_handshake() {
        if fixture_in_private_cwd(concat!(module_path!(), "::capture_cluster_pause_and_stop_cancel_the_wayland_handshake")) {
            return;
        }
        let fixture = WatchFixture::new("capture-setup", "setup");
        let listener = UnixListener::bind(&fixture.screen.wayland_display).unwrap();
        std::fs::hard_link(&fixture.screen.wayland_display, screens::runtime_dir().join(&fixture.screen.wayland_display)).unwrap();
        listener.set_nonblocking(true).unwrap();
        fixture.publish();
        // The peer must close because pause or Stop cancelled setup, not because
        // the handshake itself reached its deadline.
        HOLD_LIVE_SETUP.store(true, Ordering::Release);
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (mut watch, _events) = watch_events(&source, vec![0]);
        let ready = || {
            let until = Instant::now() + LONG_ENOUGH;
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(LONG_ENOUGH)).unwrap();
                        stream.read_exact(&mut [0]).unwrap();
                        return stream;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                    Err(e) => panic!("capture setup did not reach its registry: {e}"),
                }
            }
        };
        let mut first = ready();
        watch.set_paused(true);
        let paused = first.read_to_end(&mut Vec::new());
        drop(first);
        assert!(paused.is_ok(), "pausing did not end the first setup: {paused:?}");
        watch.set_paused(false);
        let mut second = ready();
        watch.stop();
        let stopped = second.read_to_end(&mut Vec::new());
        assert!(stopped.is_ok(), "stopping did not end the resumed setup: {stopped:?}");
    }

    #[test]
    fn capture_cluster_resume_retries_a_picture_worker_spawn() {
        if fixture_in_private_cwd(concat!(module_path!(), "::capture_cluster_resume_retries_a_picture_worker_spawn")) {
            return;
        }
        use crate::pane::{ScreenPane, Tab};
        let fixture = WatchFixture::new("resume-picture", "resume");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let _lint = olo_kit::lint::Lint::new();
        let source = Arc::new(LocalScreenSource::from_running(&fixture.screen, None, None));
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Resume capture", 800.0, 600.0), move |cx| {
            let mut pane = ScreenPane::new(Tab::Live, cx);
            *REFUSE_LIVE_WORKER.lock().unwrap() = Some("screen-picture");
            pane.set_source(Some(source), cx);
            pane
        });
        let (send, selected) = channel();
        window.with(move |cx| {
            cx.update_main_view(|pane: &mut ScreenPane, cx| {
                pane.set_tab(Tab::History, cx);
                pane.set_tab(Tab::Live, cx);
            })
            .unwrap();
            send.send(()).unwrap();
        });
        selected.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(answer_view_picture(&listener), "returning to Live did not reopen the picture worker");
        window.close();
    }

    #[test]
    fn deadlines_local_reports_subscription_worker_failure_and_keeps_pictures() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_local_reports_subscription_worker_failure_and_keeps_pictures")) {
            return;
        }
        let fixture = WatchFixture::new("events-worker", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        *REFUSE_LIVE_WORKER.lock().unwrap() = Some("screen-events");
        let (_watch, rx) = watch_events(&source, Vec::new());
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(LiveEvent::Capture { event: CaptureEvent::Failed(_), .. })), "no failure followed a refused subscription worker");
        for _ in 0..2 {
            assert!(answer_view_picture(&listener));
            assert!(matches!(rx.recv_timeout(LONG_ENOUGH), Ok(LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. })));
        }
    }

    #[test]
    fn deadlines_local_reports_an_outage_when_live_cannot_reopen() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_local_reports_an_outage_when_live_cannot_reopen")) {
            return;
        }
        let fixture = WatchFixture::new("live-reopen", "absent");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        LIVE_PREVIOUSLY_STREAMED.store(true, Ordering::Release);
        let (_watch, rx) = watch_events(&source, vec![0]);
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(LiveEvent::Capture { event: CaptureEvent::Failed(_), .. })), "lost live capture never reported its outage");
    }

    #[test]
    fn deadlines_local_stop_refuses_a_same_second_replacement() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_local_stop_refuses_a_same_second_replacement")) {
            return;
        }
        let mut fixture = WatchFixture::new("stop-launch", "unused");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let first = fixture.screen.launch_identity();
        fixture.screen.launch_token = Some([2; 16]);
        fixture.publish();
        assert!(source.stop().is_err(), "Stop accepted the replacement launch");
        assert!(fixture.session.try_wait().unwrap().is_none());
        assert_eq!(screens::get(&fixture.screen.name).unwrap().launch_identity(), fixture.screen.launch_identity());
        source.set_launch_identity(Some(fixture.screen.launch_identity()));
        source.set_controlled(true).unwrap();
        assert!(source.release_control_for_launch(first, Vec::new()).is_err());
        assert!(screens::dir().join("stop-launch.control").exists(), "a stale Stop released the replacement launch");
        source.stop_if_launch(fixture.screen.launch_identity(), None).unwrap();
        assert!(fixture.session.try_wait().unwrap().is_some(), "a confirmed Stop did not end the current launch");
    }

    #[test]
    fn deadlines_local_discards_a_picture_from_before_resume() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_local_discards_a_picture_from_before_resume")) {
            return;
        }
        let fixture = WatchFixture::new("watch-pause-generation", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (verified, shot_verified) = channel();
        let (resume, resumed) = channel();
        *HOLD_FRAME.lock().unwrap() = Some(HeldFrame { verified, replaced: resumed });
        let (mut watch, rx) = watch_events(&source, Vec::new());
        assert!(answer_view_picture(&listener));
        shot_verified.recv_timeout(LONG_ENOUGH).unwrap();
        watch.set_paused(true);
        watch.set_paused(false);
        resume.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Some((mut peer, request)) = next_view_request(&listener, deadline) {
            if let Request::Screenshot { path, .. } = request {
                let rgba = [1u32.to_le_bytes(), 1u32.to_le_bytes(), [90, 30, 40, 255]].concat();
                std::fs::write(path, rgba).unwrap();
                writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
                let LiveEvent::Capture { event: CaptureEvent::Rgba(shot), .. } = rx.recv_timeout(LONG_ENOUGH).unwrap() else { panic!("the resumed watch did not deliver a picture") };
                assert_eq!(shot.rgba[0], 90, "the watch delivered a picture captured before resuming");
                return;
            }
        }
        panic!("the resumed watch did not request a picture");
    }

    fn take_fixture_screenshot(listener: &UnixListener) -> (BufReader<UnixStream>, PathBuf) {
        let deadline = Instant::now() + LONG_ENOUGH;
        while let Some((mut peer, request)) = next_view_request(listener, deadline) {
            match request {
                Request::Screenshot { path, .. } => return (peer, path.into()),
                Request::SubscribeTo { .. } => acknowledge_fixture_subscription(peer.get_mut()),
                other => panic!("unexpected fixture request: {other:?}"),
            }
        }
        panic!("the watch did not request a screenshot");
    }

    fn publish_fixture_screenshot(path: &Path, pixel: u8) -> std::io::Result<()> {
        let mut part = path.as_os_str().to_owned();
        part.push(".part");
        let rgba = [1u32.to_le_bytes(), 1u32.to_le_bytes(), [pixel, 30, 40, 255]].concat();
        std::fs::write(&part, rgba)?;
        std::fs::rename(&part, path)
    }

    #[test]
    fn deadlines_fix1_late_screenshot_cannot_replace_the_resumed_picture() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_fix1_late_screenshot_cannot_replace_the_resumed_picture")) {
            return;
        }
        let fixture = WatchFixture::new("watch-screenshot-path", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (mut watch, rx) = watch_events(&source, Vec::new());
        let (mut earlier, earlier_path) = take_fixture_screenshot(&listener);
        watch.set_paused(true);
        watch.set_paused(false);
        let (mut current, current_path) = take_fixture_screenshot(&listener);
        publish_fixture_screenshot(&current_path, 90).unwrap();
        let late_save = publish_fixture_screenshot(&earlier_path, 20);
        let _ = writeln!(earlier.get_mut(), "{{\"type\":\"ok\"}}");
        writeln!(current.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
        let LiveEvent::Capture { event: CaptureEvent::Rgba(shot), .. } = rx.recv_timeout(LONG_ENOUGH).unwrap() else { panic!("no resumed picture arrived") };
        assert_eq!(shot.rgba[0], 90, "the late save replaced the resumed picture");
        assert_eq!(late_save.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(!earlier_path.parent().unwrap().exists() && !current_path.parent().unwrap().exists(), "a screenshot left its request directory behind");
    }

    #[test]
    fn deadlines_fix1_pending_connects_are_cancelled_across_resume() {
        if fixture_in_private_cwd(concat!(module_path!(), "::deadlines_fix1_pending_connects_are_cancelled_across_resume")) {
            return;
        }
        let mut fixture = WatchFixture::new("watch-pending-connect", "original");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let old_path = fixture.screen.olo_socket.clone();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_gate = gate.clone();
        let (entered, entering) = channel();
        let (cancelled, outcomes) = channel();
        *PENDING_CONNECTION.lock().unwrap() = Some(Arc::new(move |path, flag| {
            if path != old_path {
                return None;
            }
            entered.send(()).unwrap();
            let hold = worker_gate.0.lock().unwrap();
            let (_hold, wait) = worker_gate.1.wait_timeout_while(hold, LONG_ENOUGH, |ready| !*ready).unwrap();
            assert!(!wait.timed_out(), "the fixture did not resume the pending connect");
            let was_cancelled = flag.load(Ordering::Acquire);
            cancelled.send(was_cancelled).unwrap();
            Some(if was_cancelled { std::io::ErrorKind::Interrupted } else { std::io::ErrorKind::TimedOut }.into())
        }));
        let (mut watch, rx) = watch_events(&source, Vec::new());
        entering.recv_timeout(LONG_ENOUGH).unwrap();
        entering.recv_timeout(LONG_ENOUGH).unwrap();
        watch.set_paused(true);
        fixture.screen.olo_socket = "resumed.sock".into();
        let resumed = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        watch.set_paused(false);
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let result = [outcomes.recv_timeout(LONG_ENOUGH).unwrap(), outcomes.recv_timeout(LONG_ENOUGH).unwrap()];
        assert_eq!(result, [true, true], "a pending connection lost its cancellation after resume");
        let deadline = Instant::now() + LONG_ENOUGH;
        let (mut saw_picture, mut saw_subscription) = (false, false);
        while !(saw_picture && saw_subscription) {
            let (mut peer, request) = next_view_request(&resumed, deadline).expect("both workers should reconnect");
            match request {
                Request::SubscribeTo { events } => {
                    assert_eq!(events, [EventKind::Painted, EventKind::Outputs]);
                    saw_subscription = true;
                }
                Request::Screenshot { path, .. } => {
                    fixture_pixels(Path::new(&path));
                    saw_picture = true;
                }
                other => panic!("unexpected fixture request: {other:?}"),
            }
            writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
        }
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
    }

    fn watch_events(source: &LocalScreenSource, modifiers: Vec<u64>) -> (Box<dyn LiveHandle>, std::sync::mpsc::Receiver<LiveEvent>) {
        let (tx, rx) = channel();
        let callback = move |event| {
            let _ = tx.send(event);
        };
        (source.watch_live(modifiers, Box::new(callback)), rx)
    }

    fn answer_view_picture(listener: &UnixListener) -> bool {
        let deadline = Instant::now() + LONG_ENOUGH;
        while let Some((mut peer, request)) = next_view_request(listener, deadline) {
            match request {
                Request::Screenshot { path, .. } => {
                    fixture_pixels(Path::new(&path));
                    writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
                    return true;
                }
                Request::SubscribeTo { .. } => acknowledge_fixture_subscription(peer.get_mut()),
                other => panic!("unexpected fixture request: {other:?}"),
            }
        }
        false
    }

    fn fixture_pixels(path: &Path) {
        let parent = path.parent().unwrap().canonicalize().unwrap();
        assert!(parent.starts_with(screens::dir().join("views").canonicalize().unwrap()));
        let pixels = [1u32.to_le_bytes(), 1u32.to_le_bytes(), [20, 30, 40, 255]].concat();
        std::fs::write(path, pixels).unwrap();
    }

    fn acknowledge_fixture_subscription(peer: &mut UnixStream) {
        if let Err(e) = writeln!(peer, "{{\"type\":\"ok\"}}") {
            assert!(matches!(e.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset), "{e}");
        }
    }

    fn recovered_subscription(listener: &UnixListener, rx: &std::sync::mpsc::Receiver<LiveEvent>, absent: &str) -> BufReader<UnixStream> {
        let deadline = Instant::now() + LONG_ENOUGH;
        while let Some((mut peer, request)) = next_view_request(listener, deadline) {
            match request {
                Request::Screenshot { path, .. } => {
                    fixture_pixels(Path::new(&path));
                    writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
                    // A picture can arrive before either subscription. Account
                    // for its callback before checking the next display event.
                    assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
                }
                Request::SubscribeTo { events } => {
                    assert_eq!(events, [EventKind::Painted, EventKind::Outputs]);
                    return peer;
                }
                other => panic!("unexpected fixture request: {other:?}"),
            }
        }
        panic!("{absent}");
    }

    fn start_painted_subscription(painted: &mut BufReader<UnixStream>) {
        writeln!(painted.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
        let mut line = String::new();
        painted.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::Outputs);
    }

    fn draw_through_subscription(listener: &UnixListener, painted: &mut BufReader<UnixStream>, rx: &std::sync::mpsc::Receiver<LiveEvent>, displays: bool) {
        // Finish captures already requested during reconnect before sending the paint.
        let quiet = Duration::from_secs_f64(2.0 / FPS);
        while let Some((mut peer, request)) = next_view_request(listener, Instant::now() + quiet) {
            let Request::Screenshot { path, .. } = request else { panic!("unexpected fixture request: {request:?}") };
            fixture_pixels(Path::new(&path));
            writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
            assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
        }
        if displays {
            let display = |scale| {
                serde_json::json!({"name":"HEADLESS-1","make":"Olo","model":"Headless","physical_size_mm":[0,0],
                "modes":[], "current_mode":{"width":800,"height":600,"refresh":60000},"position":[0,0],"scale":scale})
            };
            for (reply, expected) in
                [(serde_json::json!({"type":"outputs","outputs":[display(1.5)]}), 1.5), (serde_json::json!({"type":"event","event":{"type":"outputs_changed","outputs":[display(2.0)]}}), 2.0)]
            {
                writeln!(painted.get_mut(), "{reply}").unwrap();
                assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Scale(s), .. } if s == expected));
            }
        } else {
            // A refused snapshot must leave the paint subscription intact.
            writeln!(painted.get_mut(), "{{\"type\":\"error\",\"message\":\"unknown request\"}}").unwrap();
        }
        writeln!(painted.get_mut(), "{}", serde_json::to_string(&Reply::Event { event: Event::Painted { output: "fixture".into() } }).unwrap()).unwrap();
        assert!(answer_view_picture(listener), "a paint on the recovered subscription did not request a picture");
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
    }

    #[test]
    fn local_painted_recovers_after_an_initial_socket_failure() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_painted_recovers_after_an_initial_socket_failure")) {
            return;
        }
        let fixture = WatchFixture::new("watch-socket-recovery", "screen");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (_watch, rx) = watch_events(&source, Vec::new());
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Failed(_), .. }));
        std::thread::sleep(2 * LIVE_RETRY);

        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        let mut painted = recovered_subscription(&listener, &rx, "the event worker never connected once the socket appeared");
        start_painted_subscription(&mut painted);
        assert!(answer_view_picture(&listener));
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
        draw_through_subscription(&listener, &mut painted, &rx, false);
    }

    #[test]
    fn local_painted_reconnects_after_subscription_eof() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_painted_reconnects_after_subscription_eof")) {
            return;
        }
        let fixture = WatchFixture::new("watch-painted-eof", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (mut watch, rx) = watch_events(&source, Vec::new());
        let mut painted = recovered_subscription(&listener, &rx, "the first subscription never opened");
        start_painted_subscription(&mut painted);
        drop(painted);

        let mut painted = recovered_subscription(&listener, &rx, "the event worker never reconnected after EOF");
        start_painted_subscription(&mut painted);
        assert!(answer_view_picture(&listener));
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
        draw_through_subscription(&listener, &mut painted, &rx, true);
        watch.set_paused(true);
        assert_eq!(painted.read(&mut [0; 1]).unwrap(), 0);
        assert!(next_view_request(&listener, Instant::now() + 2 * LIVE_RETRY).is_none());
        watch.set_paused(false);
        let _painted = recovered_subscription(&listener, &rx, "the event worker never reconnected on resume");
    }

    #[test]
    fn local_painted_handshake_eof_keeps_pictures_current() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_painted_handshake_eof_keeps_pictures_current")) {
            return;
        }
        let fixture = WatchFixture::new("watch-painted-handshake-eof", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (mut watch, rx) = watch_events(&source, Vec::new());
        let deadline = Instant::now() + LONG_ENOUGH;
        let mut subscriptions = 0;
        let mut pixels = Vec::new();
        while subscriptions < 3 || pixels.len() < 3 {
            let Some((mut peer, request)) = next_view_request(&listener, deadline) else { break };
            match request {
                Request::SubscribeTo { events } => {
                    assert_eq!(events, [EventKind::Painted, EventKind::Outputs]);
                    subscriptions += 1;
                }
                Request::Screenshot { path, .. } => {
                    let px = pixels.len() as u8 + 1;
                    let rgba = [1u32.to_le_bytes(), 1u32.to_le_bytes(), [px, 30, 40, 255]].concat();
                    std::fs::write(path, rgba).unwrap();
                    writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
                    let LiveEvent::Capture { event: CaptureEvent::Rgba(shot), .. } = rx.recv_timeout(LONG_ENOUGH).unwrap() else { panic!("the watch did not deliver the picture") };
                    pixels.push(shot.rgba[0]);
                }
                other => panic!("unexpected fixture request: {other:?}"),
            }
        }
        assert!(subscriptions >= 3, "the fixture did not see repeated subscriptions");
        assert!(pixels.starts_with(&[1, 2, 3]), "handshake EOF left Live without fresh pictures: {pixels:?}");

        let mut painted = recovered_subscription(&listener, &rx, "the next subscription never opened");
        watch.set_paused(true);
        assert_eq!(painted.read(&mut [0; 1]).unwrap(), 0);
        let deadline = Instant::now() + 2 * LIVE_RETRY;
        // The last visible retry may already have started a picture.
        if let Some((peer, request)) = next_view_request(&listener, deadline) {
            assert!(matches!(request, Request::Screenshot { .. }), "the paused watch retried its subscription");
            drop(peer);
            assert!(next_view_request(&listener, deadline).is_none(), "the paused watch kept requesting pictures");
        }
        watch.set_paused(false);
        let _painted = recovered_subscription(&listener, &rx, "the event worker never retried on resume");
    }

    #[test]
    fn local_watch_never_delivers_a_verified_frame_after_retirement() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_watch_never_delivers_a_verified_frame_after_retirement")) {
            return;
        }
        let mut fixture = WatchFixture::new("watch-frame-retired", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (verified, shot_verified) = channel();
        let (replacement, replaced) = channel();
        *HOLD_FRAME.lock().unwrap() = Some(HeldFrame { verified, replaced });
        let (_watch, rx) = watch_events(&source, Vec::new());
        assert!(answer_view_picture(&listener));
        shot_verified.recv_timeout(LONG_ENOUGH).unwrap();
        fixture.screen.launch_token = Some([2; 16]);
        fixture.publish();
        replacement.send(()).unwrap();
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Failed(message) if message.contains("replaced")));
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "an old frame followed the terminal replacement event");
    }

    #[test]
    fn local_control_cannot_adopt_an_unidentified_launch_during_an_attempt() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_control_cannot_adopt_an_unidentified_launch_during_an_attempt")) {
            return;
        }
        let mut fixture = WatchFixture::new("watch-control-unidentified", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::new(screen_info_for(&fixture.screen.name, Some(&fixture.screen), None, false, None));
        let reserved = source.reserve_control();
        fixture.screen.started += 1;
        fixture.screen.launch_token = Some([2; 16]);
        fixture.publish();
        let (_watch, rx) = watch_events(&source, Vec::new());
        assert!(answer_view_picture(&listener));
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
        assert!(reserved.and_then(|(ticket, _)| source.acquire_reserved_control(ticket)).is_err(), "an unidentified take acquired the replacement launch");
        assert!(!screens::dir().join("watch-control-unidentified.control").exists());
    }

    #[test]
    fn local_watch_recovers_when_its_original_descriptor_returns() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_watch_recovers_when_its_original_descriptor_returns")) {
            return;
        }
        let recovered = [false, true].map(|pause| {
            let fixture = WatchFixture::new("watch-restore", if pause { "paused" } else { "visible" });
            let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
            let source = LocalScreenSource::from_running(&fixture.screen, None, None);
            let (mut watch, rx) = watch_events(&source, Vec::new());
            assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Failed(_), .. }));
            if pause {
                watch.set_paused(true);
            }
            fixture.publish();
            if pause {
                assert!(next_view_request(&listener, Instant::now() + LIVE_RETRY + Duration::from_millis(50)).is_none());
                watch.set_paused(false);
            }
            answer_view_picture(&listener) && matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. })
        });
        assert_eq!(recovered, [true, true], "the original launch did not recover on its existing watch");
    }

    #[test]
    fn local_legacy_watch_and_take_control_use_the_same_launch() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_legacy_watch_and_take_control_use_the_same_launch")) {
            return;
        }
        let mut fixture = WatchFixture::new("watch-control-pin", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::new(screen_info_for(&fixture.screen.name, Some(&fixture.screen), None, false, None));
        source.set_session_started(Some(fixture.screen.started));
        let (_watch, rx) = watch_events(&source, Vec::new());
        assert!(answer_view_picture(&listener));
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
        fixture.screen.launch_token = Some([2; 16]);
        fixture.publish();
        let attempt = source.reserve_control().unwrap().0;
        assert!(source.acquire_reserved_control(attempt).is_err(), "Take Control accepted a replacement that the watch had not pinned");
        assert!(!screens::dir().join("watch-control-pin.control").exists());
    }

    #[test]
    fn local_control_allows_legacy_watch_pin_during_attempt() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_control_allows_legacy_watch_pin_during_attempt")) {
            return;
        }
        let fixture = WatchFixture::new("watch-control-upgrade", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::new(screen_info_for(&fixture.screen.name, Some(&fixture.screen), None, false, None));
        source.set_session_started(Some(fixture.screen.started));
        let (attempt, revision) = source.reserve_control().unwrap();
        let (_watch, rx) = watch_events(&source, Vec::new());
        assert!(answer_view_picture(&listener));
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(_), .. }));
        let launch = source.acquire_reserved_control(attempt).unwrap();
        assert_eq!(launch, fixture.screen.launch_identity());
        assert!(source.accepts_control_result(attempt, revision, Some(launch)));
        source.release_control_and_wait(Vec::new()).unwrap();
    }

    #[test]
    fn local_replacement_stops_the_fallback_event_transport() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_replacement_stops_the_fallback_event_transport")) {
            return;
        }
        let mut fixture = WatchFixture::new("watch-retired", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let (watch, rx) = watch_events(&source, Vec::new());
        let (mut paint, mut shot) = (None, None);
        let deadline = Instant::now() + LONG_ENOUGH;
        while paint.is_none() || shot.is_none() {
            let (mut peer, request) = next_view_request(&listener, deadline).expect("both fallback requests");
            match request {
                Request::SubscribeTo { .. } => {
                    writeln!(peer.get_mut(), "{{\"type\":\"error\",\"message\":\"unsupported\"}}").unwrap();
                    paint = Some(peer);
                }
                Request::Screenshot { path, .. } => {
                    fixture_pixels(Path::new(&path));
                    shot = Some(peer);
                }
                other => panic!("unexpected fixture request: {other:?}"),
            }
        }
        fixture.screen.launch_token = Some([2; 16]);
        fixture.publish();
        writeln!(shot.unwrap().get_mut(), "{{\"type\":\"ok\"}}").unwrap();
        assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Failed(message) if message.contains("replaced")));
        let mut paint = paint.unwrap();
        assert_eq!(paint.read(&mut [0; 1]).ok(), Some(0), "the Painted transport survived replacement of its launch");
        drop(watch);
    }

    #[test]
    fn local_input_spawn_failure_returns_the_attempt_and_lease() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_input_spawn_failure_returns_the_attempt_and_lease")) {
            return;
        }
        let fixture = WatchFixture::new("input-refusal", "unused");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let attempt = source.reserve_control().unwrap().0;
        REFUSE_INPUT_SPAWN.with(|next| next.set(true));
        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.acquire_reserved_control(attempt)));
        assert!(matches!(failure, Ok(Err(reason)) if reason.contains("fixture refused the input worker")), "input-worker launch failure did not complete the attempt");
        assert!(!screens::dir().join("input-refusal.control").exists());
        let attempt = source.reserve_control().unwrap().0;
        source.acquire_reserved_control(attempt).unwrap();
        source.release_control_and_wait(Vec::new()).unwrap();
    }

    #[test]
    fn local_socket_fixtures_handle_long_non_utf8_tmpdir() {
        use std::os::unix::ffi::OsStringExt as _;

        let folder = crate::test_dir::new("fixture-path-");
        let long = folder.path().join("a".repeat(82));
        let non_utf8 = folder.path().join(std::ffi::OsString::from_vec(b"scratch-\xff".to_vec()));
        for root in [&long, &non_utf8] {
            std::fs::create_dir(root).unwrap();
            for child in ["local_retake_resumes_after_the_looper_returns", "local_watch_never_opens_a_replacement_launch", "local_watch_recovers_when_its_original_descriptor_returns"] {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command.args(["--exact", &format!("local::tests::{child}"), "--nocapture"]).env("TMPDIR", root).env("OLO_LINT_OWN_PROGRAM", "inherited");
                let result = crate::test_wait::guarded(move || command.output().unwrap());
                assert!(result.status.success(), "the socket fixture failed under a long or non-UTF-8 TMPDIR: {} {}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
            }
        }
    }

    #[test]
    fn local_watch_never_opens_a_replacement_launch() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_watch_never_opens_a_replacement_launch")) {
            return;
        }
        let crossed = [false, true].map(|live| {
            let mut fixture = WatchFixture::new("watch-replacement", "screen");
            let listener = if live { UnixListener::bind(&fixture.screen.wayland_display) } else { UnixListener::bind(&fixture.screen.olo_socket) }.unwrap();
            listener.set_nonblocking(true).unwrap();
            let old = LocalScreenSource::from_running(&fixture.screen, None, None);
            fixture.screen.launch_token = Some([2; 16]);
            fixture.publish();
            let modifiers = if live { vec![0] } else { Vec::new() };
            let (mut watch, rx) = watch_events(&old, modifiers);
            let deadline = Instant::now() + LONG_ENOUGH;
            let result = loop {
                if listener.accept().is_ok() {
                    break true;
                }
                match rx.recv_timeout(Duration::from_millis(5)) {
                    Ok(LiveEvent::Failed(message)) => {
                        assert!(message.contains("replaced"), "unexpected watch error: {message}");
                        break false;
                    }
                    Ok(_) => panic!("watch forwarded an event from the replacement"),
                    Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                    _ => panic!("watch did not reject or open the replacement"),
                }
            };
            watch.stop();
            result
        });
        assert_eq!(crossed, [false, false], "a stale local watch opened its replacement's transport");
    }

    #[test]
    fn local_watch_rechecks_launch_before_forwarding_a_picture() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_watch_rechecks_launch_before_forwarding_a_picture")) {
            return;
        }
        crate::test_wait::guarded(|| {
            let mut fixture = WatchFixture::new("watch-reply", "screen");
            let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
            fixture.publish();
            let source = LocalScreenSource::from_running(&fixture.screen, None, None);
            let (watch, rx) = watch_events(&source, Vec::new());
            let deadline = Instant::now() + LONG_ENOUGH;
            let (mut subscription, mut screenshot) = (None, None);
            while subscription.is_none() || screenshot.is_none() {
                let (mut peer, request) = next_view_request(&listener, deadline).expect("both fallback requests");
                match request {
                    Request::SubscribeTo { .. } => {
                        writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
                        subscription = Some(peer);
                    }
                    Request::Screenshot { path, .. } => {
                        fixture_pixels(Path::new(&path));
                        screenshot = Some(peer);
                    }
                    other => panic!("unexpected fixture request: {other:?}"),
                }
            }
            fixture.screen.launch_token = Some([2; 16]);
            fixture.publish();
            writeln!(screenshot.unwrap().get_mut(), "{{\"type\":\"ok\"}}").unwrap();
            assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Failed(message) if message.contains("replaced")), "the watch forwarded a picture after its launch was replaced");
            drop(watch);
            drop(subscription);

            let source = LocalScreenSource::from_running(&fixture.screen, None, None);
            let (watch, rx) = watch_events(&source, Vec::new());
            assert!(answer_view_picture(&listener));
            assert!(matches!(rx.recv_timeout(LONG_ENOUGH).unwrap(), LiveEvent::Capture { event: CaptureEvent::Rgba(shot), .. } if shot.rgba == [20, 30, 40, 255]));
            drop(watch);
        });
    }

    #[test]
    fn local_watch_pins_the_launch_after_a_legacy_timestamp_match() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_watch_pins_the_launch_after_a_legacy_timestamp_match")) {
            return;
        }
        let mut fixture = WatchFixture::new("watch-legacy", "old");
        fixture.screen.launch_token = None;
        fixture.publish();
        let binding = SessionBinding { started: Some(fixture.screen.started), ..SessionBinding::default() };
        let watch = WatchedScreen::new(fixture.screen.name.clone(), Arc::new(Mutex::new(binding)));
        watch.resolve().unwrap();

        fixture.screen.olo_socket = "new.sock".into();
        fixture.publish();
        assert_eq!(watch.resolve().unwrap().olo_socket, fixture.screen.olo_socket);

        fixture.screen.launch_token = Some([2; 16]);
        fixture.publish();
        assert!(matches!(watch.resolve(), Err(WatchError::Replaced)));
    }

    #[test]
    fn local_retake_resumes_after_the_looper_returns() {
        use crate::pane::{ScreenPane, Tab};

        if fixture_in_private_cwd(concat!(module_path!(), "::local_retake_resumes_after_the_looper_returns")) {
            return;
        }
        let fixture = WatchFixture::new("retake-pending", "unused");
        let _listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = Arc::new(LocalScreenSource::from_running(&fixture.screen, None, None));
        let pane_source = source.clone();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        source.control.lock().unwrap().pending_release = Some(gate.clone());
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Retake test", 800.0, 600.0), move |cx| {
            let mut pane = ScreenPane::new(Tab::History, cx);
            pane.set_source(Some(pane_source), cx);
            pane
        });
        olo_kit::lint::drawn(&window, move |cx| {
            cx.update_main_view(|pane: &mut ScreenPane, cx| {
                pane.take_control(cx);
                pane.stop_controlling(cx);
                pane.take_control(cx);
                assert_eq!(pane.shown_tab(), Tab::History);
                assert!(!pane.controlling());
            })
            .unwrap();
            *gate.0.lock().unwrap() = true;
            gate.1.notify_all();
        });
        let deadline = Instant::now() + crate::test_wait::HANG_GUARD;
        loop {
            let controlling = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, _| pane.controlling()).unwrap());
            if controlling {
                break;
            }
            assert!(Instant::now() < deadline, "retake did not resume after the looper processed the pending release");
            std::thread::sleep(Duration::from_millis(10));
        }
        olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| pane.set_tab(Tab::History, cx)).unwrap());
        source.release_control_and_wait(Vec::new()).unwrap();
        let held = screens::try_acquire_control_in(&screens::dir(), &fixture.screen.name).unwrap();
        window.update(|pane, cx| pane.take_control(cx));
        let deadline = Instant::now() + crate::test_wait::HANG_GUARD;
        let alert = olo_kit::tr!("Agent Screens");
        loop {
            // Once this query closes the alert, no later query can find it.
            let refused = olo_kit::ask_windows(deadline.saturating_duration_since(Instant::now()), move |cx| {
                let tree = olo_kit::agent::tree(cx);
                if tree.title == alert && tree.nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains("Someone else is controlling"))) {
                    cx.close_window();
                    Some(())
                } else {
                    None
                }
            });
            if !refused.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "the pane did not report the control lock refusal");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, _| pane.shown_tab()).unwrap()), Tab::History);
        drop(held);
    }

    #[test]
    fn local_retake_waits_for_a_fresh_picture_after_failure() {
        use crate::pane::{ScreenPane, Tab};

        if fixture_in_private_cwd(concat!(module_path!(), "::local_retake_waits_for_a_fresh_picture_after_failure")) {
            return;
        }
        let fixture = WatchFixture::new("retake-failed-view", "screen");
        let listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let source = Arc::new(LocalScreenSource::from_running(&fixture.screen, None, None));
        let pane_source = source.clone();
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Retake test", 800.0, 600.0), move |cx| {
            let mut pane = ScreenPane::new(Tab::History, cx);
            pane.set_source(Some(pane_source), cx);
            pane
        });
        let controlling = || olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, _| pane.controlling()).unwrap());
        let wait_for_control = |expected| {
            let deadline = Instant::now() + crate::test_wait::HANG_GUARD;
            while controlling() != expected {
                assert!(Instant::now() < deadline, "control did not become {expected}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| pane.take_control(cx)).unwrap());
        wait_for_control(true);

        let recovered = Arc::new(AtomicBool::new(false));
        let serve_picture = recovered.clone();
        let (keep_serving, fixture_stop) = channel::<()>();
        let compositor = std::thread::spawn(move || {
            let mut subscriptions = Vec::new();
            while matches!(fixture_stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                let Some((mut peer, request)) = next_view_request(&listener, Instant::now() + Duration::from_millis(50)) else { continue };
                match request {
                    Request::SubscribeTo { .. } => {
                        if writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").is_ok() {
                            subscriptions.push(peer);
                        }
                    }
                    Request::Screenshot { path, .. } => {
                        let reply = if serve_picture.load(Ordering::Acquire) {
                            fixture_pixels(Path::new(&path));
                            "{\"type\":\"ok\"}"
                        } else {
                            "{\"type\":\"error\",\"message\":\"fixture screenshot unavailable\"}"
                        };
                        let _ = writeln!(peer.get_mut(), "{reply}");
                    }
                    other => panic!("unexpected fixture request: {other:?}"),
                }
            }
        });
        wait_for_control(false);
        source.release_control_and_wait(Vec::new()).unwrap();

        let title = olo_kit::tr!("Agent Screens");
        let refusals = [Tab::Live, Tab::History, Tab::Live].map(|tab| {
            olo_kit::lint::drawn(&window, move |cx| {
                cx.update_main_view(|pane: &mut ScreenPane, cx| {
                    pane.set_tab(tab, cx);
                    pane.take_control(cx);
                })
                .unwrap()
            });
            let deadline = Instant::now() + crate::test_wait::HANG_GUARD;
            let refused = loop {
                if controlling() {
                    break false;
                }
                let refused = olo_kit::ask_windows(deadline.saturating_duration_since(Instant::now()), move |cx| {
                    let tree = olo_kit::agent::tree(cx);
                    if tree.title == title && tree.nodes.iter().any(|node| node.name.as_deref().is_some_and(|name| name.contains("fixture screenshot unavailable"))) {
                        cx.close_window();
                        Some(())
                    } else {
                        None
                    }
                });
                if !refused.is_empty() {
                    break true;
                }
                assert!(Instant::now() < deadline, "retake neither succeeded nor reported the picture failure");
                std::thread::sleep(Duration::from_millis(10));
            };
            if refused {
                assert!(!source.info().controlled);
                assert!(!screens::dir().join("retake-failed-view.control").exists());
            }
            olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| pane.stop_controlling(cx)).unwrap());
            source.release_control_and_wait(Vec::new()).unwrap();
            refused
        });
        recovered.store(true, Ordering::Release);
        let deadline = Instant::now() + crate::test_wait::HANG_GUARD;
        while !olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| pane.live_has_shot(cx)).unwrap()) {
            assert!(Instant::now() < deadline, "the pane did not show the recovered picture");
            std::thread::sleep(Duration::from_millis(10));
        }
        olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| pane.take_control(cx)).unwrap());
        wait_for_control(true);
        olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|pane: &mut ScreenPane, cx| pane.stop_controlling(cx)).unwrap());
        source.release_control_and_wait(Vec::new()).unwrap();
        window.close();
        drop(keep_serving);
        compositor.join().unwrap();
        assert_eq!(refusals, [true, true, true], "a retake held control while Screenshot kept failing");
    }

    #[test]
    fn a_pending_take_control_goes_before_the_next_action_and_can_be_cancelled() {
        if fixture_in_private_cwd(concat!(module_path!(), "::a_pending_take_control_goes_before_the_next_action_and_can_be_cancelled")) {
            return;
        }
        let fixture = WatchFixture::new("busy", "unused");
        fixture.publish();
        let source = Arc::new(LocalScreenSource::from_running(&fixture.screen, None, None));
        for cancel in [true, false] {
            let action = screens::acquire_action_lease("busy").unwrap();
            let (attempt, _) = source.reserve_control().unwrap();
            let pending = source.clone();
            let worker = std::thread::spawn(move || pending.acquire_reserved_control(attempt));
            let until = Instant::now() + LONG_ENOUGH;
            while screens::acquire_action_lease("busy").is_ok() {
                assert!(!worker.is_finished() && Instant::now() < until, "Take Control failed instead of waiting for the current action");
                std::thread::yield_now();
            }
            assert!(!worker.is_finished(), "the current action still has its lease");
            if cancel {
                source.cancel_control_attempt(attempt);
                assert!(worker.join().unwrap().is_err());
                assert!(screens::acquire_action_lease("busy").is_ok());
                continue;
            }
            // The action needs the lifecycle lock again to finish its
            // history entry before it can drop the lease.
            let finishing = screens::try_lock_lifecycle_in(&screens::dir(), "busy").unwrap();
            drop(finishing);
            drop(action);
            assert_eq!(worker.join().unwrap().unwrap(), fixture.screen.launch_identity());
            assert!(screens::acquire_action_lease("busy").is_err());
            source.release_control_and_wait(Vec::new()).unwrap();
        }
    }

    #[test]
    fn local_control_attempts_release_only_their_own_lease() {
        if fixture_in_private_cwd(concat!(module_path!(), "::local_control_attempts_release_only_their_own_lease")) {
            return;
        }
        let mut fixture = WatchFixture::new("retake-attempt", "unused");
        fixture.publish();
        let source = LocalScreenSource::from_running(&fixture.screen, None, None);
        let marker = screens::dir().join("retake-attempt.control");
        let (first, _) = source.reserve_control().unwrap();
        source.acquire_reserved_control(first).unwrap();
        source.cancel_control_attempt(first);
        source.finish_control_session_with_timeout(Vec::new(), true, LONG_ENOUGH).unwrap();

        let (second, _) = source.reserve_control().unwrap();
        source.acquire_reserved_control(second).unwrap();
        source.cancel_control_attempt(first);
        assert!(source.has_control_attempt(second) && marker.exists(), "stale cancellation released the newer lease");
        source.cancel_control_attempt(second);
        source.finish_control_session_with_timeout(Vec::new(), true, LONG_ENOUGH).unwrap();

        let (third, _) = source.reserve_control().unwrap();
        fixture.screen.launch_token = Some([2; 16]);
        fixture.publish();
        assert!(source.acquire_reserved_control(third).unwrap_err().contains("replaced"));
        assert!(!marker.exists(), "a pending request acquired the replacement's lease");

        let replacement = LocalScreenSource::from_running(&fixture.screen, None, None);
        let held = screens::try_acquire_control_in(&screens::dir(), &fixture.screen.name).unwrap();
        let (attempt, _) = replacement.reserve_control().unwrap();
        assert!(replacement.acquire_reserved_control(attempt).unwrap_err().contains("Someone else is controlling"));
        drop(held);
    }

    #[test]
    fn moves_run_together() {
        let mut events = vec![
            SyntheticEvent::Move { x: 1.0, y: 1.0 },
            SyntheticEvent::Move { x: 2.0, y: 2.0 },
            SyntheticEvent::Button { button: screens::LEFT, pressed: true },
            SyntheticEvent::Move { x: 3.0, y: 3.0 },
            SyntheticEvent::Move { x: 4.0, y: 4.0 },
        ];
        run_together(&mut events);
        assert_eq!(events, vec![SyntheticEvent::Move { x: 2.0, y: 2.0 }, SyntheticEvent::Button { button: screens::LEFT, pressed: true }, SyntheticEvent::Move { x: 4.0, y: 4.0 }]);
    }

    #[test]
    fn decode_rgba_shot_checks_bounds() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&2u32.to_le_bytes());
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
        let shot = decode_rgba_shot(raw).unwrap();
        assert_eq!(shot.size, [2, 1]);
        assert_eq!(shot.rgba, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        assert!(decode_rgba_shot(vec![2, 0, 0, 0, 1, 0, 0, 0, 1, 2]).is_none());
    }

    #[test]
    fn astra_f3_release_control_delivers_final_input_before_unlocking() {
        let folder = crate::test_dir::with_limit("olo-local-f3-", 107 - "/screen.sock".len());
        let dir = folder.path();
        let rt = dir.join("rt");
        let sock_path = dir.join("screen.sock");
        let ctrl_path = rt.join("qa.control");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let saw_lock_while_receiving = Arc::new(AtomicBool::new(false));
        let saw_clone = saw_lock_while_receiving.clone();
        let ctrl_check = ctrl_path.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            // (A new input connection first says its input is its own: `Request::OwnInput`,
            // then that its keys repeat when it says so: `Request::OwnRepeats`.)
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0 && line.contains("\"own_input\""), "got: {line}");
            writeln!(writer, "{{\"type\":\"ok\"}}").unwrap();
            writer.flush().unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("\"own_repeats\""), "got: {line}");
            writeln!(writer, "{{\"type\":\"ok\"}}").unwrap();
            writer.flush().unwrap();
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            if line.contains("\"release_input\"") {
                // An older compositor needs the explicit release.
                writeln!(writer, "{{\"type\":\"error\",\"message\":\"bad request: unknown variant `release_input`, expected ...\"}}").unwrap();
                line.clear();
                reader.read_line(&mut line).unwrap();
            }
            assert!(n > 0 && line.contains("\"synthetic\""), "got: {line}");
            // Control file MUST STILL EXIST when the final release arrives!
            saw_clone.store(ctrl_check.is_file(), Ordering::Release);
            writeln!(writer, "{{\"type\":\"ok\"}}").unwrap();
            writer.flush().unwrap();
        });

        let src = LocalScreenSource::from_stopped("qa", None, false, None);
        let lock = screens::try_acquire_control_in(&rt, "qa").unwrap();
        assert!(ctrl_path.starts_with(dir));
        assert!(ctrl_path.is_file());
        let pinned = PinnedSession::pin(std::process::id() as i32, sock_path);
        src.begin_control_session(pinned, "wayland-test".into(), lock, Duration::from_secs(2), None).unwrap();
        // This checks the order in which the input arrives and the lock goes.
        src.finish_control_session_with_timeout(vec![SyntheticEvent::Key { key: 30, pressed: false }], true, LONG_ENOUGH).expect("finish control session");
        server.join().unwrap();

        assert!(saw_lock_while_receiving.load(Ordering::Acquire), ".control must remain locked until final release events are delivered");
        assert!(!ctrl_path.exists(), ".control must be unlinked once final releases finish");
    }

    #[test]
    fn astra_f11_fallback_capture_paths_are_unique() {
        let folder = crate::test_dir::new("olo-local-f11-");
        let dir = folder.path();
        let (a, _) = record::private_picture(dir, "view-").unwrap();
        let (b, _) = record::private_picture(dir, "view-").unwrap();
        assert!(a.path().starts_with(dir) && b.path().starts_with(dir));
        assert_ne!(a.path(), b.path(), "each fallback request must use its own directory");
    }

    #[test]
    fn astra_f12_stalled_socket_times_out_cleanly() {
        let folder = crate::test_dir::with_limit("olo-local-f12-", 107 - "/stalled.sock".len());
        let dir = folder.path();
        let sock_path = dir.join("stalled.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        crate::test_wait::silent(listener, Request::OwnInput, move || {
            let pinned = PinnedSession::pin(std::process::id() as i32, sock_path);
            let mut client = None;
            let key = SyntheticEvent::Key { key: 30, pressed: true };
            assert!(!send_input_batch_to(&mut client, &AtomicBool::new(false), &pinned, "qa", vec![key], Duration::from_millis(80)));
            assert!(client.is_none(), "the stalled connection must be discarded");
        });
    }

    #[test]
    fn astra_f22_frame_at_without_follower_refreshes_on_new_frames() {
        let folder = crate::test_dir::new("olo-local-f22-");
        let dir = folder.path();
        let f1 = Frame { width: 64, height: 64, rgba: vec![10; 64 * 64 * 4] };
        let f2 = Frame { width: 64, height: 64, rgba: vec![20; 64 * 64 * 4] };
        let mut w = olo_screen_codec::Writer::new(dir.to_owned(), 1 << 30);
        w.add(f1.clone(), 1_000).unwrap();

        let player = Mutex::new(OwnedPlayer::new(Vec::new()));
        let cache = Mutex::new(SegmentCache::new());
        assert_eq!(frame_at_in(dir, &player, &cache, false, 1_500).unwrap(), Some((1_000, f1)));

        // Append a second frame while no follower is running; asking past the
        // old tail must refresh the index and return the new frame.
        w.add(f2.clone(), 2_000).unwrap();
        assert_eq!(frame_at_in(dir, &player, &cache, false, 2_500).unwrap(), Some((2_000, f2)));
    }

    #[test]
    fn review2_f4_pinned_session_rejects_replacement_and_never_retries_click_or_refusal() {
        let folder = crate::test_dir::with_limit("olo-local-r2-f4-", 107 - "/screen.sock".len());
        let dir = folder.path();
        let sock_path = dir.join("screen.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        // 1. Spawn a short-lived child process, pin its PID, let it exit ->
        //    even though `sock_path` is listening (our process = replacement),
        //    `connect_verified` MUST refuse!
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let child_pid = child.id() as i32;
        let pinned_dead = PinnedSession::pin(child_pid, sock_path.clone());
        let _ = child.wait();
        assert!(pinned_dead.connect_verified(Instant::now() + Duration::from_millis(200)).is_none(), "exited pinned session must never connect to replacement socket");

        // 2. Explicit `Reply::Error` and lost reply on a click press must NOT retry
        //    (each sends exactly 1 request).
        let seen = Arc::new(AtomicU64::new(0));
        let seen_w = seen.clone();
        let server = std::thread::spawn(move || {
            // (Counted: the clicks alone. Each connection's first word is
            // `own_input`; counted with them, two handshakes passed for two
            // clicks, and a compositor from before the request could be
            // sent no input at all without this noticing. The confirming
            // review.)
            let line_of = |reader: &mut BufReader<UnixStream>| {
                let mut line = String::new();
                (reader.read_line(&mut line).unwrap_or(0) > 0).then_some(line)
            };
            // Connection 1, a compositor from before `own_input`: it answers
            // "unknown request", is sent the click all the same, and refuses it.
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            assert!(line_of(&mut reader).is_some_and(|l| l.contains("\"own_input\"")));
            writeln!(writer, "{{\"type\":\"error\",\"message\":\"unknown request\"}}").unwrap();
            writer.flush().unwrap();
            if line_of(&mut reader).is_some_and(|l| l.contains("\"synthetic\"")) {
                seen_w.fetch_add(1, Ordering::Relaxed);
                writeln!(writer, "{{\"type\":\"error\",\"message\":\"refused\"}}").unwrap();
                writer.flush().unwrap();
            }
            // Connection 2: `own_input` and `own_repeats` granted, the click
            // read and the connection dropped with no answer.
            let (stream2, _) = listener.accept().unwrap();
            let mut writer2 = stream2.try_clone().unwrap();
            let mut reader2 = BufReader::new(stream2);
            for asked in ["\"own_input\"", "\"own_repeats\""] {
                assert!(line_of(&mut reader2).is_some_and(|l| l.contains(asked)));
                writeln!(writer2, "{{\"type\":\"ok\"}}").unwrap();
                writer2.flush().unwrap();
            }
            if line_of(&mut reader2).is_some_and(|l| l.contains("\"synthetic\"")) {
                seen_w.fetch_add(1, Ordering::Relaxed);
            }
            drop(reader2);
        });

        let pinned = PinnedSession::pin(std::process::id() as i32, sock_path);
        let (mut client, repeats) = (None, AtomicBool::new(false));
        assert!(!send_input_batch_to(&mut client, &repeats, &pinned, "qa", vec![SyntheticEvent::Button { button: screens::LEFT, pressed: true }], Duration::from_millis(200)));
        // Drop client so next batch opens Connection 2.
        client = None;
        assert!(!send_input_batch_to(&mut client, &repeats, &pinned, "qa", vec![SyntheticEvent::Button { button: screens::LEFT, pressed: true }], Duration::from_millis(200)));
        server.join().unwrap();
        assert_eq!(seen.load(Ordering::Relaxed), 2, "each click reaches its compositor once (one from before `own_input` too), and neither a refusal nor a lost reply is tried again");
    }

    #[test]
    fn review2_f29_release_control_is_nonblocking_and_bounded_rgba_rejects_mismatch() {
        let folder = crate::test_dir::with_limit("olo-local-r2-f29-", 107 - "/stalled.sock".len());
        let dir = folder.path();
        let rt = dir.join("rt");
        let sock_path = dir.join("stalled.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        crate::test_wait::guarded(move || {
            let src = LocalScreenSource::from_stopped("qa", None, false, None);
            let lock = screens::try_acquire_control_in(&rt, "qa").unwrap();
            let pinned = PinnedSession::pin(std::process::id() as i32, sock_path);
            src.begin_control_session(pinned, "wayland-test".into(), lock, crate::test_wait::HANG_GUARD, None).unwrap();

            // The compositor only answers after the UI call has returned.
            let key = |pressed| vec![SyntheticEvent::Key { key: 30, pressed }];
            src.send_input(key(true));
            src.release_control(key(false)).unwrap();
            let (peer, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(peer);
            for expected in [Request::OwnInput, Request::OwnRepeats, Request::Synthetic { events: key(true) }] {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), expected);
                assert!(rt.join("qa.control").exists());
                writeln!(reader.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
            }
            // The compositor may have reassigned the key in the meantime.
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&line).unwrap(), serde_json::json!({"type":"release_input"}));
            assert!(rt.join("qa.control").exists());
            writeln!(reader.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
            src.finish_control_session_with_timeout(Vec::new(), true, crate::test_wait::HANG_GUARD).unwrap();
            assert!(!rt.join("qa.control").exists());
            assert_eq!(reader.read_line(&mut line).unwrap(), 0);
        });

        // Bounded RGBA reader rejects header claiming 100x100 on a 16-byte file.
        let bad_rgba = dir.join("bad.rgba");
        let mut raw = Vec::new();
        raw.extend_from_slice(&100u32.to_le_bytes());
        raw.extend_from_slice(&100u32.to_le_bytes());
        raw.extend_from_slice(&[0u8; 8]);
        std::fs::write(&bad_rgba, raw).unwrap();
        assert!(record::read_rgba_frame_bounded(&bad_rgba).is_err());
    }

    #[test]
    fn review2_f41_unfollowed_frame_at_sees_cleared_and_replaced_recording() {
        let folder = crate::test_dir::new("olo-local-r2-f41-");
        let dir = folder.path();
        let f1 = Frame { width: 64, height: 64, rgba: vec![11; 64 * 64 * 4] };
        let f2 = Frame { width: 64, height: 64, rgba: vec![99; 64 * 64 * 4] };
        olo_screen_codec::Writer::write_frames(dir, vec![(f1.clone(), 1_000, true)]).unwrap();

        let player = Mutex::new(OwnedPlayer::new(Vec::new()));
        let cache = Mutex::new(SegmentCache::new());
        assert_eq!(frame_at_in(dir, &player, &cache, false, 1_000).unwrap(), Some((1_000, f1)));

        // Replace recording at the EXACT same timestamp and size with different pixels.
        let tmp = dir.join("tmp");
        olo_screen_codec::Writer::write_frames(&tmp, vec![(f2.clone(), 1_000, true)]).unwrap();
        let seg_name = std::fs::read_dir(dir).unwrap().flatten().find(|e| e.path().extension().is_some_and(|x| x == "olof")).unwrap().file_name();
        let repl = std::fs::read_dir(&tmp).unwrap().flatten().find(|e| e.path().extension().is_some_and(|x| x == "olof")).unwrap().path();
        std::fs::rename(&repl, dir.join(&seg_name)).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(frame_at_in(dir, &player, &cache, false, 1_000).unwrap(), Some((1_000, f2)), "replaced equal-size segment must return new pixels");

        // Clear the recording on disk: unfollowed `frame_at_in` must return None (never stale cache).
        std::fs::remove_file(dir.join(&seg_name)).unwrap();
        assert_eq!(frame_at_in(dir, &player, &cache, false, 1_000).unwrap(), None, "cleared recording must not serve stale cached pixels");
    }

    #[test]
    fn astra_f24_rename_rejects_invalid_and_unlisted_names_in_scratch() {
        let folder = crate::test_dir::new("olo-local-f24-");
        let dir = folder.path();
        let state_root = dir.join("state/screens");
        let rt_dir = dir.join("rt/olo-screens");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&rt_dir).unwrap();

        assert!(history::set_title_in(&state_root, &rt_dir, "../astra-f24-escape", Some("oops")).is_err(), "path-shaped screen name must be rejected");
        assert!(!dir.join("state/astra-f24-escape").exists(), "rejected path-shaped name must write nothing outside screens/");

        assert!(history::set_title_in(&state_root, &rt_dir, "unlisted-screen", Some("Ghost")).is_err(), "unlisted screen must be rejected");
        assert!(!state_root.join("unlisted-screen").exists());

        let directory = state_root.join("real-screen");
        std::fs::create_dir_all(&directory).unwrap();
        let unlisted = history::set_title_in(&state_root, &rt_dir, "real-screen", Some("Ghost"));
        let phantom = directory.join("title").exists();
        std::fs::write(directory.join("screen.json"), "{}").unwrap();
        let lease = screens::try_lock_lifecycle_in(&rt_dir, "real-screen").unwrap();
        let busy = history::set_title_in(&state_root, &rt_dir, "real-screen", Some("During Delete"));
        drop(lease);

        let other = dir.join("unrelated");
        std::fs::write(&other, "keep").unwrap();
        std::fs::hard_link(&other, directory.join(format!(".title.{}.tmp", std::process::id()))).unwrap();
        history::set_title_in(&state_root, &rt_dir, "real-screen", Some("Renamed")).unwrap();
        assert_eq!(std::fs::read_to_string(other).unwrap(), "keep");
        assert!(unlisted.is_err() && !phantom, "Rename created a title under an unlisted folder");
        assert!(busy.is_err(), "Rename wrote through the lock held by Delete");
        let title_file = state_root.join("real-screen/title");
        assert!(title_file.starts_with(dir));
        assert_eq!(std::fs::read_to_string(&title_file).unwrap(), "Renamed");
    }

    #[test]
    fn final_pass_b2_f5_f24_local_set_controlled_refuses_replaced_session() {
        if fixture_in_private_cwd(concat!(module_path!(), "::final_pass_b2_f5_f24_local_set_controlled_refuses_replaced_session")) {
            return;
        }
        let mut fixture = WatchFixture::new("qa", "olo-test");
        fixture.screen.started = 2000;
        fixture.screen.launch_token = Some([2; 16]);
        let _listener = UnixListener::bind(&fixture.screen.olo_socket).unwrap();
        fixture.publish();
        let scr = &fixture.screen;
        let rt = screens::dir();

        // The source still expects the previous launch.
        let mut info = screen_info_for("qa", Some(scr), None, false, None);
        info.started_ms = Some(1000 * 1000);
        let src = LocalScreenSource::new(info);
        src.set_session_started(Some(1000));

        let err = src.set_controlled_in(&rt, true).unwrap_err();
        assert!(err.contains("replaced"), "expected replacement refusal, got: {err}");
        assert!(!rt.join("qa.control").exists(), "refused control must not create .control lock");

        src.set_launch_identity(Some(screens::LaunchIdentity { token: Some([1; 16]), ..scr.launch_identity() }));
        let err = src.set_controlled_in(&rt, true).unwrap_err();
        assert!(err.contains("replaced"), "expected same-second replacement refusal, got: {err}");
        assert!(!rt.join("qa.control").exists(), "refused control must not create .control lock");

        src.set_launch_identity(Some(scr.launch_identity()));
        // A child between fork and exec holds a copy of the descriptor.
        let lifecycle = screens::try_lock_lifecycle_in(&rt, "qa").unwrap();
        let inherited = lifecycle.try_clone().unwrap();
        assert!(src.set_controlled_in(&rt, true).is_err(), "Take Control bypassed the lifecycle lock");
        assert!(!rt.join("qa.control").exists());
        drop(lifecycle);
        src.set_controlled_in(&rt, true).expect("an inherited descriptor must not prolong the lifecycle lock");
        drop(inherited);
        assert!(rt.join("qa.control").exists());
        src.release_control_and_wait(Vec::new()).expect("release control");
        assert!(!rt.join("qa.control").exists());
    }

    #[test]
    fn agy_r1_f2_local_stop_if_generation_routes_to_stop_if_expected() {
        // An invalid screen name is rejected inside `screens::stop_if_expected`
        // before touching any runtime directory; if `stop_if_generation` fell
        // through to the trait default, it would instead return
        // "this screen backend doesn't support guarded stop".
        let mut info = screen_info_for("bad/name", None, None, false, None);
        info.id = ScreenId::local("bad/name");
        let src = LocalScreenSource::new(info);
        let dyn_src: &dyn ScreenSource = &src;
        let err = dyn_src.stop_if_generation(Some(1_234)).unwrap_err();
        assert!(!err.contains("doesn't support guarded stop"), "must override stop_if_generation, got: {err}");
        assert!(err.contains("can't name a screen"), "expected screens::stop_if_expected name validation, got: {err}");
    }

    #[test]
    fn r3_polish_astra_f3_neon_f3_control_release_timeout_propagates_and_keeps_gate() {
        let folder = crate::test_dir::with_limit("olo-local-r3-f3-release-timeout-", 107 - "/olo.sock".len());
        let dir = folder.path();
        let rt = dir.join("rt");
        std::fs::create_dir_all(&rt).unwrap();
        let sock_path = dir.join("olo.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let ctrl_path = rt.join("qa.control");
        let src = LocalScreenSource::from_stopped("qa", None, false, None);
        let lock = screens::try_acquire_control_in(&rt, "qa").unwrap();
        let pinned = PinnedSession::pin(std::process::id() as i32, sock_path);
        src.begin_control_session(pinned, "wayland-test".into(), lock, LONG_ENOUGH, None).unwrap();

        // Start the release and give the first waiter no time to finish it.
        let err = src.finish_control_session_with_timeout(vec![SyntheticEvent::Key { key: 30, pressed: false }], true, Duration::ZERO).unwrap_err();
        assert!(err.contains("Timed out"), "expected timeout error, got: {err}");
        let (mut peer, request) = next_view_request(&listener, Instant::now() + LONG_ENOUGH).expect("no input request");
        assert_eq!(request, Request::OwnInput);
        writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
        let mut line = String::new();
        peer.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::OwnRepeats);
        writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
        line.clear();
        peer.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), Request::ReleaseInput);

        // A second waiter still sees the outstanding release and the lease.
        let err = src.finish_control_session_with_timeout(Vec::new(), true, Duration::ZERO).unwrap_err();
        assert!(err.contains("Timed out"), "the second waiter missed the unfinished release: {err}");
        assert!(ctrl_path.is_file(), "the lease was dropped before the release reply");

        // Stop used to give up after half a second even when the compositor
        // still had time to answer. Hold the actual reply past that point.
        let (finished, result) = channel();
        let waiting = std::thread::spawn(move || finished.send(src.release_control_and_wait(Vec::new())).unwrap());
        assert!(matches!(result.recv_timeout(Duration::from_millis(650)), Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
        assert!(ctrl_path.is_file(), "the lease was dropped while Stop waited");
        writeln!(peer.get_mut(), "{{\"type\":\"ok\"}}").unwrap();
        result.recv_timeout(LONG_ENOUGH).unwrap().expect("release completes once the worker finishes");
        waiting.join().unwrap();
        assert!(!ctrl_path.exists(), ".control must be unlinked once pending release finishes");
    }

    #[test]
    fn live_watch_wait_pacing_wakes_immediately_on_stop_and_pause() {
        let make = || {
            Arc::new(LiveWatch {
                stop: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                dirty: (Mutex::new(CaptureWake::default()), Condvar::new()),
                live: Mutex::new(None),
                events: Mutex::new(None),
                shot_closer: Mutex::new(None),
                delivery: Mutex::new(()),
            })
        };

        let wait_entered = |w: &Arc<LiveWatch>| {
            let g = w.dirty.0.lock().unwrap_or_else(|e| e.into_inner());
            let (g, _) = w.dirty.1.wait_timeout_while(g, Duration::from_secs(5), |st| !st.waiting).unwrap_or_else(|e| e.into_inner());
            assert!(g.waiting, "wait_pacing did not enter wait loop");
        };

        // 1. Shutdown wakes a 30 s pacing wait immediately.
        let w = make();
        let w2 = w.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            w2.wait_pacing(Duration::from_secs(30));
            let _ = done_tx.send(());
        });
        wait_entered(&w);
        w.shutdown();
        done_rx.recv_timeout(Duration::from_secs(5)).expect("wait_pacing did not wake on shutdown");
        t.join().unwrap();

        // 2. Actual `LocalLiveHandle::set_paused(true)` wakes a 30 s pacing wait immediately too.
        let w = make();
        let w2 = w.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            w2.wait_pacing(Duration::from_secs(30));
            let _ = done_tx.send(());
        });
        wait_entered(&w);
        let mut handle = LocalLiveHandle { watch: w.clone(), reopen_on_resume: false };
        handle.set_paused(true);
        done_rx.recv_timeout(Duration::from_secs(5)).expect("wait_pacing did not wake on set_paused(true)");
        t.join().unwrap();
    }
}
