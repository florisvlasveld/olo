//! Agent screens: each one a headless Olo session of its own (its own
//! app_server, Deskbar and desktop, windows, pointer and keyboard focus),
//! so what an agent does there never moves the person's pointer or takes
//! their focus. The person watches (and steps in) through the viewer.
//!
//! A screen is `olo-session --headless WxH`, started in its own process
//! group with settings of its own (`OLO_APP_SERVER_SETTINGS`: the
//! person's, at 1× unless asked, never locking, blanking or sleeping) and
//! silent unless asked. It is listed in `$XDG_RUNTIME_DIR/olo-screens/
//! NAME.json`; everything else talks to its app_server's IPC socket.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use olo_protocol::{Chord, Client, ImageFormat, Reply, Request, Settings, SyntheticEvent, WindowInfo};
use serde::{Deserialize, Serialize};

/// evdev button codes.
pub const LEFT: u32 = 0x110;
pub const RIGHT: u32 = 0x111;
pub const MIDDLE: u32 = 0x112;

/// One agent screen, as listed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Screen {
    pub name: String,
    pub wayland_display: String,
    #[serde(alias = "tabula_socket")]
    pub olo_socket: PathBuf,
    /// olo-session's pid (the leader of the screen's process group).
    pub pid: i32,
    /// Logical size.
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub sound: bool,
    /// Seconds since the epoch.
    pub started: u64,
    /// A fresh identifier for each launch. Older descriptors have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_token: Option<[u8; 16]>,
    /// The screen's own session bus and the accessibility bus its programs use.
    /// On a headless host the screen's bus can serve both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a11y: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchIdentity {
    pub pid: i32,
    pub started: u64,
    pub token: Option<[u8; 16]>,
}

impl Screen {
    pub fn launch_identity(&self) -> LaunchIdentity {
        LaunchIdentity { pid: self.pid, started: self.started, token: self.launch_token }
    }
}

/// The runtime descriptor stores the screen and its process start ticks.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScreenOnDisk {
    #[serde(flatten)]
    screen: Screen,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_ticks: Option<u64>,
}

/// Where Chrome keeps its profile on screen `name` (`CHROME_CONFIG_HOME`,
/// which Chrome, Chromium and olo-chrome all follow): beside the screen's
/// history. With the person's own, a Chrome started there was handed to
/// the person's running Chrome, which opened the window on their display.
pub fn chrome_home(name: &str) -> PathBuf {
    crate::history::dir(name)
}

/// Private fallback runtime directory when `XDG_RUNTIME_DIR` is unset:
/// prefers the standard owned `/run/user/<uid>` if present and owned by this
/// account, else private `0700` `/var/tmp/olo-runtime-<uid>` (never `/tmp`).
pub(crate) fn fallback_runtime_dir() -> PathBuf {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let std_run = PathBuf::from(format!("/run/user/{uid}"));
    if std::fs::symlink_metadata(&std_run).is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid && (m.mode() & 0o077) == 0) {
        return std_run;
    }
    let fallback = PathBuf::from(format!("/var/tmp/olo-runtime-{uid}"));
    if std::fs::symlink_metadata(&fallback).is_err() {
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        let _ = b.create(&fallback);
    }
    fallback
}

pub(crate) fn runtime_dir() -> PathBuf {
    if let Some(root) = own_folders() {
        return root.join("runtime");
    }
    std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(fallback_runtime_dir)
}

/// The runtime folder as `olo_xdg` gives it (the proxies' sockets, the
/// Rex screens' folder), or this process's own.
pub(crate) fn xdg_runtime_dir() -> PathBuf {
    own_folders().map_or_else(olo_xdg::runtime_dir, |root| root.join("runtime"))
}

/// The state folder the screens' histories are under, or this process's own.
pub(crate) fn state_screens_dir() -> PathBuf {
    own_folders().map_or_else(olo_xdg::screens_state_dir, |root| root.join("state/screens"))
}

/// A folder of this process's own for the screens and their histories, in
/// place of the person's ([`keep_in_own_folders`]).
static OWN_FOLDERS: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// This process's own folder, where it has one. This crate's own tests
/// always do, without a word from any of them: one that stops a scratch
/// session reached the person's runtime folder by the default paths
/// (strays ended by name, recorders' frames swept, the proxies asked:
/// Astra's review of 2026-11-29), and a test must not be able to forget.
fn own_folders() -> Option<&'static PathBuf> {
    #[cfg(test)]
    {
        Some(OWN_FOLDERS.get_or_init(fresh_folders))
    }
    #[cfg(not(test))]
    {
        OWN_FOLDERS.get()
    }
}

/// A folder made new for this run alone (`mkdtemp`: never one that was
/// there, never another run's), `runtime` and `state/screens` in it,
/// removed as the process ends.
fn fresh_folders() -> PathBuf {
    #[cfg(test)]
    let root = crate::test_dir::new("screens.").keep();
    #[cfg(not(test))]
    let root = {
        let mut template = *b"/var/tmp/olo-screens-own-XXXXXX\0";
        // SAFETY: `template` is a writable NUL-terminated buffer, as mkdtemp wants.
        let made = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        assert!(!made.is_null(), "a folder of this run's own under /var/tmp: {}", std::io::Error::last_os_error());
        PathBuf::from(std::str::from_utf8(&template[..template.len() - 1]).expect("ASCII"))
    };
    std::fs::create_dir_all(root.join("runtime")).expect("its runtime folder");
    std::fs::create_dir_all(root.join("state/screens")).expect("its state folder");
    extern "C" fn remove_own() {
        if let Some(root) = OWN_FOLDERS.get() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
    // SAFETY: a plain function with no arguments, run once as the process ends.
    unsafe { libc::atexit(remove_own) };
    root
}

/// From now, for this process, screens are listed and their histories
/// kept in a folder made new for it under /var/tmp (returned; removed as
/// the process ends), never in the person's runtime and state folders:
/// for the tests of a program that runs its commands in process.
/// (`olo-screen`'s tests ran `stop qa --expected-started=0` to see it
/// refused, and each refusal was written into the person's own screens:
/// a screen "qa" that never was, with a hundred failed stops in its
/// History, one pair for every run of the tests: Ben, 2026-11-29, "an
/// agent repeatedly got this failed error".) It takes no folder to be
/// told: nothing can aim it at one that is somebody's. This process
/// only: a program it starts has the person's folders still (a test that
/// starts a session or a recorder must run in a process given its own
/// `XDG_RUNTIME_DIR` and `XDG_STATE_HOME`).
#[doc(hidden)]
pub fn keep_in_own_folders() -> PathBuf {
    OWN_FOLDERS.get_or_init(fresh_folders).clone()
}

/// Use paths relative to the isolated test process's private working directory.
#[cfg(test)]
pub(crate) fn keep_in_test_folders(root: PathBuf) {
    std::fs::create_dir_all(root.join("runtime")).unwrap();
    std::fs::create_dir_all(root.join("state/screens")).unwrap();
    OWN_FOLDERS.set(root).expect("a fresh test process");
}

/// Where screens are listed (and their logs and settings kept).
pub fn dir() -> PathBuf {
    olo_xdg::legacy::runtime_file(&runtime_dir(), "olo-screens")
}

/// Read at most `max_bytes` from a verified regular file without following
/// symlinks or blocking on a FIFO.
pub(crate) fn read_bounded_regular(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path).ok()?;
    read_bounded_file(f, max_bytes)
}

fn read_bounded_file(f: std::fs::File, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 << 10));
    f.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= max_bytes).then_some(buf)
}

/// Where screens' logs go: a folder of their own in `dir` (made as it's
/// asked for), not among the screens listed, which Deskbar follows (each
/// screen's session writes its log a few times a second: each a wake for
/// it, 2026-11-15).
fn logs_dir(dir: &Path) -> PathBuf {
    let logs = dir.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    logs
}

fn open_screen_log(runtime: &Path, directories: &[&str], filename: &str, append: bool) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let component = |name: &str| {
        if name.is_empty() || matches!(name, "." | "..") || name.contains('/') {
            return Err(ErrorKind::InvalidInput);
        }
        CString::new(name).map_err(|_| ErrorKind::InvalidInput)
    };
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mut directory = std::fs::OpenOptions::new().read(true).custom_flags(dir_flags).open(runtime)?;
    for name in std::iter::once("logs").chain(directories.iter().copied()) {
        let name = component(name)?;
        // SAFETY: the directory descriptor and component are valid.
        if unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let error = Error::last_os_error();
            if error.kind() != ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        // SAFETY: the descriptor is still open and the component is NUL-terminated.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), dir_flags) };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor.
        directory = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    let name = component(filename)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | if append { libc::O_APPEND } else { 0 };
    // SAFETY: the descriptor and component are valid, and the last argument is the creation mode.
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: openat returned a fresh descriptor.
    let log = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = log.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(ErrorKind::InvalidInput.into());
    }
    if !append {
        log.set_len(0)?;
    }
    Ok(log)
}

/// Marks that the person has screen `name`'s pointer and keys (Agent
/// Screens' Take Control), in `dir`: the viewer's pid, while they have
/// them.
fn control_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.control"))
}

/// Stable per-screen flock inode serializing Take Control (`LOCK_EX`),
/// in-flight agent CLI actions (`LOCK_SH`), and `.control` marker cleanup
/// (never unlinked while screens exist, so releasing an old control lock can
/// never remove a replacement controller's `.control` marker).
fn control_lock_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.control.lock"))
}

/// Stable per-screen flock inode serializing lifecycle transitions (`start`,
/// `stop`, `clear`, `archive`, `delete`) so generation checks are atomic.
fn lifecycle_lock_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.lifecycle.lock"))
}

fn open_stable_lock(path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("couldn't open lock {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() || meta.uid() != uid {
        return Err(format!("refusing unsafe lock file {}", path.display()));
    }
    Ok(file)
}

fn lock_lifecycle_in(dir: &Path, name: &str) -> Result<std::fs::File, String> {
    lifecycle_lock_in(dir, name, libc::LOCK_EX)
}

pub(crate) fn try_lock_lifecycle_in(dir: &Path, name: &str) -> Result<std::fs::File, String> {
    lifecycle_lock_in(dir, name, libc::LOCK_EX | libc::LOCK_NB)
}

fn lifecycle_lock_in(dir: &Path, name: &str, mode: libc::c_int) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd as _;
    require_valid_name(name)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create runtime folder: {e}"))?;
    let file = open_stable_lock(&lifecycle_lock_file(dir, name))?;
    // SAFETY: valid owned fd.
    if unsafe { libc::flock(file.as_raw_fd(), mode) } != 0 {
        return Err(format!("couldn't lock lifecycle for {name}: {}", std::io::Error::last_os_error()));
    }
    Ok(file)
}

/// Read `/proc/{pid}/stat`'s 22nd field (process start time in clock ticks) to
/// detect PID reuse when validating `.control` or session identity.
pub fn proc_start_ticks(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    started_ticks(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_control_lock_meta(bytes: &[u8]) -> Option<(i32, Option<u64>)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse::<i32>().ok().filter(|&p| p > 0)?;
    let ticks = parts.next().and_then(|t| t.parse::<u64>().ok());
    Some((pid, ticks))
}

fn is_controller_alive(pid: i32, expected_ticks: Option<u64>) -> bool {
    if pid <= 0 {
        return false;
    }
    if let Some(exp) = expected_ticks
        && proc_start_ticks(pid) != Some(exp)
    {
        return false;
    }
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| is_controller_exe(&exe))
}

/// Exclusive advisory lock (`flock`) on a running screen's Take Control lease.
///
/// Holds `LOCK_EX` on both the stable `NAME.control.lock` (serializing against
/// new viewers, in-flight agent CLI actions, and `screens::stop`) and on
/// `NAME.control` (compatible with legacy/current `olo-rex-link`), checks any
/// pre-existing non-flocking viewer PID before truncating, records `(dev, ino)`
/// so releasing an old handle can never unlink a replacement controller's
/// `.control` marker, and keeps `NAME.control` containing the plain decimal PID.
pub struct ControlLock {
    marker_path: PathBuf,
    marker_id: (u64, u64),
    stable_lock: Option<std::fs::File>,
    marker_file: Option<std::fs::File>,
}

impl ControlLock {
    pub fn release(&mut self) {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::MetadataExt as _;
        let marker = self.marker_file.take();
        let stable = self.stable_lock.take();
        if let Some(file) = marker {
            // Unlink ONLY while still holding both locks AND only if the path
            // on disk still points to the exact `(dev, ino)` we created.
            if let Ok(pm) = std::fs::symlink_metadata(&self.marker_path)
                && pm.file_type().is_file()
                && (pm.dev(), pm.ino()) == self.marker_id
            {
                let _ = std::fs::remove_file(&self.marker_path);
            }
            // Explicit `LOCK_UN` before `close` ensures a concurrent `fork()`
            // in another thread (prior to `O_CLOEXEC`) cannot keep the flock alive.
            // SAFETY: valid owned fd.
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            drop(file);
        }
        if let Some(s) = stable {
            let _ = s.set_len(0);
            // SAFETY: valid owned fd.
            unsafe {
                libc::flock(s.as_raw_fd(), libc::LOCK_UN);
            }
            drop(s);
        }
    }
}

impl Drop for ControlLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Shared lease held by an in-flight agent CLI mutating action on `NAME` so
/// Take Control cannot interleave mid-drag (and an action cannot begin while
/// Take Control holds `LOCK_EX`).
pub struct ActionLease {
    stable_lock: Option<std::fs::File>,
}

impl Drop for ActionLease {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd as _;
        if let Some(s) = self.stable_lock.take() {
            // SAFETY: valid owned fd; unlock before close so a concurrent fork
            // cannot briefly keep LOCK_SH held.
            unsafe {
                libc::flock(s.as_raw_fd(), libc::LOCK_UN);
            }
            drop(s);
        }
    }
}

/// Acquire a shared action lease for screen `name` (waiting while the person
/// controls it, matching `controlled(name)` semantics).
pub fn acquire_action_lease(name: &str) -> Result<ActionLease, String> {
    acquire_action_lease_in(&dir(), name)
}

pub(crate) fn acquire_action_lease_in(dir: &Path, name: &str) -> Result<ActionLease, String> {
    use std::os::fd::AsRawFd as _;
    require_valid_name(name)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create runtime folder: {e}"))?;
    let stable = open_stable_lock(&control_lock_file(dir, name))?;
    // First try non-blocking so we can check if someone else holds Take Control.
    // SAFETY: valid owned fd.
    if unsafe { libc::flock(stable.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(format!("someone is controlling screen {name} right now"));
    }
    // Also honor an unchanged `olo-rex-link` or legacy viewer that only holds
    // `NAME.control` (without `NAME.control.lock`).
    if controlled_in(dir, name) {
        unsafe {
            libc::flock(stable.as_raw_fd(), libc::LOCK_UN);
        }
        return Err(format!("someone is controlling screen {name} right now"));
    }
    Ok(ActionLease { stable_lock: Some(stable) })
}

/// Acquire exclusive Take Control lock for screen `name`, failing without
/// modifying `.control` if another viewer or an in-flight agent action holds it.
pub fn try_acquire_control(name: &str) -> Result<ControlLock, String> {
    try_acquire_control_in(&dir(), name)
}

pub(crate) fn try_acquire_control_in(dir: &Path, name: &str) -> Result<ControlLock, String> {
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    require_valid_name(name)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create control folder: {e}"))?;
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let my_pid = std::process::id() as i32;
    let my_ticks = proc_start_ticks(my_pid);

    let mut stable = open_stable_lock(&control_lock_file(dir, name))?;
    // SAFETY: valid owned fd.
    if unsafe { libc::flock(stable.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Someone else is controlling or acting on this screen.".into());
    }

    let path = control_file(dir, name);
    for _ in 0..4 {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|e| format!("couldn't open control lock for {name}: {e}"))?;
        let fm = file.metadata().map_err(|e| format!("stat control lock for {name}: {e}"))?;
        if !fm.file_type().is_file() || fm.uid() != uid {
            return Err(format!("refusing unsafe control marker for {name}"));
        }
        // SAFETY: `file` is a valid owned file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("Someone else is controlling this screen.".into());
        }
        let same_inode = std::fs::symlink_metadata(&path).is_ok_and(|pm| pm.file_type().is_file() && fm.dev() == pm.dev() && fm.ino() == pm.ino());
        if !same_inode {
            continue;
        }
        // Guard against a live legacy non-flocking viewer BEFORE truncating.
        if fm.len() > 0 && fm.len() <= 64 {
            let mut existing = Vec::new();
            if file.seek(SeekFrom::Start(0)).is_ok()
                && std::io::Read::by_ref(&mut file).take(65).read_to_end(&mut existing).is_ok()
                && let Some((other_pid, _)) = parse_control_lock_meta(&existing)
                && other_pid != my_pid
                && is_controller_alive(other_pid, None)
            {
                return Err("Someone else is controlling this screen.".into());
            }
        }
        // Record `(pid, start_ticks)` in the stable lock file for PID-reuse
        // validation, and keep plain decimal `{pid}` in `.control` for full
        // compatibility with legacy/current `olo-rex-link` readers.
        let _ = stable.set_len(0);
        let _ = stable.seek(SeekFrom::Start(0));
        if let Some(t) = my_ticks {
            let _ = write!(stable, "{my_pid} {t}");
        } else {
            let _ = write!(stable, "{my_pid}");
        }
        let _ = stable.flush();

        if let Err(e) = file.set_len(0).and_then(|()| file.seek(SeekFrom::Start(0))).and_then(|_| write!(file, "{my_pid}")).and_then(|()| file.flush()) {
            if std::fs::symlink_metadata(&path).is_ok_and(|pm| fm.dev() == pm.dev() && fm.ino() == pm.ino()) {
                let _ = std::fs::remove_file(&path);
            }
            return Err(format!("couldn't write control lock for {name}: {e}"));
        }
        return Ok(ControlLock { marker_path: path, marker_id: (fm.dev(), fm.ino()), stable_lock: Some(stable), marker_file: Some(file) });
    }
    Err("Someone else is controlling this screen.".into())
}

/// Static capability markers kept in `.rodata` even under release `-O3`
/// inlining so `olo-rex-link`'s ELF section check reliably detects that this
/// `olo-screen` honors helper `.control.lock` leases, `.lifecycle.lock` guarded
/// acts (`stop-expected`/`delete-expected`/`clear-expected`), and `--part`
/// exports (LLVM otherwise folds short literals into immediate integer
/// comparisons in `.text`).
#[used]
static HELPER_CONTROL_MARKERS: [u8; 50] = *b"olo-rex-link\0.control.lock\0.lifecycle.lock\0--part\0";

/// Whether `exe` (resolved from `/proc/PID/exe`) is an Olo viewer or Rex
/// helper permitted to hold a screen's `.control` lock (`olo-screen`,
/// `olo-rex`, `olo-rex-link*`, or the current test executable).
fn is_controller_exe(exe: &Path) -> bool {
    let Some(raw) = exe.file_name().and_then(|n| n.to_str()) else { return false };
    let clean = raw.trim_end_matches(" (deleted)");
    if clean == "olo-screen" || clean == "olo-rex" || clean.starts_with("olo-rex-link") {
        return true;
    }
    std::env::current_exe().ok().and_then(|me| me.file_name().map(|m| m == raw || m == clean)).unwrap_or(false)
}

/// What `olo-screen` answers an action on screen `name` while the person
/// controls it (Take Control). A program that reads the helper's words
/// knows the refusal by [`says_controlled`], kept beside it.
pub fn controlled_answer(name: &str) -> String {
    format!(
        "the person is controlling screen {name} (Agent Screens' Take Control): nothing was done. Wait until they hand it back (olo-screen wait {name} --free), then look at it again before going on: they may have changed what's on it."
    )
}

/// Whether `words`, a helper's refusal, say that someone controls the
/// screen: [`controlled_answer`], or the control lock's own refusals
/// (`try_acquire_control`, a stop that met a Take Control just begun).
/// Agent Screens says such a refusal in its own words.
pub fn says_controlled(words: &str) -> bool {
    ["is controlling screen", "is controlling this screen", "controlling or acting on this screen", "is being controlled"].iter().any(|said| words.contains(said))
}

/// Whether the person is controlling screen `name` now (a viewer that
/// took it over and has since gone doesn't count).
pub fn controlled(name: &str) -> bool {
    controlled_in(&dir(), name)
}

/// Whether the person is controlling screen `name` inside runtime directory
/// `dir` right now (verifies controller PID, executable identity, and
/// optional start ticks from `NAME.control` / `NAME.control.lock`).
pub fn controlled_in(dir: &Path, name: &str) -> bool {
    if !valid_name(name) {
        return false;
    }
    let Some(bytes) = read_bounded_regular(&control_file(dir, name), 64) else { return false };
    let Some((pid, inline_ticks)) = parse_control_lock_meta(&bytes) else { return false };
    // Check optional `(pid, start_ticks)` recorded in the stable lock sidecar
    // so a recycled PID from a crashed helper is not mistaken for the owner.
    let expected_ticks = inline_ticks.or_else(|| read_bounded_regular(&control_lock_file(dir, name), 64).and_then(|b| parse_control_lock_meta(&b)).filter(|(p, _)| *p == pid).and_then(|(_, t)| t));
    is_controller_alive(pid, expected_ticks)
}

/// Forget the screens this process said the person controls (a viewer
/// starting: an upgrade re-executes it with the same pid).
pub fn clear_controlled_by_me() {
    clear_controlled_in(&dir());
}

fn clear_controlled_in(dir: &Path) {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let me = std::process::id() as i32;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|e| e == "control") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()).filter(|n| valid_name(n)) else { continue };
        let Some(bytes) = read_bounded_regular(&path, 64) else { continue };
        if !parse_control_lock_meta(&bytes).is_some_and(|(p, _)| p == me) {
            continue;
        }
        // Serialize with `NAME.control.lock` and verify `(dev, ino)` before unlinking.
        let Ok(stable) = open_stable_lock(&control_lock_file(dir, name)) else { continue };
        if unsafe { libc::flock(stable.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(&path) else {
            continue;
        };
        let Ok(fm) = file.metadata() else { continue };
        if !fm.file_type().is_file() {
            continue;
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0
            && std::fs::symlink_metadata(&path).is_ok_and(|pm| pm.file_type().is_file() && pm.dev() == fm.dev() && pm.ino() == fm.ino())
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// A name a screen can have: starts with a letter or digit, followed by
/// letters, digits, `-` or `_` (never option-shaped `-…` or path-shaped).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 40 && name.as_bytes()[0].is_ascii_alphanumeric() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Single validation gate for every operation taking a screen name.
pub(crate) fn require_valid_name(name: &str) -> Result<(), String> {
    if valid_name(name) { Ok(()) } else { Err(format!("{name:?} can't name a screen (letters, digits, - and _)")) }
}

/// Whether a process with this command line and environment is screen
/// `name`'s session: an olo-session (`tabula-session` before the rename)
/// started for it, as its environment says (`OLO_SCREEN`, given at
/// `start` and kept across an upgrade's re-execution). Its command line
/// isn't: a session re-executed itself bare after an upgrade, so a
/// screen known by `--headless` there looked ended, `list` dropped it,
/// and it ran on unknown (ten on 2026-11-07, each with its own display
/// server).
fn is_session_of(cmdline: &[u8], environ: &[u8], name: &str) -> bool {
    olo_rex_link::screen_session_name(cmdline, environ) == Some(name.as_bytes())
}

/// Whether a session with this environment is one of the screens listed
/// in `here` (this olo-screen's runtime folder): it was started under
/// that folder (`XDG_RUNTIME_DIR`, which a screen's session takes from
/// the olo-screen that starts it and keeps). One started under another
/// folder is listed there, and nothing here can call it a stray: a tool
/// that keeps its screens in a runtime folder of its own
/// (tools/dev/readme-shots) saw every other running screen as one, and
/// each `start` and `stop` it made ended them all, another agent's
/// screen in the middle of its work among them (2026-11-16).
fn listed_in(environ: &[u8], here: &Path) -> bool {
    let theirs = runtime_from_environ(environ).unwrap_or_else(fallback_runtime_dir);
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    real(&theirs) == real(here)
}

fn runtime_from_environ(environ: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    environ.split(|b| *b == 0).find_map(|v| v.strip_prefix(b"XDG_RUNTIME_DIR=")).filter(|d| !d.is_empty()).map(|d| PathBuf::from(std::ffi::OsStr::from_bytes(d)))
}

/// The screen a process is the session of, if it's a screen's session
/// (the name from its launch environment).
fn screen_of(pid: i32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let name = std::str::from_utf8(olo_rex_link::screen_session_name(&cmdline, &environ)?).ok()?;
    valid_name(name).then(|| name.to_owned())
}

/// Shared session identity check scoped to `rt_screens_dir`: true iff `pid` is
/// a live `olo-session` (or `tabula-session`) process whose environment
/// declares the screen name and an `XDG_RUNTIME_DIR` matching `rt_screens_dir`'s
/// runtime root, and whose `/proc/PID/stat` start ticks match `expected_start_ticks`
/// when supplied (Astra #2: prevents cross-runtime and same-runtime PID reuse).
pub fn is_screen_session_alive_in(rt_screens_dir: &Path, pid: i32, name: &str, expected_start_ticks: Option<u64>) -> bool {
    session_presence(rt_screens_dir, pid, name, expected_start_ticks) == SessionPresence::Running
}

/// Whether the specified session was verified live, confirmed gone, or could
/// not be identified. An unverified session may still own its screen files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPresence {
    Running,
    Gone,
    Unverified,
}

/// Check session identity without interpreting a failed observation as exit.
pub fn screen_session_presence_in(rt_screens_dir: &Path, pid: i32, name: &str, expected_start_ticks: Option<u64>) -> SessionPresence {
    session_presence(rt_screens_dir, pid, name, expected_start_ticks)
}

fn session_presence(rt_screens_dir: &Path, pid: i32, name: &str, expected_start_ticks: Option<u64>) -> SessionPresence {
    use SessionPresence::*;
    if pid <= 0 || !valid_name(name) {
        return Gone;
    }
    match read_session_process(pid, expected_start_ticks) {
        Ok(Some(process)) => {
            let Some(observed) = olo_rex_link::screen_session_name(&process.cmdline, &process.environ).filter(|name| !name.is_empty()) else {
                return if process.environ_complete { Gone } else { Unverified };
            };
            if !process.environ_complete && (!process.has_preferred_screen_name() || runtime_from_environ(&process.environ).is_none()) {
                return Unverified;
            }
            let here = rt_screens_dir.parent().unwrap_or(rt_screens_dir);
            let matches = observed == name.as_bytes() && listed_in(&process.environ, here);
            if matches {
                Running
            } else if process.environ_complete {
                Gone
            } else {
                Unverified
            }
        }
        Ok(None) => Gone,
        Err(_) if process_exited(pid) => Gone,
        Err(_) => Unverified,
    }
}

struct SessionProcess {
    cmdline: Vec<u8>,
    environ: Vec<u8>,
    environ_complete: bool,
}

impl SessionProcess {
    fn has_preferred_screen_name(&self) -> bool {
        let arg0 = self.cmdline.split(|&byte| byte == 0).next().unwrap_or_default();
        let executable = arg0.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
        let key = if executable == b"tabula-session" { b"TABULA_SCREEN=".as_slice() } else { b"OLO_SCREEN=".as_slice() };
        self.environ.split(|&byte| byte == 0).any(|entry| entry.starts_with(key))
    }
}

/// None when no screen's session can have this PID: it has ended, or it is
/// another program or the desktop ([`is_desktop_session`]).
fn read_session_process(pid: i32, expected_start_ticks: Option<u64>) -> std::io::Result<Option<SessionProcess>> {
    let (stat, stat_cut) = read_proc_field(pid, "stat")?;
    if stat_cut {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let fields = stat_tail(&stat).ok_or(std::io::ErrorKind::InvalidData)?;
    let state = fields.split_whitespace().next();
    let ticks = started_ticks(&stat).ok_or(std::io::ErrorKind::InvalidData)?;
    if matches!(state, Some("Z" | "X" | "x")) || expected_start_ticks.is_some_and(|expected| expected != ticks) {
        return Ok(None);
    }
    let (cmdline, cmdline_cut) = read_proc_field(pid, "cmdline")?;
    if cmdline.is_empty() {
        // Kernel threads have no command line. A user process can temporarily
        // have none while replacing its address space during exec.
        const PF_KTHREAD: u64 = 0x0020_0000;
        let flags = fields.split_whitespace().nth(6).and_then(|field| field.parse::<u64>().ok()).ok_or(std::io::ErrorKind::InvalidData)?;
        if flags & PF_KTHREAD != 0 {
            return Ok(None);
        }
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    if cmdline.first() == Some(&0) || !cmdline.contains(&0) {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    if !olo_rex_link::is_screen_session_command(&cmdline) {
        return Ok(None);
    }
    let desktop = |environ_refused| !cmdline_cut && is_desktop_session(pid, ticks, &cmdline, environ_refused);
    if desktop(false) {
        return Ok(None);
    }
    let (mut environ, may_be_cut) = match read_proc_field(pid, "environ") {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied && desktop(true) => return Ok(None),
        read => read?,
    };
    let environ_complete = !may_be_cut && environ.ends_with(&[0]);
    // The trailing fragment cannot establish either a name or a runtime.
    environ.truncate(environ.iter().rposition(|&byte| byte == 0).map_or(0, |end| end + 1));
    Ok(Some(SessionProcess { cmdline, environ, environ_complete }))
}

/// Whether the session that began at `started` is the desktop on the
/// computer's own displays. No screen's session is: `start` always gives it
/// `--headless`.
///
/// With Put the Desktop First on, the desktop holds `CAP_SYS_NICE` and Linux
/// refuses its environment to the account's other programs
/// (`environ_refused`). Its command line and status stay readable. The login
/// entry gives no arguments, so `--tty-udev` is there only once the session
/// has replaced itself for an upgrade. Until then the capability tells the
/// desktop apart: the login gives it to nothing else. A screen that an old
/// version restarted without its arguments has neither, so one whose
/// environment can't be read is still unverified.
fn is_desktop_session(pid: i32, started: u64, cmdline: &[u8], environ_refused: bool) -> bool {
    // The last argument is known whole by its NUL.
    let Some(arguments) = cmdline.strip_suffix(&[0]) else { return false };
    let named = |argument: &[u8]| arguments.split(|&byte| byte == 0).skip(1).any(|given| given == argument);
    if named(b"--headless") || !(named(b"--tty-udev") || (environ_refused && may_set_priorities(pid))) {
        return false;
    }
    // What was read is this session's only if the PID is still its own.
    read_proc_field(pid, "stat").is_ok_and(|(stat, cut)| !cut && started_ticks(&stat) == Some(started))
}

/// Whether the process is permitted `CAP_SYS_NICE`. Linux goes by the
/// permitted set when it refuses the environment.
fn may_set_priorities(pid: i32) -> bool {
    let Ok((status, false)) = read_proc_field(pid, "status") else { return false };
    let permitted = String::from_utf8_lossy(&status).lines().find_map(|line| u64::from_str_radix(line.strip_prefix("CapPrm:")?.trim(), 16).ok());
    permitted.is_some_and(|held| held & (1 << olo_system::caps::SYS_NICE) != 0)
}

/// The initial data read normally covers the executable name and most session
/// environments. Longer files take several reads, between which exec can replace
/// the address space. A full final read followed by EOF may have been cut short.
fn read_proc_file(path: impl AsRef<Path>) -> std::io::Result<(Vec<u8>, bool)> {
    const INITIAL: usize = 128 * 1024;
    const MAX: usize = 16 * 1024 * 1024;
    let path = path.as_ref();
    let mut file = std::fs::File::open(path)?;
    let mut bytes = vec![0; INITIAL];
    let mut filled = 0;
    let mut may_be_cut = false;
    loop {
        if filled == bytes.len() {
            if filled == MAX {
                break;
            }
            bytes.resize((filled * 2).min(MAX), 0);
        }
        let remaining = bytes.len() - filled;
        match read_proc_chunk(&mut file, &mut bytes[filled..])? {
            0 => break,
            n => {
                filled += n;
                may_be_cut = n == remaining;
            }
        }
    }
    bytes.truncate(filled);
    if may_be_cut && filled < MAX {
        // Confirm a boundary-sized observation from a fresh open with room
        // for more data. The same bytes must arrive in one read, then EOF.
        drop(file);
        let mut retry = std::fs::File::open(path)?;
        let mut observed = vec![0; (filled * 2).min(MAX)];
        let n = read_proc_chunk(&mut retry, &mut observed)?;
        may_be_cut = n != filled || observed[..n] != bytes || read_proc_chunk(&mut retry, &mut observed[n..])? != 0;
    }
    Ok((bytes, may_be_cut))
}

fn read_proc_chunk(file: &mut std::fs::File, bytes: &mut [u8]) -> std::io::Result<usize> {
    use std::io::{ErrorKind, Read as _};
    loop {
        match file.read(bytes) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn read_proc_field(pid: i32, field: &str) -> std::io::Result<(Vec<u8>, bool)> {
    #[cfg(test)]
    {
        tests::before_process_read(pid, field)?;
        if let Some(result) = tests::overridden_process_read(pid, field) {
            return Ok(result);
        }
    }
    read_proc_file(format!("/proc/{pid}/{field}"))
}

fn process_exited(pid: i32) -> bool {
    match open_pidfd(pid) {
        PidfdOpen::Exited => true,
        PidfdOpen::Opened(fd) => pidfd_is_exited(&fd),
        PidfdOpen::Unavailable => false,
    }
}

fn read_process_field(pid: i32, field: &str) -> std::io::Result<Vec<u8>> {
    #[cfg(test)]
    tests::before_process_read(pid, field)?;
    std::fs::read(format!("/proc/{pid}/{field}"))
}

/// Shared session identity check in this process's runtime directory: true iff
/// `pid` is a live `olo-session` (or `tabula-session`) process whose environment
/// declares this screen name under this runtime directory.
pub fn is_screen_session_alive(pid: i32, name: &str) -> bool {
    is_screen_session_alive_in(&dir(), pid, name, None)
}

/// When a process started, in clock ticks since boot (`/proc/PID/stat`'s
/// 22nd field, after its name in parentheses, which may hold anything).
fn started_ticks(stat: &[u8]) -> Option<u64> {
    stat_tail(stat)?.split_ascii_whitespace().nth(19)?.parse().ok()
}

/// The kernel fields after comm, which can contain arbitrary bytes and ')'.
pub(crate) fn stat_tail(stat: &[u8]) -> Option<&str> {
    let end = stat.iter().rposition(|&byte| byte == b')')?;
    std::str::from_utf8(&stat[end + 1..]).ok()
}

/// How long ago process `pid` started.
fn age(pid: i32) -> Option<Duration> {
    let ticks = proc_start_ticks(pid)?;
    let uptime: f64 = std::fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    Some(Duration::from_secs_f64((uptime - ticks as f64 / hz).max(0.0)))
}

fn parent(pid: i32) -> Option<i32> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    stat_tail(&stat)?.split_ascii_whitespace().nth(1)?.parse().ok()
}

struct StrayCandidate {
    pid: i32,
    name: String,
    start_ticks: Option<u64>,
}

struct PinnedStray {
    pid: i32,
    same_name: bool,
    fd: std::os::fd::OwnedFd,
}

/// Look for sessions left behind before publishing a descriptor. Check
/// the requested name at any age and give other launches two minutes
/// to start. Skip nested screens and sessions listed in another runtime.
fn strays(rt_dir: &Path, name: &str) -> Vec<StrayCandidate> {
    #[cfg(test)]
    if let Some(candidates) = tests::stray_candidates() {
        return candidates;
    }
    let here = rt_dir.parent().unwrap_or(rt_dir);
    let in_a_screen = |pid: i32| {
        let mut p = parent(pid);
        for _ in 0..64 {
            match p {
                Some(q) if q > 1 => {
                    if screen_of(q).is_some() {
                        return true;
                    }
                    p = parent(q);
                }
                _ => return false,
            }
        }
        false
    };
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
        if std::fs::read_to_string(format!("/proc/{pid}/comm")).map_or(true, |c| !c.trim().ends_with("-session")) {
            continue;
        }
        let start_ticks = proc_start_ticks(pid);
        let Some(screen) = screen_of(pid) else { continue };
        if !std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|e| listed_in(&e, here)) {
            continue;
        }
        let old = age(pid).is_some_and(|a| a > Duration::from_secs(120));
        if (screen == name || old) && !in_a_screen(pid) {
            out.push(StrayCandidate { pid, name: screen, start_ticks });
        }
    }
    out
}

/// End sessions `pids` (each a screen's, in a process group of its own):
/// asked first, then, any still there after 5 s, their whole process
/// group ended (app_server and what the session started with it), so
/// none is left running unknown.
fn end_sessions(strays: &[PinnedStray]) -> Result<(), String> {
    #[cfg(test)]
    if tests::record_end_sessions(&strays.iter().map(|stray| stray.pid).collect::<Vec<_>>()) {
        return Ok(());
    }
    for stray in strays {
        let _ = signal_pidfd(&stray.fd, libc::SIGTERM, 0);
    }
    let until = Instant::now() + Duration::from_secs(5);
    while strays.iter().any(|stray| !pidfd_is_exited(&stray.fd)) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let until = Instant::now() + Duration::from_secs(2);
    for stray in strays.iter().filter(|stray| !pidfd_is_exited(&stray.fd)) {
        tracing::warn!(pid = stray.pid, "a screen's session didn't end when asked; ending its process group");
        kill_pinned_group(&stray.fd, stray.pid);
    }
    while strays.iter().any(|stray| !pidfd_is_exited(&stray.fd)) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    if strays.iter().any(|stray| stray.same_name && !pidfd_is_exited(&stray.fd)) {
        return Err("the previous screen session is still ending".into());
    }
    Ok(())
}

/// End unlisted sessions. The caller holds `held_name`'s lifecycle lock.
fn end_strays(rt_dir: &Path, held_name: &str) -> Result<(), String> {
    #[cfg(test)]
    if tests::record_stray_sweep(held_name) {
        return Ok(());
    }
    let mut by_name = std::collections::BTreeMap::<String, Vec<StrayCandidate>>::new();
    for candidate in strays(rt_dir, held_name) {
        by_name.entry(candidate.name.clone()).or_default().push(candidate);
    }
    let mut locks = Vec::new();
    let mut unlisted = Vec::new();
    for (name, mut candidates) in by_name {
        let lock = if name == held_name {
            None
        } else {
            match inspect_screen_in(rt_dir, &name) {
                InspectScreen::Running(screen) => candidates.retain(|candidate| candidate.pid != screen.pid),
                InspectScreen::Stopped => {}
                InspectScreen::Error(_) => continue,
            }
            if candidates.is_empty() {
                continue;
            }
            let Ok(lock) = try_lock_lifecycle_in(rt_dir, &name) else { continue };
            Some(lock)
        };
        let listed = match inspect_screen_in(rt_dir, &name) {
            InspectScreen::Running(screen) => Some(screen.pid),
            InspectScreen::Stopped => None,
            InspectScreen::Error(error) if name == held_name => return Err(error),
            InspectScreen::Error(_) => continue,
        };
        let before = unlisted.len();
        for candidate in candidates.into_iter().filter(|candidate| Some(candidate.pid) != listed) {
            match pin_stray(rt_dir, &candidate, name == held_name) {
                Ok(Some(pinned)) => {
                    tracing::info!(pid = candidate.pid, screen = name, "a screen's session nothing lists; ending it");
                    unlisted.push(pinned);
                }
                Ok(None) => {}
                Err(error) if name == held_name => return Err(error),
                Err(error) => tracing::warn!(pid = candidate.pid, screen = name, "{error}"),
            }
        }
        if unlisted.len() != before {
            locks.extend(lock);
        }
    }
    let ended = end_sessions(&unlisted);
    drop(locks);
    ended
}

fn pin_stray(rt_dir: &Path, candidate: &StrayCandidate, same_name: bool) -> Result<Option<PinnedStray>, String> {
    let unverifiable = || format!("the previous session for screen {:?} could not be verified", candidate.name);
    let fd = match open_pidfd(candidate.pid) {
        PidfdOpen::Opened(fd) => fd,
        PidfdOpen::Exited => return Ok(None),
        PidfdOpen::Unavailable => return Err(unverifiable()),
    };
    let ticks = candidate.start_ticks.ok_or_else(unverifiable)?;
    match session_presence(rt_dir, candidate.pid, &candidate.name, Some(ticks)) {
        SessionPresence::Gone => Ok(None),
        SessionPresence::Unverified => Err(unverifiable()),
        SessionPresence::Running if pidfd_is_exited(&fd) => Ok(None),
        SessionPresence::Running => Ok(Some(PinnedStray { pid: candidate.pid, same_name, fd })),
    }
}

impl Screen {
    /// Its session is still running in `rt_screens_dir`: the process listed is
    /// this screen's session (`is_session_of`), belongs to `rt_screens_dir`'s
    /// runtime root (`listed_in`), and matches persisted `start_ticks` in
    /// `{name}.json` when present.
    pub fn running_in(&self, rt_screens_dir: &Path) -> bool {
        self.presence_in(rt_screens_dir) == SessionPresence::Running
    }

    fn presence_in(&self, rt_screens_dir: &Path) -> SessionPresence {
        let persisted_ticks = read_bounded_regular(&rt_screens_dir.join(format!("{}.json", self.name)), 64 * 1024)
            .and_then(|b| serde_json::from_slice::<ScreenOnDisk>(&b).ok())
            .filter(|d| d.screen.pid == self.pid && d.screen.started == self.started)
            .and_then(|d| d.start_ticks);
        session_presence(rt_screens_dir, self.pid, &self.name, persisted_ticks)
    }

    /// Its session is still running: the process listed is this
    /// screen's session (`is_session_of`), whatever its command line
    /// says now.
    pub fn running(&self) -> bool {
        self.running_in(&dir())
    }

    /// Still running and reachable: its session alive and its socket
    /// there.
    pub fn alive(&self) -> bool {
        self.running() && self.olo_socket.exists()
    }

    fn client(&self) -> Result<Client, String> {
        Client::connect_to(&self.olo_socket).map_err(|e| format!("screen {} isn't answering: {e}", self.name))
    }

    pub fn request(&self, request: &Request) -> Result<Reply, String> {
        self.client()?.request(request).map_err(|e| e.to_string())
    }

    /// Send one IPC `request` to this screen's `app_server` under a single
    /// monotonic deadline covering connect, write, and reply (B.5).
    pub fn request_timeout(&self, request: &Request, limit: Duration) -> Result<Reply, String> {
        request_unix_deadline(&self.olo_socket, request, limit)
    }
}

/// Send one `olo_protocol::Request` to `socket` and read its `Reply` within a
/// single monotonic deadline (nonblocking connect + poll-driven write/read so a
/// wedged compositor or full accept queue can never hang under a lifecycle lock).
pub(crate) fn request_unix_deadline(socket: &Path, request: &Request, limit: Duration) -> Result<Reply, String> {
    request_unix_until(socket, request, Instant::now() + limit)
}

pub(crate) fn request_unix_until(socket: &Path, request: &Request, deadline: Instant) -> Result<Reply, String> {
    match CompositorClient::connect_until(socket, deadline)?.request(request)? {
        Reply::Error { message } => Err(message),
        other => Ok(other),
    }
}

/// Requests to one compositor connection with a shared deadline.
pub(crate) struct CompositorClient {
    stream: std::os::unix::net::UnixStream,
    deadline: Instant,
    leftover: Vec<u8>,
}

const COMPOSITOR_TIMEOUT: &str = "compositor request timed out";
pub(crate) const INVENTORY_TIMEOUT: Duration = Duration::from_secs(2);

fn compositor_error(context: &str, error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::TimedOut { COMPOSITOR_TIMEOUT.into() } else { format!("{context}: {error}") }
}

impl CompositorClient {
    pub(crate) fn connect_until(socket: &Path, deadline: Instant) -> Result<Self, String> {
        if Instant::now() >= deadline {
            return Err(COMPOSITOR_TIMEOUT.into());
        }
        let stream = crate::rex_sock::connect_compositor_verified(socket, deadline).map_err(|e| compositor_error("compositor isn't answering", e))?;
        Ok(Self { stream, deadline, leftover: Vec::new() })
    }

    pub(crate) fn request(&mut self, request: &Request) -> Result<Reply, String> {
        let mut line = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        line.push(b'\n');
        crate::rex_sock::write_all_deadline(&self.stream, &line, self.deadline, None, None).map_err(|e| compositor_error("compositor write failed", e))?;
        loop {
            let raw = if let Some(pos) = self.leftover.iter().position(|&b| b == b'\n') {
                let tail = self.leftover.split_off(pos + 1);
                let mut line = std::mem::replace(&mut self.leftover, tail);
                line.pop();
                line
            } else {
                let Some((mut line, tail)) =
                    crate::rex_sock::read_line_deadline(&self.stream, 4 * 1024 * 1024, self.deadline, None, None).map_err(|e| compositor_error("compositor read failed", e))?
                else {
                    return Err("compositor closed connection without replying".into());
                };
                if !self.leftover.is_empty() {
                    let mut combined = std::mem::take(&mut self.leftover);
                    combined.append(&mut line);
                    line = combined;
                }
                self.leftover = tail;
                line
            };
            let reply = serde_json::from_slice(&raw).map_err(|e| format!("invalid compositor reply: {e}"))?;
            if !matches!(reply, Reply::Event { .. }) {
                return Ok(reply);
            }
        }
    }
}

impl Screen {
    /// Its windows, front ones with where they are.
    pub fn windows(&self) -> Result<Vec<WindowInfo>, String> {
        match self.request_timeout(&Request::ListWindows, INVENTORY_TIMEOUT)? {
            Reply::Windows { windows } => Ok(windows),
            other => Err(format!("unexpected reply {other:?}")),
        }
    }

    pub fn input(&self, events: Vec<SyntheticEvent>) -> Result<(), String> {
        self.request(&Request::Synthetic { events }).map(drop)
    }

    /// Type `text`: what a US keyboard types as keys, anything else (é,
    /// emoji, CJK) put in whole as an input method would
    /// (`Request::InsertText`), in order.
    pub fn type_text(&self, text: &str) -> Result<(), String> {
        for (keys, run) in runs(text) {
            if keys {
                self.input(type_text(run)?)?;
            } else {
                if let Reply::Error { message } = self.request(&Request::InsertText { text: run.to_owned() })? {
                    return Err(format!("{run:?} couldn't be put in: {message}"));
                }
            }
        }
        Ok(())
    }

    /// Send each batch of events in turn, waiting after each as long as
    /// it says: as a hand would, so what reacts to movement over time (a
    /// drag, a touchpad's lift) sees it as from a person.
    pub fn input_paced(&self, steps: Vec<(Vec<SyntheticEvent>, Duration)>) -> Result<(), String> {
        let mut client = self.client()?;
        for (events, wait) in steps {
            client.request(&Request::Synthetic { events }).map_err(|e| e.to_string())?;
            std::thread::sleep(wait);
        }
        Ok(())
    }

    /// A picture of the whole screen (or one window) at `path`, once it
    /// is written.
    pub fn picture(&self, path: &Path, window: Option<u64>, pointer: bool, format: ImageFormat) -> Result<(), String> {
        let request = Request::Screenshot { path: path.display().to_string(), output: None, window, border: true, pointer, format, as_shown: false };
        self.request(&request).map(drop)
    }

    /// The environment a program on this screen gets: its display and
    /// app_server, no X display (X programs would show on the person's
    /// screen), Chrome's profile of its own (`chrome_home`), and silence
    /// unless the screen has sound.
    pub fn env(&self) -> Vec<(String, String)> {
        // (The kit's, which moves to a screen use too.)
        let mut env = olo_kit::moving::screen_env(&self.name, &self.wayland_display, &self.olo_socket, self.pid, self.sound);
        env.extend(olo_kit::moving::bus_env(self.bus.as_deref(), self.a11y.as_deref()));
        env
    }

    /// Start `argv` on this screen (a bare name is looked for as Olo
    /// finds programs); its pid.
    pub fn run(&self, argv: &[String]) -> Result<u32, String> {
        let program = argv.first().ok_or("no program to run")?;
        let path = if program.contains('/') { PathBuf::from(program) } else { olo_xdg::find_program(program).ok_or_else(|| format!("{program} isn't installed"))? };
        let mut cmd = Command::new(&path);
        cmd.args(&argv[1..]).env_remove("DISPLAY").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        for (k, v) in self.env() {
            cmd.env(k, v);
        }
        // An Electron app's single-instance lock is in its config: the
        // screen's own, or it hands itself to the person's copy.
        if olo_xdg::electron::is_electron(path.as_os_str()) {
            let config = crate::history::dir(&self.name).join("config");
            let _ = std::fs::create_dir_all(&config);
            cmd.env("XDG_CONFIG_HOME", config);
        }
        if let Some(basename) = Path::new(program).file_name().and_then(|name| name.to_str())
            && let Ok(log) = open_screen_log(&dir(), &["programs", &self.name], &format!("{basename}.log"), false)
        {
            cmd.stdout(log.try_clone().map(Stdio::from).unwrap_or_else(|_| Stdio::null())).stderr(Stdio::from(log));
        }
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| format!("{program} couldn't be started: {e}"))?;
        let pid = child.id();
        // Reaped when it ends (a CLI that exits first leaves that to init).
        std::thread::spawn(move || child.wait());
        Ok(pid)
    }
}

/// The running screens, by name. Entries whose session is gone are
/// removed.
pub fn list() -> Vec<Screen> {
    list_in(&dir())
}

pub(crate) fn list_in(runtime_screens_dir: &Path) -> Vec<Screen> {
    let mut screens = Vec::new();
    let Ok(read) = std::fs::read_dir(runtime_screens_dir) else { return screens };
    for e in read.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|n| n.to_str()).filter(|name| valid_name(name)) else { continue };
        let Some(disk) = read_bounded_regular(&path, 64 * 1024).and_then(|b| serde_json::from_slice::<ScreenOnDisk>(&b).ok()) else { continue };
        if disk.screen.name != name {
            continue;
        }
        // (Forgotten only once its session has ended: a socket missing a
        // moment, or a command line that changed, isn't that.)
        match session_presence(runtime_screens_dir, disk.screen.pid, &disk.screen.name, disk.start_ticks) {
            SessionPresence::Running => screens.push(disk.screen),
            SessionPresence::Gone => {
                #[cfg(test)]
                tests::before_dead_cleanup(&path);
                remove_dead_descriptor(runtime_screens_dir, &path, &disk);
            }
            SessionPresence::Unverified => {}
        }
    }
    screens.sort_by(|a, b| a.name.cmp(&b.name));
    screens
}

fn remove_dead_descriptor(rt_dir: &Path, path: &Path, dead: &ScreenOnDisk) {
    let name = &dead.screen.name;
    if path.file_name().and_then(|n| n.to_str()) != Some(format!("{name}.json").as_str()) {
        return;
    }
    // A lifecycle operation can also list screens while holding this lock.
    let Ok(_life) = try_lock_lifecycle_in(rt_dir, name) else { return };
    let Some(current) = read_bounded_regular(path, 64 * 1024).and_then(|bytes| serde_json::from_slice::<ScreenOnDisk>(&bytes).ok()) else { return };
    if current.screen.name == *name
        && current.screen.launch_identity() == dead.screen.launch_identity()
        && current.start_ticks == dead.start_ticks
        && session_presence(rt_dir, current.screen.pid, name, current.start_ticks) == SessionPresence::Gone
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Distinct result of inspecting a screen's runtime descriptor (Astra #2–#3:
/// an unreadable or corrupt descriptor is NEVER treated as "stopped").
pub(crate) enum InspectScreen {
    Running(Screen),
    Stopped,
    Error(String),
}

fn read_screen_descriptor(runtime_screens_dir: &Path, name: &str) -> Result<Option<ScreenOnDisk>, String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    require_valid_name(name)?;
    let path = runtime_screens_dir.join(format!("{name}.json"));
    let f = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("couldn't inspect runtime descriptor for screen {name:?}: {e}")),
    };
    let meta = match f.metadata() {
        Ok(m) => m,
        Err(e) => return Err(format!("couldn't stat runtime descriptor for screen {name:?}: {e}")),
    };
    if !meta.file_type().is_file() || meta.len() > 64 * 1024 {
        return Err(format!("runtime descriptor for screen {name:?} is invalid"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if let Err(e) = f.take(64 * 1024 + 1).read_to_end(&mut bytes) {
        return Err(format!("couldn't read runtime descriptor for screen {name:?}: {e}"));
    }
    if bytes.len() > 64 * 1024 {
        return Err(format!("runtime descriptor for screen {name:?} is invalid"));
    }
    let disk: ScreenOnDisk = serde_json::from_slice(&bytes).map_err(|e| format!("runtime descriptor for screen {name:?} is corrupt: {e}"))?;
    if disk.screen.name != name {
        return Err(format!("runtime descriptor for screen {name:?} names {:?} instead", disk.screen.name));
    }
    Ok(Some(disk))
}

pub(crate) fn inspect_screen_in(runtime_screens_dir: &Path, name: &str) -> InspectScreen {
    let disk = match read_screen_descriptor(runtime_screens_dir, name) {
        Ok(Some(disk)) => disk,
        Ok(None) => return InspectScreen::Stopped,
        Err(error) => return InspectScreen::Error(error),
    };
    match session_presence(runtime_screens_dir, disk.screen.pid, name, disk.start_ticks) {
        SessionPresence::Running => InspectScreen::Running(disk.screen),
        SessionPresence::Gone => InspectScreen::Stopped,
        SessionPresence::Unverified => InspectScreen::Error(format!("the session for screen {name:?} could not be verified")),
    }
}

pub(crate) struct RecorderBinding {
    runtime: PathBuf,
    disk: ScreenOnDisk,
    start_ticks: Option<u64>,
}

impl RecorderBinding {
    pub(crate) fn open(name: &str) -> Result<Self, String> {
        let runtime = dir();
        let disk = read_screen_descriptor(&runtime, name)?.ok_or_else(|| format!("there's no screen {name:?} (olo-screen list)"))?;
        let start_ticks = disk.start_ticks.or_else(|| proc_start_ticks(disk.screen.pid));
        Ok(Self { runtime, disk, start_ticks })
    }

    pub(crate) fn screen(&self) -> &Screen {
        &self.disk.screen
    }

    pub(crate) fn presence(&self) -> SessionPresence {
        let original = self.screen();
        let presence = || session_presence(&self.runtime, original.pid, &original.name, self.start_ticks);
        match read_screen_descriptor(&self.runtime, &original.name) {
            Ok(Some(current)) if current.screen.launch_identity() == original.launch_identity() && current.start_ticks == self.disk.start_ticks => presence(),
            Err(_) if presence() == SessionPresence::Gone => SessionPresence::Gone,
            Ok(_) => SessionPresence::Gone,
            Err(_) => SessionPresence::Unverified,
        }
    }
}

/// Look up a single running screen directly from its bounded `NAME.json`
/// descriptor (no full directory scan, no unbounded read).
pub fn get(name: &str) -> Result<Screen, String> {
    get_in(&dir(), name)
}

pub(crate) fn get_in(runtime_screens_dir: &Path, name: &str) -> Result<Screen, String> {
    match inspect_screen_in(runtime_screens_dir, name) {
        InspectScreen::Running(screen) => Ok(screen),
        InspectScreen::Stopped => Err(format!("there's no screen {name:?} (olo-screen list)")),
        InspectScreen::Error(e) => Err(e),
    }
}

/// The first of "agent", "agent-2", … that no running screen has: what
/// `olo-screen start` with no name starts (a stopped screen of that name
/// starts again, as it was: an agent gets its "agent" back).
pub fn free_name() -> String {
    let taken: Vec<String> = list().into_iter().map(|s| s.name).collect();
    first_free(&taken)
}

/// A name for a screen that is new: the first of "agent", "agent-2", …
/// that no screen there is has, running, stopped or archived, and that
/// nothing is kept under (Agent Screens' New Screen: with `free_name` it
/// started the stopped or archived "agent" again, its history and its
/// Chrome profile with it. Ben, 2026-11-17: "it seems to bring back an
/// old archived/deleted screen instead of creating an actual new
/// screen").
pub fn new_name() -> String {
    new_name_among(all().into_iter().map(|(n, _)| n).collect(), &state_screens_dir())
}

/// [`new_name`], with the screens there are and where screens keep
/// their things.
fn new_name_among(mut taken: Vec<String>, kept: &std::path::Path) -> String {
    // (A folder left with neither history nor settings in it: its
    // recordings or its browser's profile would be the new screen's.)
    if let Ok(kept) = std::fs::read_dir(kept) {
        taken.extend(kept.flatten().filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()));
    }
    first_free(&taken)
}

/// The first of "agent", "agent-2", … not among `taken`.
fn first_free(taken: &[String]) -> String {
    (1..).map(|n| if n == 1 { "agent".to_owned() } else { format!("agent-{n}") }).find(|n| !taken.contains(n)).unwrap_or_default()
}

/// What to start a screen with (kept beside its history: `kept`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Options {
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub sound: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options { width: 1440, height: 900, scale: 1.0, sound: false }
    }
}

/// What screen `name` was started with, if it ever was. Validates `name` and
/// reads only a bounded non-symlink regular file.
pub fn kept(name: &str) -> Option<Options> {
    let dir = crate::history::dir_checked(name).ok()?;
    read_bounded_regular(&dir.join("screen.json"), 16 * 1024).and_then(|b| serde_json::from_slice(&b).ok())
}

fn keep(name: &str, opts: &Options) {
    let Ok(dir) = crate::history::dir_checked(name) else { return };
    let path = dir.join("screen.json");
    if let Ok(json) = serde_json::to_vec_pretty(opts) {
        let _ = olo_protocol::updates::write_atomic(&path, &json);
    }
}

/// How a screen is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Running,
    Stopped,
    Archived,
}

/// Every screen there is (running, or stopped or archived with what it
/// kept), by name, and how it is.
pub fn all() -> Vec<(String, State)> {
    let running: Vec<String> = list().into_iter().map(|s| s.name).collect();
    let mut all: Vec<(String, State)> = running.iter().map(|n| (n.clone(), State::Running)).collect();
    for n in crate::history::names() {
        if !running.contains(&n) {
            let state = if crate::history::archived(&n) { State::Archived } else { State::Stopped };
            all.push((n, state));
        }
    }
    all.sort_by(|a, b| a.0.cmp(&b.0));
    all
}

/// Archive the stopped screen `name` (`on`), or take it out of the archive:
/// a screen that runs is refused (stop it first), under its own lock.
pub fn archive(name: &str, on: bool) -> Result<(), String> {
    let _life = lock_lifecycle_in(&dir(), name)?;
    // This screen alone, under its own lock, and what can't be read is
    // refused. (It had read every screen's descriptor to see whether this
    // one exists, a reading that tidies dead ones away: another screen's,
    // started again meanwhile, could lose its new descriptor to it; and a
    // descriptor that couldn't be read counted as "not running", so a live
    // screen could be archived. Astra's review of 2026-11-29, 4 and 6.)
    let running = match inspect_screen_in(&dir(), name) {
        InspectScreen::Running(_) => true,
        InspectScreen::Stopped => false,
        InspectScreen::Error(e) => return Err(e),
    };
    if !running && !crate::history::has(name) {
        return Err(format!("there's no screen {name:?} (olo-screen list)"));
    }
    if on && running {
        return Err(format!("screen {name} is running: stop it first (olo-screen stop {name})"));
    }
    crate::history::set_archived(name, on)
}

/// The lifecycle lock keeps another start from reusing the name during
/// deletion. Stop and Clear History keep the screen's shortcuts.
fn forget_commands(rt: &Path, name: &str) -> Result<(), String> {
    match std::fs::remove_file(rt.join(format!("{name}-settings.commands.json"))) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("couldn't remove command shortcuts for {name}: {e}")),
        _ => Ok(()),
    }
}

/// Stop the screen, erase its history, then move its remaining files to Trash.
pub fn delete(name: &str) -> Result<(), String> {
    let rt_dir = dir();
    let state_root = crate::history::root_dir();
    let _life = lock_lifecycle_in(&rt_dir, name)?;
    if !all().iter().any(|(n, _)| n == name) {
        return Err(format!("there's no screen {name:?} (olo-screen list)"));
    }
    let _control = match inspect_screen_in(&rt_dir, name) {
        InspectScreen::Running(screen) => {
            let control = try_acquire_control_in(&rt_dir, name)?;
            stop_resolved_screen_locked(&rt_dir, &screen, None)?;
            Some(control)
        }
        InspectScreen::Error(error) => return Err(error),
        InspectScreen::Stopped => None,
    };
    purge_stopped_history(&rt_dir, &state_root, name, None)?;
    forget_commands(&rt_dir, name)?;
    crate::history::trash_in(&state_root, name)?;
    let _ = std::fs::remove_file(rt_dir.join(format!("{name}.owner.json")));
    Ok(())
}

/// Strict sequential parser for `--expected-started SECONDS`,
/// `--expected-last-used MILLIS`, and (when `allow_clear` is true) `--clear`
/// flags (Final pass B.3 / Astra #2–#4).
///
/// Rejects malformed `--expected-*=VAL` forms, duplicate flags, missing or
/// non-numeric values, and any unknown flag or extra positional word so a
/// malformed guard can NEVER fall back to ordinary unguarded destructive verbs.
pub fn parse_expected_flags_strict(flags: &[String], allow_clear: bool) -> Result<(bool, Option<u64>, Option<u64>), String> {
    let mut saw_clear = false;
    let mut expected_started: Option<u64> = None;
    let mut expected_last_used: Option<u64> = None;
    let mut i = 0usize;
    while i < flags.len() {
        match flags[i].as_str() {
            "--clear" if allow_clear => {
                if saw_clear {
                    return Err("duplicate --clear".into());
                }
                saw_clear = true;
                i += 1;
            }
            "--expected-started" => {
                if expected_started.is_some() {
                    return Err("duplicate --expected-started".into());
                }
                let val = flags.get(i + 1).ok_or("--expected-started requires an integer")?;
                let n = val.parse::<u64>().map_err(|_| format!("--expected-started must be a non-negative integer (got {val:?})"))?;
                expected_started = Some(n);
                i += 2;
            }
            "--expected-last-used" => {
                if expected_last_used.is_some() {
                    return Err("duplicate --expected-last-used".into());
                }
                let val = flags.get(i + 1).ok_or("--expected-last-used requires an integer")?;
                let n = val.parse::<u64>().map_err(|_| format!("--expected-last-used must be a non-negative integer (got {val:?})"))?;
                expected_last_used = Some(n);
                i += 2;
            }
            other => return Err(format!("unexpected argument {other:?}")),
        }
    }
    Ok((saw_clear, expected_started, expected_last_used))
}

fn check_expected_last_used(state_root: &Path, name: &str, expected_last_used: Option<u64>) -> Result<(), String> {
    let Some(expected) = expected_last_used else { return Ok(()) };
    // Final pass B.3 (#2–#3): unreadable/corrupt actions.jsonl returns Err,
    // NEVER treated as empty `Ok(None)`.
    let actual = crate::history::last_used_fast_checked_in(state_root, name)?;
    if expected == 0 {
        if actual.is_some() {
            return Err(format!("{name} has newer activity since you asked"));
        }
    } else if actual.is_some_and(|lu| lu > expected) {
        return Err(format!("{name} has newer activity since you asked"));
    } else if actual != Some(expected) {
        return Err(format!("{name}'s activity changed since you asked"));
    }
    Ok(())
}

/// Delete screen `name` ONLY if it is currently stopped (refusing if a new
/// session started while the confirmation dialog was open).
pub fn delete_if_stopped(name: &str) -> Result<(), String> {
    delete_if_stopped_expected_in(&dir(), &crate::history::root_dir(), name, None, None)
}

/// Delete screen `name` ONLY if it is currently stopped and matches
/// `expected_started` / `expected_last_used` (`Some(0)` = observed empty),
/// verified atomically under `NAME.lifecycle.lock`.
pub fn delete_if_stopped_expected(name: &str, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
    delete_if_stopped_expected_in(&dir(), &crate::history::root_dir(), name, expected_started, expected_last_used)
}

#[cfg(test)]
pub(crate) fn delete_if_stopped_in(rt_dir: &Path, state_root: &Path, name: &str) -> Result<(), String> {
    delete_if_stopped_expected_in(rt_dir, state_root, name, None, None)
}

pub(crate) fn delete_if_stopped_expected_in(rt_dir: &Path, state_root: &Path, name: &str, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
    let _life = lock_lifecycle_in(rt_dir, name)?;
    match inspect_screen_in(rt_dir, name) {
        InspectScreen::Running(_) => return Err(format!("{name} was started again since you asked")),
        InspectScreen::Error(e) => return Err(e),
        InspectScreen::Stopped => {}
    }
    if let Some(exp_s) = expected_started
        && exp_s > 0
    {
        return Err(format!("{name} was started again since you asked"));
    }
    check_expected_last_used(state_root, name, expected_last_used)?;
    if !crate::history::has_screen_marker_in(state_root, name)? {
        return Err(format!("there's no screen {name:?} (olo-screen list)"));
    }
    purge_stopped_history(rt_dir, state_root, name, expected_last_used)?;
    forget_commands(rt_dir, name)?;
    crate::history::trash_in(state_root, name)?;
    let _ = std::fs::remove_file(rt_dir.join(format!("{name}.owner.json")));
    Ok(())
}

/// Clear screen `name`'s history ONLY if it is currently stopped (refusing if
/// the screen started while the confirmation dialog was open).
pub fn clear_history_if_stopped(name: &str) -> Result<(), String> {
    clear_history_if_stopped_expected_in(&dir(), &crate::history::root_dir(), name, None, None)
}

/// Clear screen `name`'s history ONLY if it is currently stopped and matches
/// `expected_started` / `expected_last_used` (`Some(0)` = observed empty),
/// verified atomically under `NAME.lifecycle.lock`.
pub fn clear_history_if_stopped_expected(name: &str, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
    clear_history_if_stopped_expected_in(&dir(), &crate::history::root_dir(), name, expected_started, expected_last_used)
}

#[cfg(test)]
pub(crate) fn clear_history_if_stopped_in(rt_dir: &Path, state_root: &Path, name: &str) -> Result<(), String> {
    clear_history_if_stopped_expected_in(rt_dir, state_root, name, None, None)
}

pub(crate) fn clear_history_if_stopped_expected_in(rt_dir: &Path, state_root: &Path, name: &str, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
    let _life = lock_lifecycle_in(rt_dir, name)?;
    match inspect_screen_in(rt_dir, name) {
        InspectScreen::Running(screen) if expected_started.is_none() || (expected_started != Some(0) && expected_started == Some(screen.started)) => {
            return Err(olo_screen_codec::history_files::STOP_TO_CLEAR.into());
        }
        InspectScreen::Running(_) => return Err(format!("{name} was started again since you asked")),
        InspectScreen::Error(e) => return Err(e),
        InspectScreen::Stopped => {}
    }
    if let Some(exp_s) = expected_started
        && exp_s > 0
    {
        return Err(format!("{name} was started again since you asked"));
    }
    purge_stopped_history(rt_dir, state_root, name, expected_last_used)
}

fn purge_stopped_history(rt_dir: &Path, state_root: &Path, name: &str, expected_last_used: Option<u64>) -> Result<(), String> {
    use olo_screen_codec::history_files::{self, ClearError};
    use std::os::{fd::AsFd as _, unix::fs::OpenOptionsExt as _};
    let runtime =
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(rt_dir).map_err(|e| format!("couldn't open screen runtime folder: {e}"))?;
    let clean_runtime = || history_files::clear_runtime(runtime.as_fd(), name);
    let Some(screen) = crate::history::open_screen_dir_if_present(state_root, name)? else {
        check_expected_last_used(state_root, name, expected_last_used)?;
        return clean_runtime().map_err(|e| format!("couldn't clear {name}'s runtime pictures: {e}"));
    };
    let _recorder = history_files::lock_recorder(screen.as_fd())
        .map_err(|e| if e.kind() == std::io::ErrorKind::WouldBlock { "The screen's recorder is still stopping. Try again.".to_owned() } else { format!("couldn't lock {name}'s recorder: {e}") })?;
    let stamp = history_files::action_stamp(screen.as_fd()).map_err(|e| format!("couldn't check {name}'s activity: {e}"))?;
    check_expected_last_used(state_root, name, expected_last_used)?;
    history_files::clear(screen.as_fd(), stamp, || {}, clean_runtime).map_err(|e| match e {
        ClearError::NewerActivity => format!("{name} has newer activity since you asked"),
        ClearError::Files(e) => format!("couldn't clear {name}'s history: {e}"),
    })
}

/// Hold the lifecycle lock while a CLI command saves a picture that Clear
/// History owns. A live capture also checks that its session still owns the name.
pub fn with_history_picture<T>(name: &str, live: Option<&Screen>, save: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let rt = dir();
    let _life = lock_lifecycle_in(&rt, name)?;
    if let Some(live) = live
        && !matches!(inspect_screen_in(&rt, name), InspectScreen::Running(ref screen) if screen.pid == live.pid && screen.started == live.started)
    {
        return Err(format!("screen {name} ended or started again before the picture was saved"));
    }
    save()
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))).unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("olo").join("app_server.json")
}

const SETTINGS_LIMIT: usize = 1024 * 1024;
const STARTUP_LOG_LIMIT: u64 = 256 * 1024;

fn read_personal_settings() -> Option<Settings> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(config_path()).ok()?;
    serde_json::from_slice(&read_bounded_file(file, SETTINGS_LIMIT)?).ok()
}

fn settings_path(dir: &Path, name: &str) -> PathBuf {
    // Keep the stem used by app_server's command shortcuts.
    dir.join(format!("{name}-settings.conf"))
}

fn remove_legacy_settings(dir: &Path, owner: &str) -> bool {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let path = dir.join(format!("{owner}-settings.json"));
    let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&path) else { return false };
    let Ok(metadata) = file.metadata() else { return false };
    let Some(serde_json::Value::Object(data)) = read_bounded_file(file, SETTINGS_LIMIT).and_then(|bytes| serde_json::from_slice(&bytes).ok()) else { return false };
    let descriptor = ["name", "pid", "wayland_display", "olo_socket", "tabula_socket"].into_iter().any(|key| data.contains_key(key));
    let settings = ["display", "appearance", "power", "keyboard", "workspace_count"].into_iter().any(|key| data.contains_key(key));
    !descriptor && settings && std::fs::symlink_metadata(&path).is_ok_and(|m| (m.dev(), m.ino()) == (metadata.dev(), metadata.ino())) && std::fs::remove_file(path).is_ok()
}

/// The caller owns the screen's lifecycle lock.
fn clear_legacy_settings(dir: &Path, owner: &str) {
    let Ok(_other) = lock_settings_descriptor(dir, owner) else { return };
    if check_legacy_settings_owner(dir, owner).is_ok() {
        remove_legacy_settings(dir, owner);
    }
}

fn lock_settings_descriptor(dir: &Path, owner: &str) -> Result<Option<std::fs::File>, String> {
    let adjacent = format!("{owner}-settings");
    valid_name(&adjacent).then(|| try_lock_lifecycle_in(dir, &adjacent)).transpose()
}

/// A session can write its settings before its descriptor exists. Check the
/// processes while both screen names are locked, including for a missing file.
fn check_legacy_settings_owner(dir: &Path, owner: &str) -> Result<(), String> {
    let unverifiable = || format!("couldn't verify the settings owner for screen {owner:?}");
    let parent = dir.canonicalize().map_err(|_| unverifiable())?;
    let file = parent.join(format!("{owner}-settings.json"));
    let busy = || format!("screen {owner:?} still uses settings at {}", file.display());
    let known = read_screen_descriptor(dir, owner).ok().flatten();
    let claims = |pid, ticks| legacy_settings_claim(owner, &file, pid, ticks).map_err(|_| unverifiable());
    if let Some(known) = known
        && claims(known.screen.pid, known.start_ticks)?
    {
        return Err(busy());
    }

    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    for entry in std::fs::read_dir("/proc").map_err(|_| unverifiable())? {
        let entry = entry.map_err(|_| unverifiable())?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        let have_comm = match read_process_field(pid, "comm") {
            Ok(comm) if matches!(comm.strip_suffix(b"\n").unwrap_or(&comm), b"olo-session" | b"tabula-session") => true,
            Ok(_) => continue,
            Err(_) if process_exited(pid) => continue,
            Err(_) => false,
        };
        let status = match read_process_field(pid, "status") {
            Ok(status) => status,
            Err(_) if process_exited(pid) => continue,
            Err(_) => return Err(unverifiable()),
        };
        let status = String::from_utf8_lossy(&status);
        let effective_uid = status.lines().find_map(|line| line.strip_prefix("Uid:")).and_then(|uids| uids.split_ascii_whitespace().nth(1)).and_then(|uid| uid.parse::<u32>().ok());
        match effective_uid {
            Some(candidate) if candidate == uid => {}
            Some(_) => continue,
            None if process_exited(pid) => continue,
            None => return Err(unverifiable()),
        }
        if !have_comm {
            match status.lines().find_map(|line| line.strip_prefix("Name:").map(str::trim)) {
                Some("olo-session" | "tabula-session") => {}
                Some(_) => continue,
                None if process_exited(pid) => continue,
                None => return Err(unverifiable()),
            }
        }
        if claims(pid, None)? {
            return Err(busy());
        }
    }
    Ok(())
}

fn legacy_settings_claim(owner: &str, file: &Path, pid: i32, ticks: Option<u64>) -> std::io::Result<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    if pid <= 0 {
        return Ok(false);
    }
    let process = match read_session_process(pid, ticks) {
        Ok(Some(process)) => process,
        Ok(None) => return Ok(false),
        Err(_) if process_exited(pid) => return Ok(false),
        Err(error) => return Err(error),
    };
    if !process.environ_complete {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    if !is_session_of(&process.cmdline, &process.environ, owner) {
        return Ok(false);
    }
    let Some(raw) = olo_rex_link::screen_session_settings(&process.cmdline, &process.environ) else { return Ok(false) };
    let path = Path::new(std::ffi::OsStr::from_bytes(raw));
    if path.file_name() != file.file_name() {
        return Ok(false);
    }
    let normalized = if path.is_absolute() { path.to_owned() } else { std::fs::read_link(format!("/proc/{pid}/cwd"))?.join(path) };
    let settings_parent = normalized.parent().ok_or(std::io::ErrorKind::InvalidInput)?.canonicalize()?;
    Ok(Some(settings_parent.as_path()) == file.parent())
}

fn open_startup_log(path: &Path) -> std::io::Result<std::fs::File> {
    tempfile::NamedTempFile::new_in(path.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?.persist(path).map_err(|error| error.error)
}

fn read_startup_log(file: &std::fs::File) -> Option<String> {
    use std::os::unix::fs::FileExt as _;
    let mut bytes = vec![0; file.metadata().ok()?.len().min(STARTUP_LOG_LIMIT) as usize];
    file.read_exact_at(&mut bytes, 0).ok()?;
    let complete = bytes.iter().rposition(|byte| *byte == b'\n')?;
    Some(String::from_utf8_lossy(&bytes[..=complete]).into_owned())
}

/// The person's settings, made right for a screen nobody sits at: its
/// own scale, one display, and nothing that locks, blanks or sleeps. Its
/// keyboard is a US one whatever the person's is: what types into it
/// (`parse_chord`, `type_text`, the pane's keys) finds each character
/// where a US keyboard has it, and typed another on a German or Dvorak
/// one.
pub fn screen_settings(person: Option<Settings>, scale: f64) -> Settings {
    let mut s = person.unwrap_or_default();
    s.display = olo_protocol::DisplaySettings { scale, ..Default::default() };
    let us = olo_protocol::KeyboardSettings::default();
    (s.keyboard.layout, s.keyboard.variant, s.keyboard.options, s.keyboard.layout_from_computer) = (us.layout, us.variant, us.options, None);
    // (The person's command shortcuts aren't the screen's.)
    s.keyboard.command_keys.clear();
    s.power.set_idle_minutes(false, false, 0);
    s.power.set_idle_minutes(false, true, 0);
    s.power.set_idle_minutes(true, false, 0);
    s.power.set_idle_minutes(true, true, 0);
    s.power.lock_on_display_off = false;
    s.screen_saver.enabled = false;
    s.screen_saver.lock = false;
    s
}

/// Start a screen called `name`, and wait until it answers.
pub fn start(name: &str, opts: &Options) -> Result<Screen, String> {
    if !valid_name(name) {
        return Err(format!("{name:?} can't name a screen (letters, digits, - and _)"));
    }
    if !(320..=7680).contains(&opts.width) || !(240..=4320).contains(&opts.height) {
        return Err(format!("{}x{} isn't a size a screen can have", opts.width, opts.height));
    }
    if !(1.0..=3.0).contains(&opts.scale) {
        return Err(format!("{} isn't a scale a screen can have (1 to 3)", opts.scale));
    }
    let dir = dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _life = lock_lifecycle_in(&dir, name)?;
    let descriptor_error = match inspect_screen_in(&dir, name) {
        InspectScreen::Running(_) => return Err(format!("there's already a screen {name:?}")),
        InspectScreen::Error(error) => Some(error),
        InspectScreen::Stopped => None,
    };
    let legacy_owner = name.strip_suffix("-settings").filter(|owner| valid_name(owner));
    let _owner_lock = legacy_owner.map(|owner| try_lock_lifecycle_in(&dir, owner)).transpose()?;
    let _settings_lock = lock_settings_descriptor(&dir, name)?;
    check_legacy_settings_owner(&dir, name)?;
    if let Some(owner) = legacy_owner {
        check_legacy_settings_owner(&dir, owner)?;
    }
    if let Some(error) = descriptor_error
        && !legacy_owner.is_some_and(|owner| remove_legacy_settings(&dir, owner))
    {
        return Err(error);
    }
    end_strays(&dir, name)?;
    sweep_recorder_frames(&dir, name);
    // An older session could leave a command file after deleting a screen.
    if !crate::history::has_screen_marker_in(&crate::history::root_dir(), name)? {
        forget_commands(&dir, name)?;
    }
    remove_legacy_settings(&dir, name);
    let _ = olo_protocol::updates::write_atomic(&dir.join("no-sound"), &[]);
    let settings_path = settings_path(&dir, name);
    let settings = serde_json::to_vec_pretty(&screen_settings(read_personal_settings(), opts.scale)).map_err(|e| e.to_string())?;
    olo_protocol::updates::write_atomic(&settings_path, &settings).map_err(|e| e.to_string())?;

    #[cfg(not(test))]
    let session = olo_xdg::find_program("olo-session");
    #[cfg(test)]
    let session = tests::start_fixture_program().or_else(|| olo_xdg::find_program("olo-session"));
    let session = session.ok_or("olo-session isn't installed")?;
    let log_path = logs_dir(&dir).join(format!("{name}.log"));
    let log = open_startup_log(&log_path).map_err(|e| e.to_string())?;
    // Pixels, as the backend takes them.
    let (pw, ph) = ((opts.width as f64 * opts.scale).round() as i32, (opts.height as f64 * opts.scale).round() as i32);
    // Use the desktop's accessibility bus when there is one. On a
    // headless host, publish AT-SPI on the screen's own session bus.
    let bus = format!("unix:path={}", dir.join(format!("{name}.bus")).display());
    let desktop_a11y = person_a11y_bus();
    let mut cmd = Command::new(session);
    cmd.arg("--headless")
        .arg(format!("{pw}x{ph}"))
        .arg("--own-bus")
        .arg(&bus)
        .env("OLO_A11Y_BUS", desktop_a11y.as_deref().unwrap_or(&bus))
        .env("OLO_APP_SERVER_SETTINGS", &settings_path)
        .env("OLO_SCREEN", name)
        .env("CHROME_CONFIG_HOME", chrome_home(name))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("OLO_SOCKET")
        .env_remove("OLO_SESSION")
        .env_remove("OLO_SESSION_PID")
        .env_remove("OLO_REAL_SESSION")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log.try_clone().map_err(|e| e.to_string())?);
    if !opts.sound {
        cmd.env("PULSE_SERVER", format!("unix:{}", dir.join("no-sound").display()));
    }
    // Where this program was given no runtime folder (a service's child, an account
    // nobody is signed in to: an Agent Armada host's daemon), the session has the one
    // this program keeps its screens in. Without any, its compositor's socket is where
    // none of its programs look: every program of every screen on such a host ended
    // with "no compositor to connect to", on a screen that ran (2026-12-04).
    if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|v| v.is_empty()) {
        cmd.env("XDG_RUNTIME_DIR", runtime_dir());
    }
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    let mut launch_token = [0; 16];
    getrandom::fill(&mut launch_token).map_err(|e| format!("the screen couldn't be started: {e}"))?;
    let child = StartingSession::spawn(cmd).map_err(|e| format!("the screen couldn't be started: {e}"))?;
    let pid = child.pid();
    #[cfg(test)]
    tests::remember_start_child(pid);

    // The session names its sockets on its first line, then app_server
    // answers on the IPC socket once it is up.
    let until = Instant::now() + Duration::from_secs(20);
    #[cfg(test)]
    let until = tests::start_fixture_deadline(until);
    let (display, socket) = loop {
        let text = read_startup_log(&log).unwrap_or_default();
        if let Some(found) = text.lines().find_map(sockets) {
            break found;
        }
        if Instant::now() >= until || child.exited() {
            return Err(format!("the screen didn't start; see {}", log_path.display()));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Advertise the private address only when the session starts its bus.
    let bus = (!read_startup_log(&log).unwrap_or_default().contains("shares the person's")).then_some(bus);
    let a11y = screen_accessibility_bus(desktop_a11y, bus.as_deref());
    let screen = Screen {
        name: name.to_owned(),
        wayland_display: display,
        olo_socket: socket,
        pid,
        width: opts.width,
        height: opts.height,
        scale: opts.scale,
        sound: opts.sound,
        started: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        launch_token: Some(launch_token),
        bus,
        a11y,
    };
    loop {
        let rem = until.saturating_duration_since(Instant::now());
        if rem.is_zero() || child.exited() {
            return Err(format!("the screen started but its app_server doesn't answer; see {}", log_path.display()));
        }
        if matches!(screen.request_timeout(&Request::Ping, rem.min(Duration::from_secs(2))), Ok(Reply::Pong { .. })) {
            break;
        }
        if Instant::now() >= until {
            return Err(format!("the screen started but its app_server doesn't answer; see {}", log_path.display()));
        }
        std::thread::sleep(Duration::from_millis(100).min(until.saturating_duration_since(Instant::now())));
    }
    fastest(&screen, until.saturating_duration_since(Instant::now()).min(Duration::from_secs(2)));
    if child.exited() {
        return Err("the screen session ended during startup".into());
    }
    publish_started_screen_in(&dir, &screen)?;
    if let Err(e) = child.keep() {
        let _ = std::fs::remove_file(dir.join(format!("{name}.json")));
        return Err(e);
    }
    // Keep the restart options and clear the archive marker after startup succeeds.
    keep(name, opts);
    let _ = crate::history::set_archived(name, false);
    start_recorder(&screen, true);
    Ok(screen)
}

/// Until publication, startup owns the child and must clean it up on error.
struct StartingSession {
    child: Option<Child>,
    pidfd: PidfdOpen,
    reaper: std::sync::mpsc::Sender<Child>,
}

impl StartingSession {
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        let (reaper, wait) = std::sync::mpsc::channel::<Child>();
        std::thread::Builder::new().name("screen-reaper".into()).spawn(move || {
            if let Ok(mut child) = wait.recv() {
                let _ = child.wait();
            }
        })?;
        let child = command.spawn()?;
        let pidfd = open_pidfd(child.id() as i32);
        Ok(Self { child: Some(child), pidfd, reaper })
    }

    fn pid(&self) -> i32 {
        self.child.as_ref().unwrap().id() as i32
    }

    fn exited(&self) -> bool {
        match &self.pidfd {
            PidfdOpen::Opened(fd) => pidfd_is_exited(fd),
            PidfdOpen::Exited => true,
            PidfdOpen::Unavailable => {
                // Observe the exit without reaping the child. Cleanup still
                // needs its process group if the leader has already exited.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let rc = unsafe { libc::waitid(libc::P_PID, self.pid() as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
                rc == 0 && unsafe { info.si_pid() } != 0
            }
        }
    }

    fn keep(mut self) -> Result<(), String> {
        if self.exited() {
            return Err("the screen session ended during startup".into());
        }
        if let Err(e) = self.reaper.send(self.child.take().unwrap()) {
            self.child = Some(e.0);
            return Err("the screen reaper ended during startup".into());
        }
        Ok(())
    }
}

impl Drop for StartingSession {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let grace = Duration::from_millis(500);
        if let PidfdOpen::Opened(fd) = &self.pidfd {
            let _ = signal_and_wait_pidfd(fd, libc::SIGTERM, grace);
        }
        if !matches!(self.pidfd, PidfdOpen::Exited) {
            // The group was created in spawn and its leader is still ours
            // to reap, so the group ID cannot have been reused.
            let group = -(child.id() as i32);
            if unsafe { libc::kill(group, libc::SIGKILL) } != 0 {
                let _ = child.kill();
            }
        }
        if let PidfdOpen::Opened(fd) = &self.pidfd {
            let _ = signal_and_wait_pidfd(fd, libc::SIGKILL, grace);
        }
        // A child still exiting must not hold the lifecycle lock.
        let _ = self.reaper.send(child);
    }
}

fn screen_accessibility_bus(desktop: Option<String>, private: Option<&str>) -> Option<String> {
    desktop.or_else(|| private.map(str::to_owned))
}

#[test]
fn a_screen_reports_its_private_accessibility_bus_only_if_it_started() {
    let desktop = "unix:path=/desktop/accessibility";
    let private = "unix:path=/screen/bus";
    assert_eq!(screen_accessibility_bus(Some(desktop.into()), Some(private)).as_deref(), Some(desktop));
    assert_eq!(screen_accessibility_bus(Some(desktop.into()), None).as_deref(), Some(desktop));
    assert_eq!(screen_accessibility_bus(None, Some(private)).as_deref(), Some(private));
    assert_eq!(screen_accessibility_bus(None, None), None);
}

/// Remove any leftover runtime owner file for `screen.name` from an earlier
/// stopped/crashed session before atomically publishing `{name}.json` under
/// `NAME.lifecycle.lock` (`agyrev-da27b4f6e1` Finding #3).
fn publish_started_screen_in(rt_dir: &Path, screen: &Screen) -> Result<(), String> {
    let _ = std::fs::remove_file(rt_dir.join(format!("{}.owner.json", screen.name)));
    let target = rt_dir.join(format!("{}.json", screen.name));
    let on_disk = ScreenOnDisk { screen: screen.clone(), start_ticks: proc_start_ticks(screen.pid) };
    olo_protocol::updates::write_atomic(&target, &serde_json::to_vec_pretty(&on_disk).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

fn is_executable_file(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(m) = std::fs::metadata(path) else { return false };
    if !m.is_file() {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // `access(X_OK)` checks whether *this account* can actually execute the
    // file (rejecting foreign owner-only executables and `noexec` mounts).
    // SAFETY: `cpath` is a valid NUL-terminated path.
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

fn resolve_recorder_candidates_from(current_exe: Option<&Path>, path_env: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_unique = |cand: PathBuf| {
        if is_executable_file(&cand) && !out.contains(&cand) {
            out.push(cand);
        }
    };
    if let Some(exe) = current_exe {
        // (This program's own file may have been replaced since it started.)
        let exe = PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
        if exe.file_name().and_then(|n| n.to_str()) == Some("olo-screen") {
            push_unique(exe.clone());
        }
        push_unique(exe.with_file_name("olo-screen"));
    }
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            push_unique(dir.join("olo-screen"));
        }
    }
    if let Some(found) = olo_xdg::find_program("olo-screen") {
        push_unique(found);
    }
    out
}

/// Resolve all executable `olo-screen` candidates in priority order so a
/// failing candidate (e.g. `EACCES` or `noexec`) falls through to the next.
fn resolve_recorder_candidates() -> Vec<PathBuf> {
    let cur = std::env::current_exe().ok();
    let path_env = std::env::var_os("PATH");
    resolve_recorder_candidates_from(cur.as_deref(), path_env.as_deref())
}

fn spawn_recorder_from_candidates(candidates: &[PathBuf], name: &str, launch: LaunchIdentity, wait: bool, log: Option<&std::fs::File>) -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;
    if candidates.is_empty() {
        return Err("olo-screen wasn't found".into());
    }
    let launch_json = serde_json::to_string(&launch).map_err(|error| error.to_string())?;
    let mut last_err = String::new();
    for exe in candidates {
        let mut rec = Command::new(exe);
        rec.args(["record", name])
            .process_group(launch.pid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env(crate::record::LAUNCH_ENV, &launch_json)
            .env_remove(crate::record::WAIT_ENV);
        if wait {
            rec.env(crate::record::WAIT_ENV, "1");
        }
        if let Some(log) = log {
            if let Ok(stdout) = log.try_clone() {
                rec.stdout(stdout);
            }
            if let Ok(stderr) = log.try_clone() {
                rec.stderr(stderr);
            }
        }
        match rec.spawn() {
            Ok(child) => {
                olo_xdg::reap_child(child);
                return Ok(());
            }
            Err(e) => {
                last_err = format!("{}: {e}", exe.display());
            }
        }
    }
    Err(last_err)
}

/// Start what keeps screen `name`'s frames beside its history (`record`)
/// for as long as it runs: in the screen's process group (its session's
/// pid), so it ends with it.
fn start_recorder(screen: &Screen, wait: bool) {
    #[cfg(test)]
    if tests::start_fixture_program().is_some() {
        return;
    }
    let name = &screen.name;
    let candidates = resolve_recorder_candidates();
    let log = open_screen_log(&dir(), &["recorders"], &format!("{name}.log"), true).ok();
    if let Err(e) = spawn_recorder_from_candidates(&candidates, name, screen.launch_identity(), wait, log.as_ref()) {
        tracing::warn!("screen {name}'s frames won't be kept: {e}");
    }
}

/// The file a screen's recorder holds locked for as long as it runs
/// (`flock`: let go by the kernel however it ends), so anyone can tell
/// whether its frames are being kept.
pub fn recorder_lock(name: &str) -> PathBuf {
    crate::history::dir(name).join("recorder.lock")
}

/// The lock on screen `name`'s recorder, if nobody has it: the recorder
/// takes it for its life (and is the only one); anyone else lets it go
/// at once, having learnt that none runs.
pub fn take_recorder_lock(name: &str) -> Option<std::os::fd::OwnedFd> {
    lock_recorder_if_present(&crate::history::root_dir(), name).ok().flatten()
}

fn lock_recorder_if_present(root: &Path, name: &str) -> Result<Option<std::os::fd::OwnedFd>, String> {
    match recorder_lock_status_in(root, name)? {
        RecorderLock::Acquired(fd) => Ok(Some(fd)),
        RecorderLock::Absent => Ok(None),
        RecorderLock::Busy => Err("the screen's recorder is still running".into()),
    }
}

pub(crate) enum RecorderLock {
    Acquired(std::os::fd::OwnedFd),
    Absent,
    Busy,
}

pub(crate) fn recorder_lock_status(name: &str) -> Result<RecorderLock, String> {
    recorder_lock_status_in(&crate::history::root_dir(), name)
}

fn recorder_lock_status_in(root: &Path, name: &str) -> Result<RecorderLock, String> {
    use std::os::fd::AsFd as _;
    let Some(screen) = crate::history::open_screen_dir_if_present(root, name)? else {
        return Ok(RecorderLock::Absent);
    };
    match olo_screen_codec::history_files::lock_recorder(screen.as_fd()) {
        Ok(fd) => Ok(RecorderLock::Acquired(fd)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(RecorderLock::Busy),
        Err(error) => Err(error.to_string()),
    }
}

/// A running screen with no recorder gets one (as an agent acts on it:
/// nothing looks otherwise). A recorder can end while its screen goes
/// on: stopped by hand, failed, or stopped as "still the old version"
/// by an upgrade from before it knew how to become the new one, which
/// left five running screens with no frames kept (2026-11-18).
pub fn ensure_recorder(name: &str) {
    let Ok(screen) = get(name) else { return };
    if !screen.alive() {
        return;
    }
    if let Some(lock) = take_recorder_lock(name) {
        drop(lock);
        tracing::info!("screen {name} had no recorder: starting one");
        start_recorder(&screen, false);
    }
}

/// The person's accessibility bus (at-spi's), asked of their session bus
/// (starting it if need be), for a screen's programs to use: where
/// `olo-screen tree` reads GTK and Qt programs.
fn person_a11y_bus() -> Option<String> {
    // (A bus that leaves a call to a name nobody has unanswered must not
    // hold the screen up.)
    let conn = zbus::blocking::connection::Builder::session().ok()?.method_timeout(Duration::from_secs(2)).build().ok()?;
    let reply = conn.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &()).ok()?;
    reply.body().deserialize::<String>().ok().filter(|a| !a.is_empty())
}

/// "session: WAYLAND_DISPLAY=wayland-4 OLO_SOCKET=/run/…" → its parts.
fn sockets(line: &str) -> Option<(String, PathBuf)> {
    let rest = line.strip_prefix("session: WAYLAND_DISPLAY=")?;
    let (display, socket) = rest.split_once(" OLO_SOCKET=")?;
    Some((display.to_owned(), PathBuf::from(socket.trim())))
}

/// The screen at the fastest refresh its size has (120 Hz): watched live
/// (`olo_capture::live`), it moves as smoothly as the person's own
/// screen. At rest it draws nothing either way; busy, it costs about the
/// same (a window dragged for five seconds: 4.2% of a core at 60 Hz,
/// 4.4% at 120).
fn fastest(screen: &Screen, limit: Duration) {
    let deadline = Instant::now() + limit;
    let rem = || deadline.saturating_duration_since(Instant::now());
    let left = rem();
    if left.is_zero() {
        return;
    }
    let Ok(Reply::Outputs { outputs }) = screen.request_timeout(&Request::Outputs, left) else { return };
    for o in outputs {
        let Some(now) = o.current_mode else { continue };
        let best = o.modes.iter().filter(|m| (m.width, m.height) == (now.width, now.height)).max_by_key(|m| m.refresh);
        if let Some(best) = best.filter(|b| b.refresh > now.refresh) {
            let left = rem();
            if left.is_zero() {
                break;
            }
            let config = olo_protocol::OutputConfig { mode: Some(best.clone()), ..Default::default() };
            if let Err(e) = screen.request_timeout(&Request::ConfigureOutput { name: o.name.clone(), config }, left) {
                tracing::warn!("screen {}: its display stays at {} Hz: {e}", screen.name, now.refresh / 1000);
            }
        }
    }
}

/// Where older recorders stored their temporary picture.
pub fn recorder_frame(name: &str) -> PathBuf {
    dir().join("views").join(format!("record-{name}.rgba"))
}

/// A file removed when this goes.
pub struct Removed(pub PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let mut part = self.0.clone().into_os_string();
        part.push(".part");
        let _ = std::fs::remove_file(part);
    }
}

/// Remove the recorders' frames of screens not running: a recorder ended
/// with its screen's process group leaves its frame behind, and the
/// runtime folder is memory (six stopped screens' frames were there,
/// 31 MB, 2026-11-18).
fn sweep_recorder_frames(rt_dir: &Path, held_name: &str) {
    use olo_screen_codec::history_files::{recorder_capture_screen, remove_recorder_capture};
    use std::os::fd::{AsFd as _, AsRawFd as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    let Ok(views) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(rt_dir.join("views")) else { return };
    let Ok(rd) = std::fs::read_dir(format!("/proc/self/fd/{}", views.as_raw_fd())) else { return };
    let history = crate::history::root_dir();
    let mut captures = std::collections::BTreeMap::<String, Vec<_>>::new();
    for entry in rd.flatten() {
        let file = entry.file_name();
        if let Some(name) = recorder_capture_screen(&file) {
            captures.entry(name.to_owned()).or_default().push(file);
        }
    }
    for (name, files) in captures {
        if !matches!(inspect_screen_in(rt_dir, &name), InspectScreen::Stopped) {
            continue;
        }
        let _lifecycle = if name == held_name {
            None
        } else {
            let Ok(lock) = try_lock_lifecycle_in(rt_dir, &name) else { continue };
            Some(lock)
        };
        let Ok(_recorder) = lock_recorder_if_present(&history, &name) else { continue };
        if matches!(inspect_screen_in(rt_dir, &name), InspectScreen::Stopped) {
            for file in files {
                let _ = remove_recorder_capture(views.as_fd(), &file);
            }
        }
    }
}

/// Remove `NAME.control` ONLY if nobody currently holds the exclusive lock on
/// `NAME.control.lock` and `NAME.control` (never unlinking a live controller's
/// replacement marker).
fn remove_unlocked_control_marker(rt_dir: &Path, name: &str) {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let Ok(stable) = open_stable_lock(&control_lock_file(rt_dir, name)) else { return };
    if unsafe { libc::flock(stable.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return;
    }
    let path = control_file(rt_dir, name);
    let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(&path) else {
        return;
    };
    let Ok(fm) = file.metadata() else { return };
    if !fm.file_type().is_file() {
        return;
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0
        && std::fs::symlink_metadata(&path).is_ok_and(|pm| pm.file_type().is_file() && pm.dev() == fm.dev() && pm.ino() == fm.ino())
    {
        let _ = std::fs::remove_file(&path);
    }
}

/// Outcome of opening a Linux pidfd for a session PID so `ESRCH` (already exited)
/// is distinguished from `EMFILE`/`ENOSYS` (`Unavailable`).
enum PidfdOpen {
    Opened(std::os::fd::OwnedFd),
    Exited,
    Unavailable,
}

/// Open a Linux pidfd pinning `pid` so subsequent signals reach ONLY that
/// exact process instance (never a recycled PID — Final pass B.5 / Agy-review R1 #5).
fn open_pidfd(pid: i32) -> PidfdOpen {
    use std::os::fd::FromRawFd as _;
    if pid <= 0 {
        return PidfdOpen::Exited;
    }
    // SAFETY: `SYS_pidfd_open` is a standard Linux syscall returning a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) as i32 };
    if fd >= 0 {
        // SAFETY: `fd >= 0` is a freshly opened pidfd.
        PidfdOpen::Opened(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        PidfdOpen::Exited
    } else {
        PidfdOpen::Unavailable
    }
}

/// Nonblocking check for whether the process pinned by `pidfd` has already exited.
fn pidfd_is_exited(pidfd: &std::os::fd::OwnedFd) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut pfd = libc::pollfd { fd: pidfd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: valid single pollfd pointer with zero timeout.
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 }
}

/// Signal the pinned process through its `pidfd` (`SYS_pidfd_send_signal`) and
/// wait up to `wait` via `poll` for it to exit. Returns `true` once exited.
fn signal_and_wait_pidfd(pidfd: &std::os::fd::OwnedFd, sig: i32, wait: Duration) -> bool {
    use std::os::fd::AsRawFd as _;
    if signal_pidfd(pidfd, sig, 0).is_err_and(|error| error.raw_os_error() == Some(libc::ESRCH)) {
        return true;
    }
    let deadline = Instant::now() + wait;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        let mut pfd = libc::pollfd { fd: pidfd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let ms = rem.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: valid single pollfd pointer.
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r > 0 {
            return true;
        }
        if r == 0 {
            return false;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

fn signal_pidfd(pidfd: &std::os::fd::OwnedFd, sig: i32, flags: u32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor and null siginfo pointer are valid for this syscall.
    let rc = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pidfd.as_raw_fd(), sig, std::ptr::null::<libc::siginfo_t>(), flags) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

fn process_group_and_ticks(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let group = stat_tail(&stat)?.split_ascii_whitespace().nth(2)?.parse().ok()?;
    Some((group, started_ticks(&stat)?))
}

fn kill_pinned_group(leader: &std::os::fd::OwnedFd, pgid: i32) {
    const SIGNAL_PROCESS_GROUP: u32 = 1 << 2;
    if signal_pidfd(leader, libc::SIGKILL, SIGNAL_PROCESS_GROUP).is_ok() {
        return;
    }
    // Older kernels can signal each pinned member. Hold the leader's identity
    // across discovery so the numeric group is never used as a signal target.
    let mut members = Vec::new();
    if !pidfd_is_exited(leader) && process_group_and_ticks(pgid).is_some_and(|(group, _)| group == pgid) {
        for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
            if pid == pgid {
                continue;
            }
            let Some((group, ticks)) = process_group_and_ticks(pid) else { continue };
            if group != pgid {
                continue;
            }
            if let PidfdOpen::Opened(fd) = open_pidfd(pid)
                && process_group_and_ticks(pid) == Some((group, ticks))
                && !pidfd_is_exited(leader)
            {
                members.push((pid, ticks, fd));
            }
        }
    }
    for (pid, ticks, member) in members {
        if process_group_and_ticks(pid) == Some((pgid, ticks)) {
            let _ = signal_pidfd(&member, libc::SIGKILL, 0);
        }
    }
    let _ = signal_pidfd(leader, libc::SIGKILL, 0);
}

fn sigkill_pinned_process_group(pidfd: &std::os::fd::OwnedFd, pgid: i32, wait: Duration) -> bool {
    if pidfd_is_exited(pidfd) {
        return true;
    }
    kill_pinned_group(pidfd, pgid);
    signal_and_wait_pidfd(pidfd, libc::SIGKILL, wait)
}

fn stop_locked(rt_dir: &Path, name: &str, expected_started: Option<u64>) -> Result<(), String> {
    let screen = get_in(rt_dir, name)?;
    stop_resolved_screen_locked(rt_dir, &screen, expected_started)
}

fn stop_resolved_screen_locked(rt_dir: &Path, screen: &Screen, expected_started: Option<u64>) -> Result<(), String> {
    let name = screen.name.as_str();
    if let Some(expected) = expected_started
        && screen.started != expected
    {
        return Err(format!("screen {name} was replaced by a newer session; refusing to stop it"));
    }
    let cleanup_files = || {
        let _ = std::fs::remove_file(rt_dir.join(format!("{name}.json")));
        let _ = std::fs::remove_file(settings_path(rt_dir, name));
        clear_legacy_settings(rt_dir, name);
        let _ = std::fs::remove_file(rt_dir.join(format!("{name}.owner.json")));
        remove_unlocked_control_marker(rt_dir, name);
        sweep_recorder_frames(rt_dir, name);
    };
    // Final pass B.5 / Agy-review R1 #5: pin the verified session via pidfd
    // BEFORE `send_home` waits on the compositor so a recycled PID can never
    // be signalled if the original session exits while `send_home` runs.
    let pinned = open_pidfd(screen.pid);
    match &pinned {
        PidfdOpen::Exited => {
            cleanup_files();
            return Ok(());
        }
        PidfdOpen::Unavailable => return Err(format!("the session for screen {name:?} could not be pinned")),
        PidfdOpen::Opened(_) => match screen.presence_in(rt_dir) {
            SessionPresence::Running => {}
            SessionPresence::Gone => {
                cleanup_files();
                return Ok(());
            }
            SessionPresence::Unverified => return Err(format!("the session for screen {name:?} could not be verified")),
        },
    }
    // The person's programs on it back to their display first (strictly bounded).
    crate::moving::send_home(screen);
    match &pinned {
        PidfdOpen::Opened(pidfd) => {
            if !signal_and_wait_pidfd(pidfd, libc::SIGTERM, Duration::from_secs(5)) {
                tracing::warn!(pid = screen.pid, "a screen's session didn't end when asked; ending pinned session group");
                let _ = sigkill_pinned_process_group(pidfd, screen.pid, Duration::from_secs(2));
            }
        }
        PidfdOpen::Unavailable | PidfdOpen::Exited => unreachable!(),
    }
    end_strays(rt_dir, name)?;
    // Programs `run` started are in process groups of their own, tied to
    // the screen's display: they end when it goes (Wayland clients exit
    // when their compositor does).
    match screen.presence_in(rt_dir) {
        SessionPresence::Running => return Err(format!("screen {name} is still ending")),
        SessionPresence::Unverified => return Err(format!("the session for screen {name:?} could not be verified")),
        SessionPresence::Gone => {}
    }
    cleanup_files();
    Ok(())
}

/// End a screen and everything started on it.
pub fn stop(name: &str) -> Result<(), String> {
    stop_if_generation(name, None)
}

/// End screen `name`, verifying under its lifecycle lock that its session's
/// `started` generation still matches `expected_started` (when supplied).
pub fn stop_if_generation(name: &str, expected_started: Option<u64>) -> Result<(), String> {
    stop_if_expected_in(&dir(), &crate::history::root_dir(), name, expected_started, None)
}

/// End screen `name`, verifying under its lifecycle lock that both its
/// `started` generation and `last_used` timestamp still match what the person
/// confirmed.
pub fn stop_if_expected(name: &str, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
    stop_if_expected_in(&dir(), &crate::history::root_dir(), name, expected_started, expected_last_used)
}

/// The CLI records its successful Stop before releasing the lifecycle lock.
pub fn stop_if_expected_with_history(name: &str, expected_started: Option<u64>, expected_last_used: Option<u64>, mut action: crate::history::Action) -> Result<(), String> {
    stop_if_expected_record_in(&dir(), &crate::history::root_dir(), name, expected_started, expected_last_used, Some(&mut action))
}

/// Stop a local launch after checking its identity under the lifecycle lock.
pub fn stop_if_launch_expected(name: &str, launch: LaunchIdentity, expected_last_used: Option<u64>) -> Result<(), String> {
    let rt_dir = dir();
    let _life = lock_lifecycle_in(&rt_dir, name)?;
    let screen = get_in(&rt_dir, name)?;
    if screen.launch_identity() != launch {
        return Err(format!("screen {name} was replaced by a newer session; refusing to stop it"));
    }
    let _ctrl = try_acquire_control_in(&rt_dir, name)?;
    check_expected_last_used(&crate::history::root_dir(), name, expected_last_used)?;
    stop_resolved_screen_locked(&rt_dir, &screen, None)
}

#[cfg(test)]
pub(crate) fn stop_if_generation_in(rt_dir: &Path, name: &str, expected_started: Option<u64>) -> Result<(), String> {
    stop_if_expected_in(rt_dir, &crate::history::root_dir(), name, expected_started, None)
}

pub(crate) fn stop_if_expected_in(rt_dir: &Path, state_root: &Path, name: &str, expected_started: Option<u64>, expected_last_used: Option<u64>) -> Result<(), String> {
    stop_if_expected_record_in(rt_dir, state_root, name, expected_started, expected_last_used, None)
}

fn stop_if_expected_record_in(
    rt_dir: &Path,
    state_root: &Path,
    name: &str,
    expected_started: Option<u64>,
    expected_last_used: Option<u64>,
    action: Option<&mut crate::history::Action>,
) -> Result<(), String> {
    let _life = lock_lifecycle_in(rt_dir, name)?;
    // Astra #2: acquire the exclusive control lease under the lifecycle lock
    // BEFORE checking history and hold it through Stop so local Stop cannot
    // bypass another viewer's Take Control lease or an in-flight CLI action.
    let _ctrl = try_acquire_control_in(rt_dir, name)?;
    check_expected_last_used(state_root, name, expected_last_used)?;
    stop_locked(rt_dir, name, expected_started)?;
    if let Some(action) = action {
        action.ms = crate::history::now_ms().saturating_sub(action.at);
        crate::history::record_in(state_root, name, action);
    }
    Ok(())
}

// ---- Input -----------------------------------------------------------------

pub fn click(x: f64, y: f64, button: u32, count: u32) -> Vec<SyntheticEvent> {
    let mut events = vec![SyntheticEvent::Move { x, y }];
    for _ in 0..count.max(1) {
        events.push(SyntheticEvent::Button { button, pressed: true });
        events.push(SyntheticEvent::Button { button, pressed: false });
    }
    events
}

/// A drag from `from` to `to` in `steps` moves over `duration`, pausing
/// a little after the press and before the release, as a hand does (a
/// scroll bar's knob or a window's corner needs to see the press, then
/// movement over time).
pub fn drag(from: (f64, f64), to: (f64, f64), steps: u32, duration: Duration) -> Vec<(Vec<SyntheticEvent>, Duration)> {
    const SETTLE: Duration = Duration::from_millis(50);
    let steps = steps.max(1);
    let each = duration / steps;
    let mut out = vec![(vec![SyntheticEvent::Move { x: from.0, y: from.1 }, SyntheticEvent::Button { button: LEFT, pressed: true }], SETTLE)];
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        out.push((vec![SyntheticEvent::Move { x: from.0 + (to.0 - from.0) * t, y: from.1 + (to.1 - from.1) * t }], if i == steps { SETTLE } else { each }));
    }
    out.push((vec![SyntheticEvent::Button { button: LEFT, pressed: false }], Duration::ZERO));
    out
}

/// A touchpad scroll by (dx, dy) pixels: moves of at most 20 pixels every
/// 8 ms (as fingers report), then, unless `lift` is false, the fingers
/// resting a moment and lifting. Resting first means nothing glides on
/// (app_server glides a lift that comes while the fingers move fast), and
/// the lift ends the gesture, so a list pulled past its end springs back.
pub fn scroll(dx: f64, dy: f64, lift: bool) -> Vec<(Vec<SyntheticEvent>, Duration)> {
    const STEP: Duration = Duration::from_millis(8);
    let n = (dx.abs().max(dy.abs()) / 20.0).ceil().max(1.0) as u32;
    let mut out: Vec<_> = (0..n).map(|_| (vec![SyntheticEvent::Scroll { dx: dx / n as f64, dy: dy / n as f64, at_us: None }], STEP)).collect();
    if lift {
        if let Some(last) = out.last_mut() {
            last.1 = Duration::from_millis(80);
        }
        out.push((vec![SyntheticEvent::Scroll { dx: 0.0, dy: 0.0, at_us: None }], Duration::ZERO));
    }
    out
}

/// Mouse-wheel notches, one at a time (a toolkit may take only so much of
/// one event), a little apart.
pub fn wheel(dx: i32, dy: i32) -> Vec<(Vec<SyntheticEvent>, Duration)> {
    let n = dx.abs().max(dy.abs());
    (0..n)
        .map(|i| {
            let step = |d: i32| if i < d.abs() { d.signum() } else { 0 };
            (vec![SyntheticEvent::Wheel { dx: step(dx), dy: step(dy) }], Duration::from_millis(10))
        })
        .collect()
}

/// evdev codes of the modifiers.
const CTRL: u32 = 29;
const SHIFT: u32 = 42;
const ALT: u32 = 56;
const CMD: u32 = 125;

/// A chord as people write it: "Cmd+S", "ctrl+shift+t", "Enter", "Esc".
pub fn parse_chord(text: &str) -> Result<Chord, String> {
    let mut parts: Vec<String> = text.split('+').map(|p| p.trim().to_owned()).collect();
    if let Some(key) = parts.last_mut() {
        // As other tools name keys too: X11's (Page_Down, Prior, Next,
        // KP_Enter: xdotool's) and the web's (ArrowDown, PageDown), any
        // case, underscores or not (Page_Down was "unknown" nine times on
        // one screen).
        let lower = key.to_ascii_lowercase();
        let squashed = if lower.len() > 1 { lower.replace('_', "") } else { lower };
        let alias = match squashed.as_str() {
            "enter" | "return" => Some("Return"),
            "esc" => Some("Escape"),
            "del" => Some("Delete"),
            "pgup" | "pageup" | "prior" => Some("PageUp"),
            "pgdn" | "pgdown" | "pagedown" | "next" => Some("PageDown"),
            "arrowup" | "uparrow" => Some("Up"),
            "arrowdown" | "downarrow" => Some("Down"),
            "arrowleft" | "leftarrow" => Some("Left"),
            "arrowright" | "rightarrow" => Some("Right"),
            "kpenter" => Some("KeypadEnter"),
            "bksp" => Some("Backspace"),
            "space" | " " => Some("Space"),
            "-" => Some("Minus"),
            "=" => Some("Equal"),
            "," => Some("Comma"),
            "." => Some("Period"),
            "/" => Some("Slash"),
            ";" => Some("Semicolon"),
            "'" => Some("Apostrophe"),
            "`" => Some("Grave"),
            "[" => Some("BracketLeft"),
            "]" => Some("BracketRight"),
            "\\" => Some("Backslash"),
            _ => None,
        };
        if let Some(a) = alias {
            *key = a.to_owned();
        }
    }
    parts.join("+").parse()
}

/// Press a chord's modifiers, then its key, then let all go.
pub fn chord(c: &Chord) -> Vec<SyntheticEvent> {
    let mods: Vec<u32> = [(c.ctrl, CTRL), (c.alt, ALT), (c.shift, SHIFT), (c.cmd, CMD)].iter().filter(|(on, _)| *on).map(|(_, k)| *k).collect();
    let mut events: Vec<SyntheticEvent> = mods.iter().map(|&key| SyntheticEvent::Key { key, pressed: true }).collect();
    events.push(SyntheticEvent::Key { key: c.key, pressed: true });
    events.push(SyntheticEvent::Key { key: c.key, pressed: false });
    events.extend(mods.iter().rev().map(|&key| SyntheticEvent::Key { key, pressed: false }));
    events
}

/// The key (and whether Shift) that types `c` on a US keyboard.
pub fn key_for(c: char) -> Option<(u32, bool)> {
    const ROWS: [(&str, &str, u32); 4] = [("`1234567890-=", "~!@#$%^&*()_+", 41), ("qwertyuiop[]\\", "QWERTYUIOP{}|", 16), ("asdfghjkl;'", "ASDFGHJKL:\"", 30), ("zxcvbnm,./", "ZXCVBNM<>?", 44)];
    match c {
        ' ' => return Some((57, false)),
        '\n' => return Some((28, false)),
        '\t' => return Some((15, false)),
        _ => {}
    }
    for (plain, shifted, first) in ROWS {
        // The number row starts with ` (41), then 1 (2) onward.
        let code = |i: usize| {
            if first == 41 {
                if i == 0 { 41 } else { 1 + i as u32 }
            } else if first == 16 && i == 12 {
                43
            } else {
                first + i as u32
            }
        };
        if let Some(i) = plain.chars().position(|p| p == c) {
            return Some((code(i), false));
        }
        if let Some(i) = shifted.chars().position(|p| p == c) {
            return Some((code(i), true));
        }
    }
    None
}

/// `text` in runs: what a US keyboard types (true), and what it doesn't.
pub fn runs(text: &str) -> Vec<(bool, &str)> {
    let mut out: Vec<(bool, &str)> = Vec::new();
    let mut start = 0;
    let mut kind = None;
    for (i, c) in text.char_indices() {
        let keys = key_for(c).is_some();
        if kind.is_some_and(|k| k != keys) {
            out.push((kind.unwrap_or(true), &text[start..i]));
            start = i;
        }
        kind = Some(keys);
    }
    if let Some(k) = kind {
        out.push((k, &text[start..]));
    }
    out
}

/// Type `text` (what a US keyboard can type).
pub fn type_text(text: &str) -> Result<Vec<SyntheticEvent>, String> {
    let mut events = Vec::new();
    for c in text.chars() {
        let (key, shift) = key_for(c).ok_or_else(|| format!("{c:?} can't be typed (only what a US keyboard types)"))?;
        if shift {
            events.push(SyntheticEvent::Key { key: SHIFT, pressed: true });
        }
        events.push(SyntheticEvent::Key { key, pressed: true });
        events.push(SyntheticEvent::Key { key, pressed: false });
        if shift {
            events.push(SyntheticEvent::Key { key: SHIFT, pressed: false });
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    type CleanupHook = Box<dyn FnOnce(&Path)>;
    type StraySweep = Box<dyn FnMut(&str)>;
    type EndSessions = Box<dyn FnOnce(&[i32])>;
    type ProcessReadOverride = Box<dyn FnMut(i32, &str) -> Option<(Vec<u8>, bool)>>;

    thread_local! {
        static START_FIXTURE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
        static START_LIMIT: Cell<Duration> = const { Cell::new(Duration::from_secs(2)) };
        static START_CHILD: RefCell<Option<PidfdOpen>> = const { RefCell::new(None) };
        static DEAD_CLEANUP: RefCell<Option<CleanupHook>> = const { RefCell::new(None) };
        static STRAY_SWEEP: RefCell<Option<StraySweep>> = const { RefCell::new(None) };
        static UNREADABLE_PROCESS: RefCell<Option<i32>> = const { RefCell::new(None) };
        static UNREADABLE_PROCESS_FIELDS: RefCell<Option<(i32, &'static [&'static str])>> = const { RefCell::new(None) };
        static PROCESS_READ_OVERRIDE: RefCell<Option<ProcessReadOverride>> = const { RefCell::new(None) };
        static STRAY_CANDIDATES: RefCell<Option<Vec<StrayCandidate>>> = const { RefCell::new(None) };
        static END_SESSIONS: RefCell<Option<EndSessions>> = const { RefCell::new(None) };
    }

    pub(super) fn stray_candidates() -> Option<Vec<StrayCandidate>> {
        STRAY_CANDIDATES.with(|slot| slot.take())
    }

    pub(super) fn record_end_sessions(pids: &[i32]) -> bool {
        let Some(record) = END_SESSIONS.with(|slot| slot.take()) else { return false };
        record(pids);
        true
    }

    fn safety_fixture(test: &str) -> bool {
        if crate::private_test_process(test, "screen-safety-") {
            return true;
        }
        // An absolute folder, with a name no other test's has. `start` looks for a
        // session's relative folder in its own working directory, so with one
        // these tests ended each other's sessions as strays.
        keep_in_test_folders(std::env::current_dir().unwrap().join("safety"));
        std::fs::create_dir_all(dir()).unwrap();
        START_FIXTURE.with(|slot| slot.replace(Some(PathBuf::from("./missing-session-fixture"))));
        false
    }

    struct SafetySession(std::process::Child);

    impl SafetySession {
        fn new(name: &str) -> Self {
            Self::with_settings(name, None)
        }

        /// Keeps a copy of `tail` running until this test's process ends. A sleep
        /// would end by the clock. With the test's output open in `tail`, each
        /// would wait for the other: the runner reads that output to its end
        /// before it reaps the test's process, and `tail` waits for the reaping.
        fn while_testing(tail: &mut Command) -> &mut Command {
            tail.arg(format!("--pid={}", std::process::id())).args(["-f", "/dev/null"]).stdout(Stdio::null()).stderr(Stdio::null())
        }

        fn with_settings(name: &str, settings: Option<&Path>) -> Self {
            use std::os::unix::process::CommandExt as _;
            let program = if settings.is_some() {
                let program = "./olo-session";
                std::fs::copy("/usr/bin/tail", program).unwrap();
                program
            } else {
                "/usr/bin/tail"
            };
            let mut child = std::process::Command::new(program);
            Self::while_testing(child.arg0("olo-session")).env_clear().env("OLO_SCREEN", name).env("XDG_RUNTIME_DIR", runtime_dir());
            if let Some(settings) = settings {
                child.env("OLO_APP_SERVER_SETTINGS", settings);
            }
            let child = child.spawn().unwrap();
            let session = Self(child);
            session.wait_running(&dir(), name);
            session
        }

        fn pre_rename(name: &str, settings: &Path) -> Self {
            use std::os::unix::process::CommandExt as _;
            let program = "./tabula-session";
            std::fs::copy("/usr/bin/sleep", program).unwrap();
            let child = std::process::Command::new(program)
                .arg0("tabula-session")
                .arg("30")
                .env_clear()
                .env("TABULA_SCREEN", name)
                .env("TABULA_APP_SERVER_SETTINGS", settings)
                .env("XDG_RUNTIME_DIR", runtime_dir())
                .spawn()
                .unwrap();
            let session = Self(child);
            session.wait_running(&dir(), name);
            session
        }

        fn wait_ready(&self, ready: impl Fn() -> bool) {
            let until = Instant::now() + Duration::from_secs(10);
            while !ready() {
                assert!(Instant::now() < until, "the fixture session did not appear");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn wait_running(&self, rt_dir: &Path, name: &str) {
            self.wait_ready(|| is_screen_session_alive_in(rt_dir, self.pid(), name, None));
        }

        fn pid(&self) -> i32 {
            self.0.id() as i32
        }

        fn publish(&self, name: &str) -> Vec<u8> {
            let descriptor = serde_json::to_vec(&serde_json::json!({
                "name": name, "wayland_display": "test", "olo_socket": "test.sock",
                "pid": self.pid(), "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 1000
            }))
            .unwrap();
            std::fs::write(dir().join(format!("{name}.json")), &descriptor).unwrap();
            descriptor
        }
    }

    impl Drop for SafetySession {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn recorder_cluster_keeps_legacy_descriptors_and_live_settings() {
        if safety_fixture(concat!(module_path!(), "::recorder_cluster_keeps_legacy_descriptors_and_live_settings")) {
            return;
        }
        let settings = dir().join("qa-settings.json");
        let original = br#"{"appearance":{"look":"light"}}"#;
        std::fs::write(&settings, original).unwrap();
        let owner = SafetySession::pre_rename("qa", &settings);
        let descriptor = owner.publish("qa");
        let listed = list().into_iter().any(|screen| screen.name == "qa");
        let kept_descriptor = std::fs::read(dir().join("qa.json")).ok().as_deref() == Some(descriptor.as_slice());
        let _life = lock_lifecycle_in(&dir(), "qa").unwrap();
        clear_legacy_settings(&dir(), "qa");
        let kept_settings = std::fs::read(&settings).ok().as_deref() == Some(original);
        assert_eq!((listed, kept_descriptor, kept_settings), (true, true, true));

        drop(owner);
        clear_legacy_settings(&dir(), "qa");
        assert!(!settings.exists(), "finished sessions can still have their old settings removed");
    }

    #[test]
    fn recorder_fix1_legacy_session_prefers_its_own_environment() {
        use std::os::unix::process::CommandExt as _;
        if safety_fixture(concat!(module_path!(), "::recorder_fix1_legacy_session_prefers_its_own_environment")) {
            return;
        }
        let settings = dir().join("qa-settings.json");
        std::fs::write(&settings, br#"{"appearance":{"look":"light"}}"#).unwrap();
        std::fs::copy("/usr/bin/sleep", "tabula-session").unwrap();
        let child = Command::new("./tabula-session")
            .arg0("tabula-session")
            .arg("30")
            .env("TABULA_SCREEN", "qa")
            .env("TABULA_APP_SERVER_SETTINGS", &settings)
            .env("OLO_SCREEN", "other")
            .env("OLO_APP_SERVER_SETTINGS", "other.json")
            .env("XDG_RUNTIME_DIR", runtime_dir())
            .spawn()
            .unwrap();
        let session = SafetySession(child);
        session.publish("qa");
        let is_listed = list().iter().any(|screen| screen.name == "qa");
        let _life = lock_lifecycle_in(&dir(), "qa").unwrap();
        clear_legacy_settings(&dir(), "qa");
        assert_eq!((is_listed, settings.is_file()), (true, true));
    }

    #[test]
    fn recorder_fix1_sweep_keeps_live_and_locked_directories() {
        if safety_fixture(concat!(module_path!(), "::recorder_fix1_sweep_keeps_live_and_locked_directories")) {
            return;
        }
        let views = dir().join("views");
        let stopped = views.join("record-qa.abc123");
        let cleared = views.join("record-clear.abc123");
        let preview = views.join("view-abc123");
        let live = views.join("record-qa-other.abc123");
        for folder in [&stopped, &cleared, &live, &preview] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("picture.rgba"), b"picture").unwrap();
            std::fs::write(folder.join("picture.rgba.part"), b"part").unwrap();
        }
        std::os::unix::fs::symlink(preview.file_name().unwrap(), views.join("record-qa.zzz123")).unwrap();
        let session = SafetySession::new("qa-other");
        session.publish("qa-other");
        std::fs::create_dir_all(crate::history::dir("qa")).unwrap();
        let lock = take_recorder_lock("qa").unwrap();
        let _life = lock_lifecycle_in(&dir(), "starting").unwrap();
        // Clear uses the same lock and must remove a stopped recorder's picture.
        clear_history_if_stopped_in(&dir(), &crate::history::root_dir(), "clear").unwrap();
        let cleared_on_request = !cleared.exists();
        sweep_recorder_frames(&dir(), "starting");
        assert!(stopped.exists() && live.exists() && preview.exists());
        drop(lock);
        sweep_recorder_frames(&dir(), "starting");
        assert!(live.exists() && preview.exists());
        assert!(std::fs::symlink_metadata(views.join("record-qa.zzz123")).unwrap().file_type().is_symlink());
        assert_eq!((!stopped.exists(), cleared_on_request), (true, true));
    }

    #[test]
    fn recorder_fix1_log_hard_links_are_not_truncated_or_appended() {
        if safety_fixture(concat!(module_path!(), "::recorder_fix1_log_hard_links_are_not_truncated_or_appended")) {
            return;
        }
        use std::io::Write as _;
        let logs = logs_dir(&dir());
        std::fs::create_dir_all(logs.join("programs/qa")).unwrap();
        std::fs::create_dir_all(logs.join("recorders")).unwrap();
        let retained = logs.join("qa.log");
        std::fs::write(&retained, b"retained").unwrap();
        std::fs::hard_link(&retained, logs.join("programs/qa/foo.log")).unwrap();
        std::fs::hard_link(&retained, logs.join("recorders/qa.log")).unwrap();
        let rejected_program = open_screen_log(&dir(), &["programs", "qa"], "foo.log", false).is_err();
        let rejected_recorder = match open_screen_log(&dir(), &["recorders"], "qa.log", true) {
            Ok(mut file) => {
                file.write_all(b"noise").unwrap();
                false
            }
            Err(_) => true,
        };
        assert_eq!((rejected_program, rejected_recorder, std::fs::read(retained).unwrap()), (true, true, b"retained".to_vec()));
    }

    #[test]
    fn recorder_fix1_failed_log_does_not_inherit_caller_pipes() {
        use std::os::unix::fs::PermissionsExt as _;
        if safety_fixture(concat!(module_path!(), "::recorder_fix1_failed_log_does_not_inherit_caller_pipes")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        let logs_path = dir().join("logs");
        std::fs::write(&logs_path, b"not a directory").unwrap();
        let program = get("qa").unwrap().run(&["/usr/bin/sleep".into(), "3".into()]).unwrap();
        let output = |pid| [1, 2].map(|fd| std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok());
        let program_fds = output(program);
        let script = PathBuf::from("./recorder-fixture");
        std::fs::write(&script, "#!/bin/sh\necho $$ > recorder.pid\nexec /usr/bin/sleep 3\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fake_launch = LaunchIdentity { pid: 0, started: 0, token: None };
        spawn_recorder_from_candidates(&[script], "qa", fake_launch, false, None).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string("recorder.pid").ok().and_then(|pid| pid.trim().parse::<u32>().ok()) {
                break pid;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        };
        let recorder_fds = output(pid);
        let null = [Some(PathBuf::from("/dev/null")), Some(PathBuf::from("/dev/null"))];
        assert_eq!((program_fds, recorder_fds), (null.clone(), null));
    }

    #[test]
    fn recorder_fix1_recovery_duplicate_leaves_a_busy_lock_promptly() {
        use std::sync::mpsc;
        if safety_fixture(concat!(module_path!(), "::recorder_fix1_recovery_duplicate_leaves_a_busy_lock_promptly")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        std::fs::create_dir_all(crate::history::dir("qa")).unwrap();
        let predecessor = take_recorder_lock("qa").unwrap();
        let launch = get("qa").unwrap().launch_identity();
        let (sent, done) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            sent.send(crate::record::run_for_launch("qa", Some(launch), false)).unwrap();
        });
        let left = done.recv_timeout(Duration::from_secs(1)).is_ok_and(|result| result.is_ok());
        drop(session);
        worker.join().unwrap();
        drop(predecessor);
        assert!(left, "a same-launch duplicate waited for the existing recorder");
    }

    #[test]
    fn recorder_fix2_prune_preserves_other_recorders_history() {
        use olo_screen_codec::{Frame, olof::Writer};
        if safety_fixture(concat!(module_path!(), "::recorder_fix2_prune_preserves_other_recorders_history")) {
            return;
        }
        let now = crate::history::now_ms();
        let expired = format!("{}\n", serde_json::json!({"at": now - 172_800_000, "ms": 1, "kind": "click"}));
        let seed = |name: &str| {
            let dir = crate::history::dir(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("actions.jsonl"), &expired).unwrap();
            dir
        };
        let caller = seed("qa");
        let sibling = seed("sibling");
        let unverifiable = seed("unverifiable");
        let lifecycle_busy = seed("lifecycle-busy");
        std::os::unix::fs::symlink("missing-lock", unverifiable.join("recorder.lock")).unwrap();
        let lifecycle = lock_lifecycle_in(&dir(), "lifecycle-busy").unwrap();
        let _caller_lock = take_recorder_lock("qa").unwrap();
        let sibling_lock = take_recorder_lock("sibling").unwrap();
        let mut writer = Writer::new(sibling.clone(), u64::MAX);
        let mut caller_writer = Writer::new(caller.clone(), u64::MAX);
        let picture = |shade| Frame { width: 1, height: 1, rgba: vec![shade; 4] };
        let active_at = now - 3 * 86_400_000;
        writer.add(picture(1), now).unwrap();
        for retry in [false, true] {
            crate::history::prune(Some(86_400_000), "qa", retry.then_some(&caller_writer));
            assert_eq!(std::fs::read_to_string(sibling.join("actions.jsonl")).unwrap(), expired);
            assert_eq!(olo_screen_codec::olof::index_dir(&sibling).len(), 1);
            assert_eq!(std::fs::read_to_string(unverifiable.join("actions.jsonl")).unwrap(), expired);
            assert_eq!(std::fs::read_to_string(lifecycle_busy.join("actions.jsonl")).unwrap(), expired);
            if !retry {
                assert!(!caller.join("actions.jsonl").exists());
                std::fs::write(caller.join("actions.jsonl"), &expired).unwrap();
                caller_writer.add(picture(1), active_at).unwrap();
                // An imported future-dated segment can appear while the
                // caller has its older segment open.
                let incoming = crate::test_dir::new("screen-prune-import-");
                let later = now - 2 * 86_400_000;
                Writer::write_frames(incoming.path(), vec![(picture(9), later, true)]).unwrap();
                let filename = format!("frames-{later:016}.olof");
                std::fs::copy(incoming.path().join(&filename), caller.join(filename)).unwrap();
            } else {
                assert_eq!(olo_screen_codec::olof::index_dir(&caller)[0].frames[0].at, active_at);
            }
        }
        caller_writer.add(picture(2), active_at + 1).unwrap();
        assert_eq!(olo_screen_codec::olof::index_dir(&caller)[0].frames.len(), 2);
        writer.add(picture(2), now + 1).unwrap();
        assert_eq!(olo_screen_codec::olof::index_dir(&sibling)[0].frames.len(), 2);
        drop(writer);
        drop(sibling_lock);
        drop(lifecycle);
        crate::history::prune(Some(86_400_000), "qa", Some(&caller_writer));
        assert!(!sibling.join("actions.jsonl").exists());
        assert!(olo_screen_codec::olof::index_dir(&sibling).is_empty());
        assert!(!lifecycle_busy.join("actions.jsonl").exists());
    }

    #[test]
    fn recorder_fix3_prune_skips_running_and_unverified_siblings() {
        use olo_screen_codec::{Frame, Writer};
        if safety_fixture(concat!(module_path!(), "::recorder_fix3_prune_skips_running_and_unverified_siblings")) {
            return;
        }
        let now = crate::history::now_ms();
        let expired = format!("{}\n", serde_json::json!({"at": now - 172_800_000, "ms": 1, "kind": "click"}));
        let seed = |name: &str| {
            let dir = crate::history::dir(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("actions.jsonl"), &expired).unwrap();
            let frame = Frame { width: 1, height: 1, rgba: vec![1; 4] };
            Writer::write_frames(&dir, vec![(frame, now, true)]).unwrap();
            dir
        };
        let caller = crate::history::dir("qa");
        std::fs::create_dir_all(&caller).unwrap();
        let _caller_lock = take_recorder_lock("qa").unwrap();
        let writer = Writer::new(caller, u64::MAX);
        let running = seed("running-sibling");
        let corrupt = seed("corrupt-sibling");
        let stopped = seed("stopped-sibling");
        let backup = stopped.join("frames-backup.olof");
        std::fs::write(&backup, b"unrelated file").unwrap();
        let session = SafetySession::new("running-sibling");
        session.publish("running-sibling");
        let corrupt_descriptor = dir().join("corrupt-sibling.json");
        std::fs::write(&corrupt_descriptor, b"invalid descriptor").unwrap();
        assert!(matches!(inspect_screen_in(&dir(), "running-sibling"), InspectScreen::Running(_)));
        assert!(matches!(inspect_screen_in(&dir(), "corrupt-sibling"), InspectScreen::Error(_)));
        for name in ["running-sibling", "corrupt-sibling"] {
            assert!(take_recorder_lock(name).is_some(), "{name} has a free recorder lock");
        }
        let kept = |path: &Path| (std::fs::read_to_string(path.join("actions.jsonl")).ok().as_deref() == Some(expired.as_str()), olo_screen_codec::olof::index_dir(path).len());
        for retry in [false, true] {
            crate::history::prune(Some(86_400_000), "qa", retry.then_some(&writer));
            assert_eq!((kept(&running), kept(&corrupt), kept(&stopped), std::fs::read(&backup).ok()), ((true, 1), (true, 1), (false, 0), Some(b"unrelated file".to_vec())));
        }
        drop(session);
        assert!(matches!(inspect_screen_in(&dir(), "running-sibling"), InspectScreen::Stopped));
        std::fs::remove_file(corrupt_descriptor).unwrap();
        crate::history::prune(Some(86_400_000), "qa", Some(&writer));
        for path in [&running, &corrupt] {
            assert_eq!(kept(path), (false, 0));
            assert!(!path.join("actions.jsonl").exists());
        }
        assert_eq!(std::fs::read(backup).unwrap(), b"unrelated file");
    }

    fn wait_for_saved_frames(name: &str, count: usize) {
        let until = Instant::now() + crate::test_wait::HANG_GUARD;
        while crate::record::index(name).iter().map(|segment| segment.frames.len()).sum::<usize>() < count {
            assert!(Instant::now() < until, "the recorder saved fewer than {count} frames for {name}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn recorder_fix1_unknown_limits_keep_saved_history() {
        use crate::test_wait::HANG_GUARD;
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        if safety_fixture(concat!(module_path!(), "::recorder_fix1_unknown_limits_keep_saved_history")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        let now = crate::history::now_ms();
        let history = crate::history::dir("qa");
        let old = crate::history::dir("old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&history).unwrap();
        let action = |at| format!("{}\n", serde_json::json!({"at": at, "ms": 1, "kind": "click"}));
        let old_actions = old.join("actions.jsonl");
        let original = action(now - 40 * 86_400_000);
        std::fs::write(&old_actions, &original).unwrap();
        std::fs::write(history.join("actions.jsonl"), action(now)).unwrap();
        let retained = history.join(format!("frames-{:016}.olof", now - 1_000_000));
        let file = std::fs::File::create(&retained).unwrap();
        file.set_len(513 * 1024 * 1024).unwrap();
        let listener = UnixListener::bind("test.sock").unwrap();
        let (finished, recorded) = mpsc::channel();
        let (confirmed, verified) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let next = || {
                let (peer, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&peer).read_line(&mut line).unwrap();
                (peer, serde_json::from_str::<Request>(&line).unwrap())
            };
            let (_settings, request) = next();
            assert_eq!(request, Request::GetSettings);
            let (mut subscription, request) = next();
            assert!(matches!(request, Request::SubscribeTo { .. }));
            writeln!(subscription, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
            let (mut picture, request) = next();
            let Request::Screenshot { path, .. } = request else { panic!("expected screenshot") };
            let parent = Path::new(&path).parent().unwrap().file_name().unwrap();
            assert_eq!(olo_screen_codec::history_files::recorder_capture_screen(parent), Some("qa"));
            std::fs::write(path, [1, 0, 0, 0, 1, 0, 0, 0, 1, 2, 3, 255]).unwrap();
            writeln!(picture, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
            finished.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(24));
            writeln!(subscription, "{}", serde_json::to_string(&Reply::Event { event: olo_protocol::Event::Painted { output: "fixture".into() } }).unwrap()).unwrap();
            let (mut picture, request) = next();
            let Request::Screenshot { path, .. } = request else { panic!("expected screenshot of the late paint") };
            std::fs::write(path, [1, 0, 0, 0, 1, 0, 0, 0, 2, 3, 4, 255]).unwrap();
            writeln!(picture, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
            let (mut retry, request) = next();
            assert_eq!(request, Request::GetSettings);
            let mut settings = Settings::default();
            settings.ai.screen_history_days = 0;
            settings.ai.screen_history_mb = 2048;
            writeln!(retry, "{}", serde_json::to_string(&Reply::Settings { settings }).unwrap()).unwrap();
            writeln!(subscription, "{}", serde_json::to_string(&Reply::Event { event: olo_protocol::Event::Painted { output: "fixture".into() } }).unwrap()).unwrap();
            let (mut picture, request) = next();
            let Request::Screenshot { path, .. } = request else { panic!("expected picture after settings retry") };
            std::fs::write(path, [1, 0, 0, 0, 1, 0, 0, 0, 4, 5, 6, 255]).unwrap();
            writeln!(picture, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
            confirmed.send(()).unwrap();
            wait.recv_timeout(HANG_GUARD).unwrap();
        });
        let worker = std::thread::spawn(|| crate::record::run("qa"));
        recorded.recv_timeout(HANG_GUARD).expect("the recorder never requested its first picture");
        wait_for_saved_frames("qa", 1);
        let kept = || (std::fs::read_to_string(&old_actions).ok().as_deref() == Some(original.as_str()), retained.is_file());
        assert_eq!(kept(), (true, true), "unavailable settings discarded saved history");
        verified.recv_timeout(Duration::from_secs(40)).expect("a late paint delayed the settings retry");
        wait_for_saved_frames("qa", 3);
        assert_eq!(kept(), (true, true), "the verified 2 GiB and unlimited-age policy must preserve this history");
        drop(session);
        release.send(()).unwrap();
        server.join().unwrap();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn recorder_cluster_start_preserves_commands_with_unavailable_history() {
        if safety_fixture(concat!(module_path!(), "::recorder_cluster_start_preserves_commands_with_unavailable_history")) {
            return;
        }
        let history = crate::history::root_dir();
        let command_file = dir().join("qa-settings.commands.json");
        let original = b"{}";
        let missing = history.with_file_name("missing-history");
        std::fs::remove_dir(&history).unwrap();
        std::os::unix::fs::symlink(missing.file_name().unwrap(), &history).unwrap();
        std::fs::write(&command_file, original).unwrap();
        let _ = start("qa", &Options::default());
        let kept_with_dangling_root = std::fs::read(&command_file).ok().as_deref() == Some(original);
        let below_dangling_ancestor = crate::history::has_screen_marker_in(&history.join("nested"), "qa").is_err();

        std::fs::remove_file(&history).unwrap();
        std::fs::write(&command_file, original).unwrap();
        let _ = start("qa", &Options::default());
        assert!(settings_path(&dir(), "qa").is_file(), "Start should proceed if the history root has never existed");
        assert!(!command_file.exists(), "a new screen should still discard an old command file");
        assert_eq!((kept_with_dangling_root, below_dangling_ancestor), (true, true));
    }

    /// Histories behind a link to nowhere (their drive is away) can't be
    /// read. Only a folder that isn't there means nothing was recorded.
    #[test]
    fn stop_refuses_a_history_behind_a_link_to_nowhere() {
        if safety_fixture(concat!(module_path!(), "::stop_refuses_a_history_behind_a_link_to_nowhere")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        let launch = get("qa").unwrap().launch_identity();
        let root = crate::history::root_dir();
        let read = || crate::history::last_used_fast_checked_in(&root, "qa");
        let runs = || is_screen_session_alive_in(&dir(), session.pid(), "qa", None);
        let mut refused = Vec::new();
        for link in [root.as_path(), root.parent().unwrap()] {
            std::fs::remove_dir_all(link).unwrap();
            std::os::unix::fs::symlink("away", link).unwrap();
            refused.push((read().is_err(), stop_if_launch_expected("qa", launch, Some(0)).is_err(), runs()));
            std::fs::remove_file(link).unwrap();
        }
        assert_eq!(refused, [(true, true, true); 2]);

        assert_eq!(read(), Ok(None));
        stop_if_launch_expected("qa", launch, Some(0)).unwrap();
        assert!(!runs(), "a screen with nothing recorded was not stopped");
    }

    #[test]
    fn recorder_cluster_program_logs_do_not_replace_other_logs() {
        if safety_fixture(concat!(module_path!(), "::recorder_cluster_program_logs_do_not_replace_other_logs")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        let screen = get("qa").unwrap();
        let logs = logs_dir(&dir());
        let startup_log = logs.join("qa-foo.log");
        let recorder_log = logs.join("qa-record.log");
        std::fs::write(&startup_log, b"startup").unwrap();
        std::fs::write(&recorder_log, b"recorder").unwrap();
        for program in ["foo", "record"] {
            std::fs::copy("/usr/bin/printf", program).unwrap();
            screen.run(&[format!("./{program}"), "%s".into(), program.into()]).unwrap();
        }
        assert_eq!(std::fs::read(&startup_log).unwrap(), b"startup");
        assert_eq!(std::fs::read(&recorder_log).unwrap(), b"recorder");
        let until = Instant::now() + Duration::from_secs(2);
        for program in ["foo", "record"] {
            let expected = logs.join("programs/qa").join(format!("{program}.log"));
            while std::fs::read(&expected).ok().as_deref() != Some(program.as_bytes()) {
                assert!(Instant::now() < until, "program output is missing from {}", expected.display());
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let output = logs.join("programs/qa/foo.log");
        std::fs::remove_file(&output).unwrap();
        std::os::unix::fs::symlink("../../qa-foo.log", &output).unwrap();
        assert!(open_screen_log(&dir(), &["programs", "qa"], "foo.log", false).is_err());
        assert_eq!(std::fs::read(&startup_log).unwrap(), b"startup");
        assert!(open_screen_log(&dir(), &["programs", "qa"], "../foo.log", false).is_err());

        std::os::unix::fs::symlink("qa", logs.join("programs/other")).unwrap();
        assert!(open_screen_log(&dir(), &["programs", "other"], "record.log", false).is_err());
        assert_eq!(std::fs::read(logs.join("programs/qa/record.log")).unwrap(), b"record");

        let fifo = c"foo.pipe.log";
        let name = std::ffi::CString::new(logs.join("programs/qa").join(fifo.to_str().unwrap()).as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a NUL-terminated path inside the fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_screen_log(&dir(), &["programs", "qa"], fifo.to_str().unwrap(), false).is_err());
    }

    #[test]
    fn recorder_cluster_ipc_returns_to_liveness_checks() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        if safety_fixture(concat!(module_path!(), "::recorder_cluster_ipc_returns_to_liveness_checks")) {
            return;
        }
        let mut observations = Vec::new();
        for stalled in ["settings", "subscription", "screenshot"] {
            let session = SafetySession::new("qa");
            session.publish("qa");
            std::fs::create_dir_all(crate::history::dir("qa")).unwrap();
            let listener = UnixListener::bind("test.sock").unwrap();
            let (request_tx, request_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut peers = Vec::new();
                for step in ["settings", "subscription", "screenshot"] {
                    let (peer, _) = listener.accept().unwrap();
                    let mut peer = BufReader::new(peer);
                    let mut line = String::new();
                    peer.read_line(&mut line).unwrap();
                    let request: Request = serde_json::from_str(&line).unwrap();
                    assert!(matches!((step, request), ("settings", Request::GetSettings) | ("subscription", Request::SubscribeTo { .. }) | ("screenshot", Request::Screenshot { .. })));
                    if step == stalled {
                        peers.push(peer);
                        break;
                    }
                    writeln!(peer.get_mut(), "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
                    peers.push(peer);
                }
                request_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(12)).unwrap();
                drop(peers);
            });
            let (done_tx, done_rx) = mpsc::channel();
            let recorder = std::thread::spawn(move || {
                let _ = done_tx.send(crate::record::run("qa"));
            });
            request_rx.recv_timeout(Duration::from_secs(4)).unwrap();
            drop(session);
            observations.push(done_rx.recv_timeout(Duration::from_secs(7)).is_ok_and(|result| result.is_ok()));
            release_tx.send(()).unwrap();
            recorder.join().unwrap();
            server.join().unwrap();
            std::fs::remove_file("test.sock").unwrap();
        }
        assert_eq!(observations, [true, true, true], "the recorder must check liveness even when the compositor doesn't reply");
    }

    #[test]
    fn recorder_cluster_retries_the_predecessors_lock() {
        use crate::test_wait::HANG_GUARD;
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        if safety_fixture(concat!(module_path!(), "::recorder_cluster_retries_the_predecessors_lock")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        std::fs::create_dir_all(crate::history::dir("qa")).unwrap();
        let predecessor = take_recorder_lock("qa").unwrap();
        let listener = UnixListener::bind("test.sock").unwrap();
        listener.set_nonblocking(true).unwrap();
        let launch = get("qa").unwrap().launch_identity();
        let (done_tx, done_rx) = mpsc::channel();
        let recorder = std::thread::spawn(move || {
            let _ = done_tx.send(crate::record::run_for_launch("qa", Some(launch), true));
        });
        let already_left = done_rx.recv_timeout(Duration::from_millis(250)).is_ok();
        drop(predecessor);
        assert!(!already_left, "the replacement recorder left before the lock was released");
        let next_request = || {
            let until = Instant::now() + HANG_GUARD;
            let peer = loop {
                match listener.accept() {
                    Ok((peer, _)) => break peer,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                    Err(error) => panic!("the replacement recorder did not take over: {error}"),
                }
            };
            peer.set_read_timeout(Some(HANG_GUARD)).unwrap();
            let mut line = String::new();
            BufReader::new(&peer).read_line(&mut line).unwrap();
            (peer, serde_json::from_str::<Request>(&line).unwrap())
        };
        let reply_ok = |mut peer: &std::os::unix::net::UnixStream| {
            writeln!(peer, "{}", serde_json::to_string(&Reply::Ok).unwrap()).unwrap();
        };
        let (settings, request) = next_request();
        assert_eq!(request, Request::GetSettings);
        reply_ok(&settings);
        let (subscription, request) = next_request();
        assert!(matches!(request, Request::SubscribeTo { .. }));
        reply_ok(&subscription);
        let (screenshot, request) = next_request();
        let Request::Screenshot { path, .. } = request else { panic!("expected a picture, got {request:?}") };
        std::fs::write(path, [1, 0, 0, 0, 1, 0, 0, 0, 5, 6, 7, 255]).unwrap();
        reply_ok(&screenshot);
        wait_for_saved_frames("qa", 1);
        drop(session);
        drop(subscription);
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap().is_ok());
        recorder.join().unwrap();

        let session = SafetySession::new("qa");
        session.publish("qa");
        let launch = get("qa").unwrap().launch_identity();
        let predecessor = take_recorder_lock("qa").unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let recorder = std::thread::spawn(move || {
            let _ = done_tx.send(crate::record::run_for_launch("qa", Some(launch), true));
        });
        assert!(matches!(done_rx.recv_timeout(Duration::from_millis(250)), Err(mpsc::RecvTimeoutError::Timeout)));
        let replacement = SafetySession::new("qa");
        replacement.publish("qa");
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap().is_ok());
        recorder.join().unwrap();
        assert!(take_recorder_lock("qa").is_none());
        drop(predecessor);
    }

    #[test]
    fn recorder_cluster_screens_fixture_checks_its_child_marker() {
        let test = "screens::tests::recorder_cluster_screens_fixture_checks_its_child_marker";
        let scratch = crate::test_dir::new("foreign-screen-child-");
        if olo_kit::lint::own_program_with(test, |cmd| {
            cmd.current_dir(scratch.path()).env("TMPDIR", scratch.path()).env("XDG_CONFIG_HOME", scratch.path().join("config"));
        })
        .is_some()
        {
            return;
        }
        let refused = std::panic::catch_unwind(capture_cluster_saved_options_replace_the_file).is_err();
        assert!(refused && !Path::new("screens").exists(), "the wrong child marker reached fixture writes");
    }

    #[test]
    fn safety_listing_accepts_a_name_ending_in_settings() {
        if safety_fixture(concat!(module_path!(), "::safety_listing_accepts_a_name_ending_in_settings")) {
            return;
        }
        let session = SafetySession::new("qa-settings");
        session.publish("qa-settings");
        assert!(list().iter().any(|screen| screen.name == "qa-settings"));
    }

    #[test]
    fn safety_starting_a_screen_preserves_its_neighbors_descriptor() {
        if safety_fixture(concat!(module_path!(), "::safety_starting_a_screen_preserves_its_neighbors_descriptor")) {
            return;
        }
        let session = SafetySession::new("qa-settings");
        let original = session.publish("qa-settings");
        assert!(start("qa", &Options::default()).is_err());
        assert!(std::fs::read(dir().join("qa-settings.json")).unwrap() == original, "starting qa overwrote the other screen's descriptor");
        let _life = lock_lifecycle_in(&dir(), "qa").unwrap();
        clear_legacy_settings(&dir(), "qa");
        assert_eq!(std::fs::read(dir().join("qa-settings.json")).unwrap(), original);
    }

    #[test]
    fn safety_legacy_settings_are_kept_until_the_old_owner_ends() {
        if safety_fixture(concat!(module_path!(), "::safety_legacy_settings_are_kept_until_the_old_owner_ends")) {
            return;
        }
        let legacy = dir().join("qa-settings.json");
        let old_owner = SafetySession::with_settings("qa", Some(&legacy));
        old_owner.publish("qa");
        let commands = dir().join("qa-settings.commands.json");
        std::fs::write(&legacy, br#"{"appearance":{"look":"light"}}"#).unwrap();
        std::fs::write(&commands, b"[]").unwrap();
        assert!(start("qa-settings", &Options::default()).is_err());
        assert!(legacy.is_file(), "start removed a live legacy settings file");
        assert!(!settings_path(&dir(), "qa-settings").exists());
        drop(old_owner);
        assert!(start("qa-settings", &Options::default()).is_err());
        assert!(settings_path(&dir(), "qa-settings").is_file());
        assert!(!legacy.exists(), "an abandoned legacy file blocked the name");
        assert_eq!(std::fs::read(commands).unwrap(), b"[]");
    }

    #[test]
    fn safety_fix1_legacy_owner_reserves_its_existing_settings_without_a_descriptor() {
        if safety_fixture(concat!(module_path!(), "::safety_fix1_legacy_owner_reserves_its_existing_settings_without_a_descriptor")) {
            return;
        }
        let legacy = dir().join("qa-settings.json");
        let _owner = SafetySession::with_settings("qa", Some(&legacy));
        let original = br#"{"appearance":{"look":"light"}}"#;
        std::fs::write(&legacy, original).unwrap();
        assert!(start("qa-settings", &Options::default()).is_err());
        assert_eq!(std::fs::read(legacy).unwrap(), original);
    }

    #[test]
    fn safety_fix1_legacy_owner_reserves_its_missing_settings_without_a_descriptor() {
        if safety_fixture(concat!(module_path!(), "::safety_fix1_legacy_owner_reserves_its_missing_settings_without_a_descriptor")) {
            return;
        }
        let legacy = dir().join("qa-settings.json");
        let _owner = SafetySession::with_settings("qa", Some(&legacy));
        assert!(start("qa-settings", &Options::default()).is_err());
        assert!(!settings_path(&dir(), "qa-settings").exists(), "start reused a legacy owner's settings path");
    }

    #[test]
    fn safety_fix1_pre_rename_session_reserves_its_missing_settings() {
        if safety_fixture(concat!(module_path!(), "::safety_fix1_pre_rename_session_reserves_its_missing_settings")) {
            return;
        }
        let _owner = SafetySession::pre_rename("qa", &dir().join("qa-settings.json"));
        assert!(start("qa-settings", &Options::default()).is_err());
        assert!(!settings_path(&dir(), "qa-settings").exists(), "start reused the pre-rename owner's settings path");
    }

    #[test]
    fn safety_fix2_start_preserves_the_legacy_settings_for_its_own_name() {
        if safety_fixture(concat!(module_path!(), "::safety_fix2_start_preserves_the_legacy_settings_for_its_own_name")) {
            return;
        }
        let legacy = dir().join("qa-settings.json");
        let original = br#"{"appearance":{"look":"light"}}"#;
        std::fs::write(&legacy, original).unwrap();
        let _owner = SafetySession::pre_rename("qa", &legacy);
        assert!(start("qa", &Options::default()).is_err());
        assert_eq!(std::fs::read(&legacy).ok().as_deref(), Some(original.as_slice()), "start removed the pre-rename session's settings");
        assert!(!settings_path(&dir(), "qa").exists());
        assert!(!dir().join("no-sound").exists());
    }

    #[test]
    fn safety_fix1_a_current_settings_owner_allows_its_neighbor() {
        if safety_fixture(concat!(module_path!(), "::safety_fix1_a_current_settings_owner_allows_its_neighbor")) {
            return;
        }
        let _owner = SafetySession::with_settings("qa", Some(&settings_path(&dir(), "qa")));
        assert!(start("qa-settings", &Options::default()).is_err());
        assert!(settings_path(&dir(), "qa-settings").is_file());
    }

    #[test]
    fn safety_fix1_an_unverified_settings_owner_reserves_its_path() {
        if safety_fixture(concat!(module_path!(), "::safety_fix1_an_unverified_settings_owner_reserves_its_path")) {
            return;
        }
        let owner = SafetySession::with_settings("qa", Some(&dir().join("qa-settings.json")));
        UNREADABLE_PROCESS.with(|slot| slot.replace(Some(owner.pid())));
        assert!(start("qa-settings", &Options::default()).is_err());
        assert!(!settings_path(&dir(), "qa-settings").exists());
    }

    #[test]
    fn safety_fix2_unreadable_process_names_keep_the_legacy_path_reserved() {
        if safety_fixture(concat!(module_path!(), "::safety_fix2_unreadable_process_names_keep_the_legacy_path_reserved")) {
            return;
        }
        let original = br#"{"appearance":{"look":"light"}}"#;
        let mut reserved = Vec::new();
        for (name, fields, present) in [("qa", &["comm"][..], true), ("other", &["comm", "status"][..], false)] {
            let adjacent = format!("{name}-settings");
            let legacy = dir().join(format!("{adjacent}.json"));
            if present {
                std::fs::write(&legacy, original).unwrap();
            }
            let owner = SafetySession::with_settings(name, Some(&legacy));
            UNREADABLE_PROCESS_FIELDS.with(|slot| slot.replace(Some((owner.pid(), fields))));
            assert!(start(&adjacent, &Options::default()).is_err());
            UNREADABLE_PROCESS_FIELDS.with(|slot| slot.replace(None));
            let protected = !settings_path(&dir(), &adjacent).exists() && (!present || std::fs::read(&legacy).ok().as_deref() == Some(original.as_slice()));
            reserved.push(protected);
        }
        assert_eq!(reserved, [true, true], "start reused a settings path with an unreadable owner");
    }

    /// The capabilities a session is permitted, and those in effect.
    type Held = (u64, u64);
    /// The desktop's with Put the Desktop First on: `CAP_SYS_NICE`.
    const SYS_NICE: Held = (0x80_0000, 0x80_0000);

    /// `/proc/PID/status` of a session that holds these.
    fn session_status((permitted, effective): Held) -> Vec<u8> {
        format!("Name:\tolo-session\nCapInh:\t{:016x}\nCapPrm:\t{permitted:016x}\nCapEff:\t{effective:016x}\n", 0).into_bytes()
    }

    /// Answers this test's reads of its own sessions with `read`, and shows it
    /// other tests' sessions as other programs: one of those that is starting
    /// or ending can't be verified, and would refuse a start here.
    fn with_own_sessions<T>(mut read: impl FnMut(i32, &str) -> Option<(Vec<u8>, bool)> + 'static, run: impl FnOnce() -> T) -> T {
        with_process_read_override(
            move |pid, field| match field {
                "cmdline" if parent(pid) != Some(std::process::id() as i32) => Some((b"another-program\0".to_vec(), false)),
                _ => read(pid, field),
            },
            run,
        )
    }

    #[test]
    fn desktop_first_screens_start_stop_and_start_again() {
        use std::{
            io::{BufRead as _, BufReader, Write as _},
            os::unix::{fs::PermissionsExt as _, net::UnixListener, process::CommandExt as _},
        };
        if safety_fixture(concat!(module_path!(), "::desktop_first_screens_start_stop_and_start_again")) {
            return;
        }
        // It has the session's name before it says that it is ready, and ends
        // with this test.
        std::fs::write("announcement", "session: WAYLAND_DISPLAY=test OLO_SOCKET=ready.sock\n").unwrap();
        std::fs::write("session-fixture", "#!/bin/bash\nXDG_RUNTIME_DIR=\"$PWD/safety/runtime\" exec -a olo-session /usr/bin/tail --pid=$PPID -n +1 -f announcement\n").unwrap();
        std::fs::set_permissions("session-fixture", std::fs::Permissions::from_mode(0o700)).unwrap();
        START_FIXTURE.with(|fixture| fixture.replace(Some(PathBuf::from("./session-fixture"))));
        START_LIMIT.set(crate::test_wait::HANG_GUARD);
        let listener = UnixListener::bind("ready.sock").unwrap();
        // This test has a process of its own, which ends this thread.
        std::thread::spawn(move || {
            for peer in listener.incoming() {
                let mut peer = BufReader::new(peer.unwrap());
                let mut line = String::new();
                while peer.read_line(&mut line).is_ok_and(|read| read > 0) {
                    let reply = match serde_json::from_str::<Request>(&line).unwrap() {
                        Request::Ping => Reply::Pong { version: "fixture".into() },
                        Request::Outputs => Reply::Outputs { outputs: Vec::new() },
                        Request::ListWindows => Reply::Windows { windows: Vec::new() },
                        other => panic!("unexpected request: {other:?}"),
                    };
                    let _ = writeln!(peer.get_mut(), "{}", serde_json::to_string(&reply).unwrap());
                    line.clear();
                }
            }
        });

        std::fs::copy("/usr/bin/tail", "olo-session").unwrap();
        // Other tests' starts read its environment, so it needs one.
        let desktop = SafetySession(SafetySession::while_testing(Command::new("./olo-session").arg0("olo-session")).env("XDG_RUNTIME_DIR", runtime_dir()).spawn().unwrap());
        let pid = desktop.pid();
        UNREADABLE_PROCESS_FIELDS.with(|slot| slot.replace(Some((pid, &["environ"]))));
        let legacy = dir().join("qa-settings.json");
        let mut outcomes = Vec::new();
        for cmdline in [b"/home/sam/.local/bin/olo-session\0".as_slice(), b"olo-session\0--tty-udev\0"] {
            outcomes.push(with_own_sessions(
                move |candidate, field| match field {
                    "cmdline" if candidate == pid => Some((cmdline.to_vec(), false)),
                    "status" if candidate == pid => Some((session_status(SYS_NICE), false)),
                    _ => None,
                },
                || {
                    let begin = || start("qa", &Options::default()).map(|screen| screen.name);
                    let started = begin();
                    std::fs::write(&legacy, br#"{"appearance":{"look":"light"}}"#).unwrap();
                    let stopped = stop("qa");
                    let cleared = !legacy.exists();
                    let again = begin();
                    (started, stopped, cleared, again, stop("qa"))
                },
            ));
        }
        let worked = (Ok("qa".to_owned()), Ok(()), true, Ok("qa".to_owned()), Ok(()));
        assert_eq!(outcomes, [worked.clone(), worked], "the desktop kept screens from starting");
    }

    #[test]
    fn desktop_first_only_the_desktop_is_passed_over() {
        if safety_fixture(concat!(module_path!(), "::desktop_first_only_the_desktop_is_passed_over")) {
            return;
        }
        const PASSED_OVER: &str = "the screen couldn't be started";
        const UNVERIFIED: &str = "couldn't verify the settings owner";
        const IN_USE: &str = "still uses settings";
        const NOTHING: Held = (0, 0);
        const NET_BIND_SERVICE: Held = (0x400, 0x400);
        struct Case {
            label: &'static str,
            cmdline: &'static [u8],
            cut: bool,
            held: Held,
            /// The PID goes to another process between two looks at it.
            reused: bool,
            refused: &'static [&'static str],
            expected: &'static str,
        }
        let base = Case { label: "", cmdline: b"olo-session\0", cut: false, held: SYS_NICE, reused: false, refused: &["environ"], expected: UNVERIFIED };
        let cases = [
            Case { label: "from the login", expected: PASSED_OVER, ..base },
            Case { label: "through the login's own copy", cmdline: b"olo-session\0--exec\0/home/sam/.local/bin/olo-session\0", expected: PASSED_OVER, ..base },
            Case { label: "restarted for an upgrade", cmdline: b"olo-session\0--tty-udev\0", held: NOTHING, expected: PASSED_OVER, ..base },
            Case { label: "no arguments and no capability", held: NOTHING, ..base },
            Case { label: "the capability permitted and not in effect", held: (SYS_NICE.0, 0), expected: PASSED_OVER, ..base },
            Case { label: "another capability", held: NET_BIND_SERVICE, ..base },
            Case { label: "no arguments, another holder of its PID", reused: true, ..base },
            Case { label: "--tty-udev, another holder of its PID", cmdline: b"olo-session\0--tty-udev\0", reused: true, held: NOTHING, ..base },
            Case { label: "--tty-udev within an argument", cmdline: b"olo-session\0--tty-udev-2\0x--tty-udev\0", held: NOTHING, ..base },
            Case { label: "a screen that names both", cmdline: b"olo-session\0--headless\x001600x1000\0--tty-udev\0", ..base },
            Case { label: "an argument without its end", cmdline: b"olo-session\0--tty-udev", ..base },
            Case { label: "a command line cut short", cmdline: b"olo-session\0--tty-udev\0", cut: true, ..base },
            Case { label: "no command line to read", refused: &["cmdline", "environ"], ..base },
            Case { label: "a capable screen that can be read", refused: &[], expected: IN_USE, ..base },
        ];
        // A start that gets past the check would end the fixture as a stray.
        STRAY_SWEEP.with(|slot| slot.replace(Some(Box::new(|_| ()))));
        let owner = SafetySession::with_settings("qa", Some(&dir().join("qa-settings.json")));
        let pid = owner.pid();
        let mut mismatches = Vec::new();
        for Case { label, cmdline, cut, held, reused, refused, expected } in cases {
            UNREADABLE_PROCESS_FIELDS.with(|slot| slot.replace(Some((pid, refused))));
            let mut looks = 0;
            let result = with_own_sessions(
                move |candidate, field| {
                    if candidate != pid {
                        return None;
                    }
                    match field {
                        "cmdline" => Some((cmdline.to_vec(), cut)),
                        "status" => Some((session_status(held), false)),
                        "stat" if reused => {
                            looks += 1;
                            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
                            let (before, after) = stat.rsplit_once(')').unwrap();
                            let mut fields: Vec<_> = after.split_whitespace().map(str::to_owned).collect();
                            fields[19] = (looks + 1000).to_string();
                            Some((format!("{before}) {}", fields.join(" ")).into_bytes(), false))
                        }
                        _ => None,
                    }
                },
                || start("qa", &Options::default()).map(|screen| screen.name),
            );
            if !result.as_ref().is_err_and(|error| error.contains(expected)) {
                mismatches.push(format!("{label}: {result:?}, expected {expected:?}"));
            }
        }
        UNREADABLE_PROCESS_FIELDS.with(|slot| slot.replace(None));
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    #[test]
    fn safety_start_reads_readiness_from_the_log_it_opened() {
        use std::io::Write as _;
        let dir = crate::test_dir::new("screen-startup-log-");
        let path = dir.path().join("qa.log");
        let mut log = open_startup_log(&path).unwrap();
        writeln!(log, "session: WAYLAND_DISPLAY=real OLO_SOCKET=real.sock").unwrap();
        write!(log, "incomplete").unwrap();
        std::fs::rename(&path, dir.path().join("started.log")).unwrap();
        std::fs::write(&path, "session: WAYLAND_DISPLAY=other OLO_SOCKET=other.sock\n").unwrap();
        let text = read_startup_log(&log).unwrap();
        assert_eq!(text.lines().find_map(sockets), Some(("real".into(), "real.sock".into())));
        assert!(!text.contains("incomplete"));
    }

    #[test]
    fn safety_start_rejects_oversized_personal_settings() {
        if safety_fixture(concat!(module_path!(), "::safety_start_rejects_oversized_personal_settings")) {
            return;
        }
        let config = config_path();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::create_dir(&config).unwrap();
        assert!(read_personal_settings().is_none());
        std::fs::remove_dir(&config).unwrap();
        let mut bytes = br#"{"wheel_speed": 99.0}"#.to_vec();
        bytes.resize(2 << 20, b' ');
        std::fs::write(config, bytes).unwrap();
        assert!(start("qa", &Options::default()).is_err());
        let generated = std::fs::read(dir().join("qa-settings.conf")).or_else(|_| std::fs::read(dir().join("qa-settings.json"))).unwrap();
        let settings: Settings = serde_json::from_slice(&generated).unwrap();
        assert_eq!(settings.wheel_speed, Settings::default().wheel_speed, "start loaded the oversized personal settings");
    }

    #[test]
    fn safety_sweep_preserves_a_running_recorders_frames_during_an_unavailable_read() {
        if safety_fixture(concat!(module_path!(), "::safety_sweep_preserves_a_running_recorders_frames_during_an_unavailable_read")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        std::fs::create_dir_all(crate::history::dir("qa")).unwrap();
        let recorder = take_recorder_lock("qa").unwrap();
        let frame = recorder_frame("qa");
        std::fs::create_dir_all(frame.parent().unwrap()).unwrap();
        let part = frame.with_extension("rgba.part");
        for path in [&frame, &part] {
            std::fs::write(path, b"frame").unwrap();
        }
        UNREADABLE_PROCESS.with(|slot| slot.replace(Some(session.pid())));
        let _life = lock_lifecycle_in(&dir(), "starting").unwrap();
        sweep_recorder_frames(&dir(), "starting");
        UNREADABLE_PROCESS.with(|slot| slot.replace(None));
        assert!(frame.is_file() && part.is_file(), "an unverified observation erased the recorder's files");
        drop(session);
        sweep_recorder_frames(&dir(), "starting");
        assert!(frame.is_file() && part.is_file(), "a sweep erased the frames while the recorder lock was held");
        drop(recorder);
        sweep_recorder_frames(&dir(), "starting");
        assert!(!frame.exists() && !part.exists(), "a stopped recorder's files were left behind");
    }

    #[test]
    fn safety_fix1_sweep_cleans_frames_without_a_history_directory() {
        if safety_fixture(concat!(module_path!(), "::safety_fix1_sweep_cleans_frames_without_a_history_directory")) {
            return;
        }
        let frame = recorder_frame("qa");
        let part = frame.with_extension("rgba.part");
        std::fs::create_dir_all(frame.parent().unwrap()).unwrap();
        std::fs::write(&frame, b"frame").unwrap();
        std::fs::write(&part, b"frame").unwrap();
        let state = crate::history::dir("qa");
        std::fs::write(&state, b"not a directory").unwrap();
        let _life = lock_lifecycle_in(&dir(), "starting").unwrap();
        sweep_recorder_frames(&dir(), "starting");
        assert!(frame.is_file() && part.is_file(), "an invalid history path was treated as absent");
        std::fs::remove_file(state).unwrap();
        sweep_recorder_frames(&dir(), "starting");
        assert!(!frame.exists() && !part.exists(), "the stopped screen's orphan frames remained");
    }

    #[test]
    fn safety_fix2_sweep_and_clear_keep_frames_when_the_history_link_is_dangling() {
        use std::os::unix::fs::symlink;
        if safety_fixture(concat!(module_path!(), "::safety_fix2_sweep_and_clear_keep_frames_when_the_history_link_is_dangling")) {
            return;
        }
        let history = crate::history::root_dir();
        let target = history.with_file_name("linked-history");
        let moved = history.with_file_name("moved-history");
        std::fs::rename(&history, &target).unwrap();
        symlink(target.file_name().unwrap(), &history).unwrap();
        std::fs::create_dir(history.join("qa")).unwrap();
        let recorder = take_recorder_lock("qa").unwrap();
        std::fs::rename(&target, &moved).unwrap();

        let frame = recorder_frame("qa");
        let part = frame.with_extension("rgba.part");
        std::fs::create_dir_all(frame.parent().unwrap()).unwrap();
        let put_frames = || {
            std::fs::write(&frame, b"frame").unwrap();
            std::fs::write(&part, b"frame").unwrap();
        };
        let both_present = || frame.is_file() && part.is_file();
        let _life = lock_lifecycle_in(&dir(), "starting").unwrap();
        put_frames();
        sweep_recorder_frames(&dir(), "starting");
        let sweep_preserved = both_present();
        put_frames();
        let clear_refused = clear_history_if_stopped_in(&dir(), &history, "qa").is_err();
        assert_eq!((sweep_preserved, clear_refused, both_present()), (true, true, true));

        std::fs::rename(&moved, &target).unwrap();
        sweep_recorder_frames(&dir(), "starting");
        assert!(both_present(), "the recorder still owns the frames after the link resolves");
        drop(recorder);
        sweep_recorder_frames(&dir(), "starting");
        assert!(!frame.exists() && !part.exists());
    }

    #[test]
    fn safety_fix1_recorder_can_confirm_exit_with_a_corrupt_descriptor() {
        if safety_fixture(concat!(module_path!(), "::safety_fix1_recorder_can_confirm_exit_with_a_corrupt_descriptor")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        let binding = RecorderBinding::open("qa").unwrap();
        std::fs::write(dir().join("qa.json"), b"{").unwrap();
        assert_eq!(binding.presence(), SessionPresence::Unverified);
        drop(session);
        assert_eq!(binding.presence(), SessionPresence::Gone);
    }

    #[test]
    fn safety_fix1_start_fixture_rejects_a_foreign_child_marker() {
        let test = "screens::tests::safety_fix1_start_fixture_rejects_a_foreign_child_marker";
        let scratch = crate::test_dir::new("screen-foreign-marker-");
        if olo_kit::lint::own_program_with(test, |cmd| {
            cmd.current_dir(scratch.path()).env("TMPDIR", scratch.path()).env("XDG_CONFIG_HOME", scratch.path().join("config"));
        })
        .is_some()
        {
            return;
        }
        let result = std::panic::catch_unwind(|| safety_fixture(concat!(module_path!(), "::safety_fix1_start_fixture_rejects_a_foreign_child_marker")));
        assert!(result.is_err());
        assert!(!Path::new("screens").exists());
    }

    #[test]
    fn stop_mid_exec_proc_reader_marks_full_final_reads_and_bounds_memory() {
        use std::os::unix::ffi::OsStringExt as _;
        let folder = crate::test_dir::new("screen-proc-");
        let path = folder.path().join(std::ffi::OsString::from_vec(b"proc-\xff".to_vec()));
        let file = std::fs::File::create(&path).unwrap();
        for (len, returned, cut) in [
            (0, 0, false),
            (128 * 1024 - 1, 128 * 1024 - 1, false),
            (128 * 1024, 128 * 1024, false),
            (128 * 1024 + 1, 128 * 1024 + 1, false),
            (256 * 1024, 256 * 1024, false),
            (16 * 1024 * 1024, 16 * 1024 * 1024, true),
            (16 * 1024 * 1024 + 1, 16 * 1024 * 1024, true),
        ] {
            file.set_len(len as u64).unwrap();
            let (bytes, may_be_cut) = read_proc_file(&path).unwrap();
            assert_eq!((bytes.len(), may_be_cut), (returned, cut), "file length {len}");
            assert!(bytes.iter().all(|&byte| byte == 0));
        }
    }

    #[test]
    fn stop_mid_exec_exact_boundary_environment_allows_unrelated_settings() {
        use std::os::unix::process::CommandExt as _;
        const ENV_BYTES: usize = 128 * 1024;
        let folder = crate::test_dir::new("screen-proc-boundary-");
        let runtime = folder.path().join("olo-screens");
        std::fs::create_dir(&runtime).unwrap();
        let pad_a = "a".repeat(64 * 1024);
        let pad_b = "b".repeat(ENV_BYTES - pad_a.len() - b"PAD_A=\0PAD_B=\0".len());
        let session = SafetySession(Command::new("/usr/bin/sleep").arg0("olo-session").arg("30").env_clear().env("PAD_A", pad_a).env("PAD_B", pad_b).spawn().unwrap());
        let pid = session.pid();
        session.wait_ready(|| std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| env.len() == ENV_BYTES && env.ends_with(&[0])));
        let ticks = proc_start_ticks(pid).unwrap();
        let presence = session_presence(&runtime, pid, "qa", Some(ticks));
        let claim = legacy_settings_claim("qa", &runtime.join("qa-settings.json"), pid, Some(ticks));
        assert_eq!((presence, claim.ok()), (SessionPresence::Gone, Some(false)));
    }

    #[test]
    fn stop_mid_exec_classifies_process_observations() {
        if safety_fixture(concat!(module_path!(), "::stop_mid_exec_classifies_process_observations")) {
            return;
        }
        use SessionPresence::*;
        let session = SafetySession::new("qa");
        let pid = session.pid();
        let ticks = proc_start_ticks(pid).unwrap();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let with_flags = |flags: &str| {
            let (before, after) = stat.rsplit_once(')').unwrap();
            let mut fields: Vec<_> = after.split_whitespace().collect();
            fields[6] = flags;
            format!("{before}) {}", fields.join(" ")).into_bytes()
        };
        let kernel_stat = with_flags("2097152");
        let bad_flags = with_flags("bad");
        let matching = fixture_environment(b"OLO_SCREEN=qa\0", &runtime_dir());
        let foreign = fixture_environment(b"OLO_SCREEN=other\0", &runtime_dir());
        let legacy = fixture_environment(b"TABULA_SCREEN=qa\0", &runtime_dir());
        let wrong_runtime = fixture_environment(b"OLO_SCREEN=qa\0", Path::new("/nonexistent-screen-runtime"));
        let mut partial = matching.clone();
        partial.pop();
        type Case<'a> = (&'a str, &'a [u8], Vec<u8>, bool, Option<Vec<u8>>, SessionPresence);
        let cases: Vec<Case<'_>> = vec![
            ("complete", b"olo-session\0", matching.clone(), false, None, Running),
            ("short argv0", b"olo-sess", matching.clone(), false, None, Unverified),
            ("empty argv0", b"\0", matching.clone(), false, None, Unverified),
            ("other program", b"other-program\0", matching.clone(), false, None, Gone),
            ("empty cmdline", b"", matching.clone(), false, None, Unverified),
            ("kernel thread", b"", vec![], false, Some(kernel_stat), Gone),
            ("unknown flags", b"", vec![], false, Some(bad_flags), Unverified),
            ("cut foreign", b"olo-session\0", foreign.clone(), true, None, Unverified),
            ("partial runtime", b"olo-session\0", partial, false, None, Unverified),
            ("cut matching", b"olo-session\0", matching.clone(), true, None, Running),
            ("cut with no runtime", b"olo-session\0", b"OLO_SCREEN=qa\0".to_vec(), true, None, Unverified),
            ("cut legacy only", b"olo-session\0", legacy.clone(), true, None, Unverified),
            ("cut legacy preferred", b"tabula-session\0", legacy.clone(), true, None, Running),
            ("cut current only", b"tabula-session\0", matching.clone(), true, None, Unverified),
            ("cut preferred foreign", b"olo-session\0", fixture_environment(b"TABULA_SCREEN=qa\0OLO_SCREEN=other\0", &runtime_dir()), true, None, Unverified),
            ("complete fallback", b"olo-session\0", legacy.clone(), false, None, Running),
            ("complete legacy", b"tabula-session\0", legacy, false, None, Running),
            ("complete foreign", b"olo-session\0", foreign, false, None, Gone),
            ("wrong runtime", b"olo-session\0", wrong_runtime, false, None, Gone),
            ("complete without marker", b"olo-session\0", b"PATH=/usr/bin\0".to_vec(), false, None, Gone),
            ("cut without marker", b"olo-session\0", b"PATH=/usr/bin\0".to_vec(), true, None, Unverified),
            ("empty environment", b"olo-session\0", vec![], false, None, Unverified),
            ("unterminated environment", b"olo-session\0", b"PATH=/usr/bin".to_vec(), false, None, Unverified),
            ("complete empty marker", b"olo-session\0", b"OLO_SCREEN=\0".to_vec(), false, None, Gone),
            ("cut empty marker", b"olo-session\0", b"OLO_SCREEN=\0".to_vec(), true, None, Unverified),
        ];
        let mut mismatches = Vec::new();
        for (label, cmdline, environ, cut, stat_override, expected) in cases {
            let actual = with_process_read_override(
                move |candidate, field| {
                    if candidate != pid {
                        return None;
                    }
                    match field {
                        "stat" => stat_override.clone().map(|bytes| (bytes, false)),
                        "cmdline" => Some((cmdline.to_vec(), false)),
                        "environ" => Some((environ.clone(), cut)),
                        _ => None,
                    }
                },
                || session_presence(&dir(), pid, "qa", Some(ticks)),
            );
            if actual != expected {
                mismatches.push(format!("{label}: {actual:?}, expected {expected:?}"));
            }
        }
        assert_eq!(session_presence(&dir(), pid, "qa", Some(ticks + 1)), Gone);
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn stop_mid_exec_complete_non_screen_environment_retires_legacy_descriptor() {
        if safety_fixture(concat!(module_path!(), "::stop_mid_exec_complete_non_screen_environment_retires_legacy_descriptor")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        let pid = session.pid();
        let PidfdOpen::Opened(pinned) = open_pidfd(pid) else { panic!("fixture pidfd") };
        let stopped = with_process_read_override(
            move |candidate, field| (candidate == pid && field == "environ").then(|| (b"PATH=/usr/bin\0".to_vec(), false)),
            || matches!(inspect_screen_in(&dir(), "qa"), InspectScreen::Stopped),
        );
        assert_eq!((stopped, !pidfd_is_exited(&pinned)), (true, true));
    }

    #[test]
    fn stop_mid_exec_preserves_live_descriptor_settings_and_owner() {
        if safety_fixture(concat!(module_path!(), "::stop_mid_exec_preserves_live_descriptor_settings_and_owner")) {
            return;
        }
        let mut results = Vec::new();
        for (field, prefix, cut) in
            [("cmdline", b"/bin/olo-sess".to_vec(), false), ("environ", b"OLO_SCREEN=other\0".to_vec(), true), ("environ", b"OLO_SCREEN=qa\0XDG_RUNTIME_DIR=/incomplete".to_vec(), false)]
        {
            let session = SafetySession::new("qa");
            let pid = session.pid();
            let PidfdOpen::Opened(pinned) = open_pidfd(pid) else { panic!("fixture pidfd") };
            let descriptor = session.publish("qa");
            let settings = settings_path(&dir(), "qa");
            let owner = dir().join("qa.owner.json");
            std::fs::write(&settings, b"settings").unwrap();
            std::fs::write(&owner, br#"{"block_id":"owner"}"#).unwrap();
            let mut reads = 0;
            let result = with_process_read_override(
                move |candidate, read_field| {
                    if candidate != pid || read_field != field {
                        return None;
                    }
                    reads += 1;
                    (reads > 1).then(|| (prefix.clone(), cut))
                },
                || stop_if_expected_in(&dir(), &crate::history::root_dir(), "qa", Some(1000), None),
            );
            results.push((
                result.is_err(),
                std::fs::read(dir().join("qa.json")).ok().as_deref() == Some(descriptor.as_slice()),
                std::fs::read(&settings).ok().as_deref() == Some(b"settings"),
                std::fs::read(&owner).ok().as_deref() == Some(br#"{"block_id":"owner"}"#.as_slice()),
                !pidfd_is_exited(&pinned),
            ));
        }
        assert_eq!(results, [(true, true, true, true, true); 3]);
    }

    #[test]
    fn stop_mid_exec_guards_and_legacy_settings_refuse_an_unverified_session() {
        if safety_fixture(concat!(module_path!(), "::stop_mid_exec_guards_and_legacy_settings_refuse_an_unverified_session")) {
            return;
        }
        let legacy = dir().join("qa-settings.json");
        let session = SafetySession::with_settings("qa", Some(&legacy));
        let pid = session.pid();
        let descriptor = session.publish("qa");
        let path = dir().join("qa.json");
        let state = crate::history::root_dir();
        let history = state.join("qa");
        std::fs::create_dir_all(&history).unwrap();
        let action = br#"{"at":148,"kind":"click"}"#;
        std::fs::write(history.join("screen.json"), b"{}").unwrap();
        std::fs::write(history.join("actions.jsonl"), [action.as_slice(), b"\n"].concat()).unwrap();
        std::fs::write(&legacy, br#"{"appearance":{"look":"light"}}"#).unwrap();
        let binding = RecorderBinding::open("qa").unwrap();
        let (inspected, recorder, stray, listed, preserved, archive, clear, delete) = with_process_read_override(
            move |candidate, field| (candidate == pid && field == "environ").then(|| (b"OLO_SCREEN=other\0".to_vec(), true)),
            || {
                let inspected = matches!(inspect_screen_in(&dir(), "qa"), InspectScreen::Error(_));
                let recorder = binding.presence() == SessionPresence::Unverified;
                let candidate = StrayCandidate { pid, name: "qa".into(), start_ticks: proc_start_ticks(pid) };
                let stray = pin_stray(&dir(), &candidate, true).is_err();
                let listed = list_in(&dir()).is_empty();
                let preserved = std::fs::read(&path).ok().as_deref() == Some(descriptor.as_slice());
                // Restore only our fixture descriptor between destructive guard controls.
                std::fs::write(&path, &descriptor).unwrap();
                let archive = archive("qa", true).is_err();
                let clear_result = clear_history_if_stopped_expected_in(&dir(), &state, "qa", Some(0), None);
                let clear = clear_result.is_err() && history.join("actions.jsonl").is_file();
                std::fs::write(history.join("actions.jsonl"), [action.as_slice(), b"\n"].concat()).unwrap();
                let delete_result = delete_if_stopped_expected_in(&dir(), &state, "qa", Some(0), None);
                let delete = delete_result.is_err() && history.join("actions.jsonl").is_file();
                (inspected, recorder, stray, listed, preserved, archive, clear, delete)
            },
        );
        let partial = fixture_environment(b"OLO_SCREEN=qa\0", &runtime_dir());
        let legacy_refused = with_process_read_override(
            move |candidate, field| (candidate == pid && field == "environ").then(|| (partial.clone(), true)),
            || legacy_settings_claim("qa", &legacy, pid, proc_start_ticks(pid)).is_err(),
        );
        assert_eq!((inspected, recorder, stray, listed, preserved, archive, clear, delete, legacy_refused), (true, true, true, true, true, true, true, true, true));
    }

    #[test]
    fn safety_recorder_resumes_only_with_its_original_launch() {
        if safety_fixture(concat!(module_path!(), "::safety_recorder_resumes_only_with_its_original_launch")) {
            return;
        }
        let session = SafetySession::new("qa");
        session.publish("qa");
        let binding = RecorderBinding::open("qa").unwrap();
        UNREADABLE_PROCESS.with(|slot| slot.replace(Some(session.pid())));
        assert_eq!(binding.presence(), SessionPresence::Unverified);
        UNREADABLE_PROCESS.with(|slot| slot.replace(None));
        assert_eq!(binding.presence(), SessionPresence::Running);
        let mut other = read_screen_descriptor(&dir(), "qa").unwrap().unwrap();
        other.screen.launch_token = Some([1; 16]);
        std::fs::write(dir().join("qa.json"), serde_json::to_vec(&other).unwrap()).unwrap();
        assert_eq!(binding.presence(), SessionPresence::Gone);
    }

    #[test]
    fn safety_stray_cleanup_rejects_a_changed_process_identity() {
        if safety_fixture(concat!(module_path!(), "::safety_stray_cleanup_rejects_a_changed_process_identity")) {
            return;
        }
        let session = SafetySession::new("stray");
        // The scan's observation of this PID is older than the verification.
        STRAY_CANDIDATES.with(|slot| {
            slot.replace(Some(vec![StrayCandidate { pid: session.pid(), name: "stray".into(), start_ticks: proc_start_ticks(session.pid()).map(|ticks| ticks + 1) }]));
        });
        END_SESSIONS.with(|slot| {
            slot.replace(Some(Box::new(|pids| assert!(pids.is_empty(), "cleanup selected a PID without the scan's identity"))));
        });
        let _life = lock_lifecycle_in(&dir(), "stray").unwrap();
        end_strays(&dir(), "stray").unwrap();
        STRAY_CANDIDATES.with(|slot| {
            slot.replace(Some(vec![StrayCandidate { pid: session.pid(), name: "stray".into(), start_ticks: None }]));
        });
        END_SESSIONS.with(|slot| slot.replace(Some(Box::new(|_| panic!("cleanup ran without verified start ticks")))));
        assert!(end_strays(&dir(), "stray").is_err());
        END_SESSIONS.with(|slot| slot.replace(None));
    }

    #[test]
    fn capture_fix1_stray_cleanup_leaves_a_listed_screen_unlocked() {
        use std::os::unix::process::CommandExt as _;
        let runtime = crate::test_dir::new("stray-locks-");
        let dir = runtime.path().join("olo-screens");
        std::fs::create_dir(&dir).unwrap();
        let spawn = |name: &str| std::process::Command::new("/usr/bin/sleep").arg0("olo-session").arg("30").env("OLO_SCREEN", name).env("XDG_RUNTIME_DIR", runtime.path()).spawn().unwrap();
        let mut listed = spawn("listed");
        let mut stray = spawn("stray");
        let listed_pid = listed.id() as i32;
        let stray_pid = stray.id() as i32;
        let outcome = std::panic::catch_unwind(|| {
            let until = Instant::now() + Duration::from_secs(3);
            while !is_screen_session_alive_in(&dir, listed_pid, "listed", None) || !is_screen_session_alive_in(&dir, stray_pid, "stray", None) {
                assert!(Instant::now() < until, "fixture sessions were not visible");
                std::thread::sleep(Duration::from_millis(5));
            }
            let descriptor = serde_json::json!({
                "name": "listed", "wayland_display": "test", "olo_socket": "test.sock",
                "pid": listed_pid, "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 1000
            });
            std::fs::write(dir.join("listed.json"), serde_json::to_vec(&descriptor).unwrap()).unwrap();
            STRAY_CANDIDATES.with(|slot| {
                slot.replace(Some(vec![
                    StrayCandidate { pid: listed_pid, name: "listed".to_owned(), start_ticks: proc_start_ticks(listed_pid) },
                    StrayCandidate { pid: stray_pid, name: "stray".to_owned(), start_ticks: proc_start_ticks(stray_pid) },
                ]));
            });
            let inspected = dir.clone();
            END_SESSIONS.with(|slot| {
                slot.replace(Some(Box::new(move |pids| {
                    assert_eq!(pids, [stray_pid]);
                    assert!(try_lock_lifecycle_in(&inspected, "stray").is_err(), "the stray was not protected");
                    assert!(try_lock_lifecycle_in(&inspected, "listed").is_ok(), "stray cleanup held the listed screen's lock");
                })));
            });
            let _life = lock_lifecycle_in(&dir, "starting").unwrap();
            end_strays(&dir, "starting").unwrap();
        });
        for child in [&mut listed, &mut stray] {
            let _ = child.kill();
            let _ = child.wait();
        }
        outcome.unwrap();
    }

    pub(super) fn record_stray_sweep(name: &str) -> bool {
        STRAY_SWEEP.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(record) = slot.as_mut() {
                record(name);
                true
            } else {
                false
            }
        })
    }

    pub(super) fn overridden_process_read(pid: i32, field: &str) -> Option<(Vec<u8>, bool)> {
        PROCESS_READ_OVERRIDE.with(|slot| slot.borrow_mut().as_mut().and_then(|read| read(pid, field)))
    }

    fn with_process_read_override<T>(read: impl FnMut(i32, &str) -> Option<(Vec<u8>, bool)> + 'static, run: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                PROCESS_READ_OVERRIDE.with(|slot| {
                    slot.replace(None);
                });
            }
        }
        PROCESS_READ_OVERRIDE.with(|slot| assert!(slot.replace(Some(Box::new(read))).is_none()));
        let _reset = Reset;
        run()
    }

    fn fixture_environment(marker: &[u8], runtime: &Path) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt as _;
        [marker, b"XDG_RUNTIME_DIR=", runtime.as_os_str().as_bytes(), b"\0"].concat()
    }

    pub(super) fn before_process_read(pid: i32, field: &str) -> std::io::Result<()> {
        let unreadable = field == "stat" && UNREADABLE_PROCESS.with(|slot| *slot.borrow() == Some(pid));
        let injected = UNREADABLE_PROCESS_FIELDS.with(|slot| slot.borrow().is_some_and(|(owner, fields)| pid == owner && fields.contains(&field)));
        if unreadable || injected {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    #[test]
    fn capture_cluster_invalid_start_does_not_run_cleanup() {
        if crate::private_test_process(concat!(module_path!(), "::capture_cluster_invalid_start_does_not_run_cleanup"), "invalid-screen-start-") {
            return;
        }
        keep_in_test_folders("screens".into());
        let invalid = Options { width: 1, ..Options::default() };
        STRAY_SWEEP.with(|slot| {
            slot.replace(Some(Box::new(|_| panic!("invalid Start reached session cleanup"))));
        });
        let result = start("invalid-capture-fixture", &invalid);
        assert!(result.unwrap_err().contains("isn't a size"));
        let checked = std::rc::Rc::new(std::cell::Cell::new(false));
        let checked_in_sweep = checked.clone();
        STRAY_SWEEP.with(|slot| {
            slot.replace(Some(Box::new(move |name| {
                assert!(try_lock_lifecycle_in(&dir(), name).is_err(), "valid Start reached cleanup without holding its lifecycle lock");
                checked_in_sweep.set(true);
            })));
        });
        START_FIXTURE.with(|slot| slot.replace(Some(PathBuf::from("./missing-session-fixture"))));
        assert!(start("valid-capture-fixture", &Options::default()).is_err());
        assert!(checked.get());
    }

    #[test]
    fn capture_cluster_identity_preserves_runtime_path_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let runtime = Path::new(std::ffi::OsStr::from_bytes(b"/fixture/runtime-\xff"));
        assert!(listed_in(b"XDG_RUNTIME_DIR=/fixture/runtime-\xff\0", runtime));
    }

    #[test]
    fn capture_cluster_keeps_an_unverified_descriptor() {
        let dir = crate::test_dir::new("unverified-screen-");
        let path = dir.path().join("qa.json");
        let pid = std::process::id() as i32;
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "name": "qa", "wayland_display": "test", "olo_socket": "test.sock",
                "pid": pid, "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 1000
            }))
            .unwrap(),
        )
        .unwrap();
        UNREADABLE_PROCESS.with(|slot| slot.replace(Some(pid)));
        let inspected = inspect_screen_in(dir.path(), "qa");
        let listed = list_in(dir.path());
        UNREADABLE_PROCESS.with(|slot| slot.replace(None));
        assert!(matches!(inspected, InspectScreen::Error(_)));
        assert!(listed.is_empty());
        assert!(path.is_file(), "listing removed an unverified descriptor");
    }

    #[test]
    fn capture_cluster_saved_options_replace_the_file() {
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;
        if crate::private_test_process(concat!(module_path!(), "::capture_cluster_saved_options_replace_the_file"), "atomic-screen-options-") {
            return;
        }
        keep_in_test_folders("screens".into());
        let old = Options::default();
        let new = Options { width: 800, ..old.clone() };
        keep("qa", &old);
        let path = crate::history::dir("qa").join("screen.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let mut original = std::fs::File::open(&path).unwrap();
        keep("qa", &new);
        let mut held = Vec::new();
        original.read_to_end(&mut held).unwrap();
        assert_eq!(serde_json::from_slice::<Options>(&held).unwrap(), old, "an open reader saw modified options");
        assert_eq!(kept("qa"), Some(new), "the saved options did not change");
    }

    pub(super) fn start_fixture_program() -> Option<PathBuf> {
        START_FIXTURE.with(|fixture| fixture.borrow().clone())
    }

    pub(super) fn start_fixture_deadline(until: Instant) -> Instant {
        if start_fixture_program().is_some() { Instant::now() + START_LIMIT.get() } else { until }
    }

    pub(super) fn remember_start_child(pid: i32) {
        if start_fixture_program().is_some() {
            START_CHILD.with(|child| child.replace(Some(open_pidfd(pid))));
        }
    }

    pub(super) fn before_dead_cleanup(path: &Path) {
        if let Some(hook) = DEAD_CLEANUP.with(|hook| hook.take()) {
            hook(path);
        }
    }

    #[test]
    fn deadlines_list_leaves_a_descriptor_published_during_cleanup() {
        let dir = crate::test_dir::new("list-replacement-");
        let path = dir.path().join("qa.json");
        let mut disk: ScreenOnDisk = serde_json::from_value(serde_json::json!({
            "name": "qa", "wayland_display": "test", "olo_socket": "test.sock",
            "pid": 0, "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 1000
        }))
        .unwrap();
        disk.screen.launch_token = Some([1; 16]);
        std::fs::write(&path, serde_json::to_vec(&disk).unwrap()).unwrap();
        disk.screen.launch_token = Some([2; 16]);
        let bytes = serde_json::to_vec(&disk).unwrap();
        DEAD_CLEANUP.with(|hook| {
            hook.replace(Some(Box::new(move |path| olo_protocol::updates::write_atomic(path, &bytes).unwrap())));
        });
        assert!(list_in(dir.path()).is_empty());
        let published: Option<ScreenOnDisk> = std::fs::read(path).ok().and_then(|data| serde_json::from_slice(&data).ok());
        assert_eq!(published.map(|d| d.screen.launch_identity()), Some(disk.screen.launch_identity()), "inventory removed the replacement descriptor");
    }

    #[test]
    fn deadlines_failed_start_does_not_leave_its_child_running() {
        use crate::test_wait::HANG_GUARD;
        use std::{
            io::{BufRead as _, BufReader, Write as _},
            os::unix::{fs::PermissionsExt as _, net::UnixListener},
        };
        if crate::private_test_process(concat!(module_path!(), "::deadlines_failed_start_does_not_leave_its_child_running"), "start-rollback-") {
            return;
        }
        keep_in_test_folders("screens".into());
        std::fs::create_dir_all(dir()).unwrap();
        let mut outcomes = Vec::new();
        for publish in [false, true] {
            let script = PathBuf::from("./session-fixture");
            let announce = if publish { "printf '%s\n' 'session: WAYLAND_DISPLAY=test OLO_SOCKET=ready.sock'\n" } else { "" };
            std::fs::write(&script, format!("#!/bin/sh\n{announce}exec /usr/bin/tail --pid=$PPID -f /dev/null\n")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            START_FIXTURE.with(|fixture| fixture.replace(Some(script)));
            let server = publish.then(|| {
                // Only the missing announcement needs a short startup deadline.
                START_LIMIT.set(HANG_GUARD);
                let listener = UnixListener::bind("ready.sock").unwrap();
                listener.set_nonblocking(true).unwrap();
                std::thread::spawn(move || {
                    let until = Instant::now() + HANG_GUARD;
                    for ready in [true, false] {
                        let peer = loop {
                            if let Ok((peer, _)) = listener.accept() {
                                break peer;
                            }
                            assert!(Instant::now() < until, "the startup fixture got no request");
                            std::thread::sleep(Duration::from_millis(10));
                        };
                        peer.set_read_timeout(Some(HANG_GUARD)).unwrap();
                        let mut peer = BufReader::new(peer);
                        let mut line = String::new();
                        peer.read_line(&mut line).unwrap();
                        let request: Request = serde_json::from_str(&line).unwrap();
                        let reply = match request {
                            Request::Ping if ready => Reply::Pong { version: "fixture".into() },
                            Request::Outputs if !ready => {
                                std::fs::create_dir(dir().join("unpublished.json")).unwrap();
                                Reply::Outputs { outputs: Vec::new() }
                            }
                            other => panic!("unexpected startup request: {other:?}"),
                        };
                        writeln!(peer.get_mut(), "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                    }
                })
            });
            let result = start(if publish { "unpublished" } else { "no-announcement" }, &Options::default());
            let Some(PidfdOpen::Opened(child)) = START_CHILD.with(|child| child.take()) else { panic!("no fixture child") };
            let ended = pidfd_is_exited(&child);
            if !ended {
                signal_and_wait_pidfd(&child, libc::SIGKILL, Duration::from_secs(2));
            }
            if let Some(server) = server {
                server.join().unwrap();
            }
            let error = result.unwrap_err();
            if publish {
                // The directory at unpublished.json must be what stopped publication.
                assert_eq!(error, std::io::Error::from_raw_os_error(libc::EISDIR).to_string());
            } else {
                assert!(error.contains("didn't start"), "{error}");
            }
            outcomes.push(ended);
        }
        assert_eq!(outcomes, [true, true], "startup left its unpublished child running");
    }

    #[test]
    fn deadlines_fix1_start_rejects_a_leader_that_exits_after_announcement() {
        use std::{
            io::{BufRead as _, BufReader, Write as _},
            os::unix::{fs::PermissionsExt as _, net::UnixListener},
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };
        if crate::private_test_process(concat!(module_path!(), "::deadlines_fix1_start_rejects_a_leader_that_exits_after_announcement"), "start-exited-") {
            return;
        }
        keep_in_test_folders("screens".into());
        std::fs::create_dir_all(dir()).unwrap();
        let mut outcomes = Vec::new();
        let mut history = Vec::new();
        let archived_options = Options { width: 1000, height: 700, scale: 1.5, sound: true };
        for (name, exit_during_ping, archived) in [("exit-ping", true, false), ("exit-outputs", false, false), ("restart-archived", false, true)] {
            if archived {
                keep(name, &archived_options);
                crate::history::set_archived(name, true).unwrap();
                assert_eq!(kept(name), Some(archived_options.clone()));
                assert!(all().contains(&(name.into(), State::Archived)));
            }
            let socket = format!("{name}.sock");
            let members = format!("{name}.pids");
            let script = PathBuf::from(format!("./{name}-fixture"));
            std::fs::write(&script, format!("#!/bin/sh\n/usr/bin/sleep 30 &\nprintf '%s %s\\n' \"$$\" \"$!\" > {members}\nprintf '%s\\n' 'session: WAYLAND_DISPLAY=test OLO_SOCKET={socket}'\nwait\n"))
                .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            START_FIXTURE.with(|fixture| fixture.replace(Some(script)));
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let done = Arc::new(AtomicBool::new(false));
            let server_done = done.clone();
            let server = std::thread::spawn(move || {
                let until = Instant::now() + Duration::from_secs(8);
                let mut pings = 0;
                let mut descendant = None;
                while !server_done.load(Ordering::Acquire) && Instant::now() < until {
                    let Ok((peer, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    let mut peer = BufReader::new(peer);
                    let mut line = String::new();
                    peer.read_line(&mut line).unwrap();
                    let request: Request = serde_json::from_str(&line).unwrap();
                    let is_ping = matches!(request, Request::Ping);
                    if is_ping {
                        pings += 1;
                    }
                    if is_ping == exit_during_ping && descendant.is_none() {
                        let members = std::fs::read_to_string(&members).unwrap();
                        let mut pids = members.split_whitespace().map(|p| p.parse::<i32>().unwrap());
                        let (leader, member) = (pids.next().unwrap(), pids.next().unwrap());
                        assert_eq!(unsafe { libc::getpgid(member) }, leader);
                        let PidfdOpen::Opened(leader) = open_pidfd(leader) else { panic!("no startup fixture leader") };
                        let PidfdOpen::Opened(member) = open_pidfd(member) else { panic!("no startup fixture member") };
                        assert!(signal_and_wait_pidfd(&leader, libc::SIGTERM, Duration::from_secs(2)));
                        descendant = Some(member);
                    }
                    let reply = match request {
                        Request::Ping if exit_during_ping && pings == 1 => Reply::Error { message: "fixture asks for a retry".into() },
                        Request::Ping => Reply::Pong { version: "fixture".into() },
                        Request::Outputs => Reply::Outputs { outputs: Vec::new() },
                        other => panic!("unexpected startup request: {other:?}"),
                    };
                    writeln!(peer.get_mut(), "{}", serde_json::to_string(&reply).unwrap()).unwrap();
                }
                (pings, descendant.unwrap())
            });
            let started = start(name, &Options::default());
            done.store(true, Ordering::Release);
            let (pings, descendant) = server.join().unwrap();
            let until = Instant::now() + Duration::from_millis(500);
            while !pidfd_is_exited(&descendant) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let ended = pidfd_is_exited(&descendant);
            if !ended {
                signal_and_wait_pidfd(&descendant, libc::SIGKILL, Duration::from_secs(2));
            }
            outcomes.push((started.is_err(), !dir().join(format!("{name}.json")).exists(), ended, pings));
            let listed = all().into_iter().find_map(|(screen, state)| (screen == name).then_some(state));
            history.push((listed, kept(name), crate::history::archived(name)));
        }
        assert_eq!(outcomes, [(true, true, true, 1); 3], "a dead startup leader was retried, published or left its group running");
        let expected_history = [(None, None, false), (None, None, false), (Some(State::Archived), Some(archived_options), true)];
        assert_eq!(history, expected_history, "failed startup changed the screen listing or saved restart options");
    }

    #[test]
    fn a_screen_descriptor_preserves_its_launch_token() {
        let dir = crate::test_dir::new("screen-launch-");
        let mut screen: super::Screen = serde_json::from_value(serde_json::json!({
            "name": "qa", "wayland_display": "wayland-test", "olo_socket": "test.sock",
            "pid": std::process::id(), "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 1000
        }))
        .unwrap();
        assert_eq!(screen.launch_token, None);
        screen.launch_token = Some([42; 16]);
        let previous = dir.path().join("qa.tmp");
        std::fs::write(&previous, b"unrelated file").unwrap();
        super::publish_started_screen_in(dir.path(), &screen).unwrap();
        let published: super::ScreenOnDisk = serde_json::from_slice(&std::fs::read(dir.path().join("qa.json")).unwrap()).unwrap();
        assert_eq!(published.screen.launch_identity(), screen.launch_identity());
        assert_eq!(std::fs::read(previous).ok().as_deref(), Some(b"unrelated file".as_slice()), "publishing the screen consumed its old temp path");
    }

    #[test]
    fn a_screen_descriptor_publishes_beside_an_existing_fifo() {
        use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};

        let dir = crate::test_dir::new("screen-fifo-");
        let screen: Screen = serde_json::from_value(serde_json::json!({
            "name": "qa", "wayland_display": "wayland-test", "olo_socket": "test.sock",
            "pid": std::process::id(), "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 1000
        }))
        .unwrap();
        let previous = dir.path().join("qa.tmp");
        let name = std::ffi::CString::new(previous.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `name` is a valid C string in this test's private directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let reference = dir.path().join("reference");
        std::fs::write(&reference, b"").unwrap();
        crate::test_wait::guarded(move || {
            publish_started_screen_in(dir.path(), &screen).unwrap();
            assert!(std::fs::symlink_metadata(&previous).unwrap().file_type().is_fifo());
            let permissions = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(permissions(dir.path().join("qa.json")), permissions(reference));
        });
    }

    /// A screen's session is known by the `OLO_SCREEN` it was started
    /// with, not its command line, which an upgrade's re-execution left
    /// bare (every screen then looked ended and was forgotten).
    /// A new screen's name is one no screen has: not a stopped or
    /// archived one's, though a running one alone leaves "agent" free
    /// for `olo-screen start`.
    #[test]
    fn a_new_screens_name() {
        let named = |names: &[&str]| first_free(&names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
        assert_eq!(named(&[]), "agent");
        assert_eq!(named(&["agent"]), "agent-2");
        assert_eq!(named(&["agent", "agent-2", "qa", "agent-4"]), "agent-3");
        assert_eq!(named(&["agent-2"]), "agent");
        // What's kept counts: a stopped screen's folder, an archived
        // one's, and one with only a browser's profile left in it.
        let folder = crate::test_dir::new("olo-screen-names-");
        let dir = folder.path();
        for (name, file) in [("agent", "screen.json"), ("agent-2", "archived"), ("agent-3", "chrome/Default/Preferences")] {
            let path = dir.join(name).join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"{}").unwrap();
        }
        assert_eq!(new_name_among(Vec::new(), dir), "agent-4");
        assert_eq!(new_name_among(vec!["agent-4".to_owned()], dir), "agent-5");
        assert_eq!(new_name_among(Vec::new(), &dir.join("none")), "agent");
    }

    #[test]
    fn a_screens_session_is_known_by_its_environment() {
        let env = b"HOME=/home/me\0OLO_SCREEN=claude-browser\0WAYLAND_DISPLAY=\0";
        // Started, and re-executed bare after an upgrade: both its.
        assert!(is_session_of(b"/home/me/.local/bin/olo-session\0--headless\x001440x900\0", env, "claude-browser"));
        assert!(is_session_of(b"/home/me/.local/bin/olo-session\0", env, "claude-browser"));
        // Another screen's, the person's own session, another program.
        assert!(!is_session_of(b"/home/me/.local/bin/olo-session\0", env, "claude"));
        assert!(!is_session_of(b"/home/me/.local/bin/olo-session\0", b"HOME=/home/me\0", "claude-browser"));
        assert!(!is_session_of(b"/usr/bin/bash\0", env, "claude-browser"));
    }

    #[test]
    fn a_session_under_another_runtime_folder_is_not_a_stray() {
        // (A stray is judged among the screens listed here: one started
        // under another folder is listed there.)
        let here = Path::new("/run/user/1000");
        assert!(listed_in(b"HOME=/home/me\0XDG_RUNTIME_DIR=/run/user/1000\0OLO_SCREEN=agent\0", here));
        assert!(listed_in(b"XDG_RUNTIME_DIR=/run/user/1000/\0OLO_SCREEN=agent\0", here) || !here.exists());
        assert!(!listed_in(b"HOME=/var/tmp/shots/home\0XDG_RUNTIME_DIR=/var/tmp/shots/run\0OLO_SCREEN=readme\0", here));
        assert!(!listed_in(b"XDG_RUNTIME_DIR=/run/user/1000\0OLO_SCREEN=qa\0", Path::new("/var/tmp/shots/run")));
        // No folder said: the one olo-screen itself falls back to.
        assert!(listed_in(b"OLO_SCREEN=agent\0", &fallback_runtime_dir()));
    }

    /// When a process started, past a name with spaces and parentheses.
    #[test]
    fn a_process_start_from_its_stat() {
        let stat = b"4102 (olo (x) \xff session) S 4061 4102 4102 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 12 0 987654 1000 200 18446744073709551615";
        assert_eq!(started_ticks(stat), Some(987654));
        assert_eq!(stat_tail(stat).unwrap().split_ascii_whitespace().nth(1), Some("4061"));
        assert_eq!(started_ticks(b"4102 (name) S 4061 \xff"), None);
    }

    use super::*;

    /// Chrome on a screen keeps a profile of the screen's own, so it
    /// runs there rather than handing its window to the person's Chrome.
    #[test]
    fn an_agent_waits_while_the_person_controls() {
        let folder = crate::test_dir::new("olo-screen-pane-control-");
        let dir = folder.path();
        assert!(!controlled_in(dir, "agent"));
        let mut lock = try_acquire_control_in(dir, "agent").unwrap();
        assert!(controlled_in(dir, "agent") && !controlled_in(dir, "agent-2"));
        lock.release();
        assert!(!controlled_in(dir, "agent"));
        // A viewer that has gone (another program on that pid, or none)
        // controls nothing.
        std::fs::write(control_file(dir, "agent"), "1").unwrap();
        assert!(!controlled_in(dir, "agent"));
        // Started again (an upgrade's exec: the same pid), it forgets
        // an unlocked leftover lock file with its own pid.
        std::fs::write(control_file(dir, "agent"), std::process::id().to_string()).unwrap();
        clear_controlled_in(dir);
        assert!(!controlled_in(dir, "agent"));
    }

    #[test]
    fn astra_f2_control_lock_excludes_second_viewer_and_preserves_owner() {
        let folder = crate::test_dir::new("olo-screen-pane-f2-");
        let dir = folder.path();
        let mut first = try_acquire_control_in(dir, "qa").expect("first viewer acquires lock");
        let ctrl_path = control_file(dir, "qa");
        assert!(ctrl_path.starts_with(dir));
        assert_eq!(std::fs::read_to_string(&ctrl_path).unwrap().trim(), std::process::id().to_string());

        // Second viewer fails without truncating or removing the first's lock.
        let second = try_acquire_control_in(dir, "qa");
        assert!(second.is_err(), "second viewer must be refused while first holds lock");
        assert!(ctrl_path.is_file(), "refused acquisition must leave lock file intact");
        assert_eq!(std::fs::read_to_string(&ctrl_path).unwrap().trim(), std::process::id().to_string());

        // `clear_controlled_in` must not remove an actively flocked file either.
        clear_controlled_in(dir);
        assert!(ctrl_path.is_file(), "active flocked control file must survive clear_controlled_in");

        // Releasing first removes the file and allows another viewer to acquire.
        first.release();
        assert!(!ctrl_path.exists());
        let third = try_acquire_control_in(dir, "qa").expect("lock free after first releases");
        drop(third);
        assert!(!ctrl_path.exists());

        // Invalid/path-shaped screen name is refused before touching disk.
        assert!(try_acquire_control_in(dir, "../escape").is_err());
    }

    #[test]
    fn astra_f28_non_executable_sibling_does_not_mask_path_recorder() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("olo-screen-pane-f28-");
        let dir = folder.path();
        let sib_dir = dir.join("sib");
        let path_dir = dir.join("bin");
        std::fs::create_dir_all(&sib_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();

        let fake_rex = sib_dir.join("olo-rex");
        let bad_sibling = sib_dir.join("olo-screen");
        let good_bin = path_dir.join("olo-screen");
        std::fs::write(&fake_rex, b"").unwrap();
        std::fs::write(&bad_sibling, b"not executable").unwrap();
        std::fs::set_permissions(&bad_sibling, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&good_bin, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&good_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let found = resolve_recorder_candidates_from(Some(&fake_rex), Some(path_dir.as_os_str()));
        assert_eq!(found.first().map(PathBuf::as_path), Some(good_bin.as_path()), "non-executable sibling must not mask executable on PATH");
    }

    #[test]
    fn controller_exe_accepts_screen_rex_and_rex_link() {
        assert!(is_controller_exe(Path::new("/usr/local/bin/olo-screen")));
        assert!(is_controller_exe(Path::new("/usr/local/bin/olo-screen (deleted)")));
        assert!(is_controller_exe(Path::new("/usr/local/bin/olo-rex")));
        assert!(is_controller_exe(Path::new("/home/user/.cache/olo-rex-link-abc123def")));
        assert!(is_controller_exe(Path::new("/home/user/.cache/olo-rex-link-abc123def (deleted)")));
        assert!(!is_controller_exe(Path::new("/usr/lib/systemd/systemd")));
        assert!(!is_controller_exe(Path::new("/usr/bin/bash")));
    }

    #[test]
    fn chrome_has_a_profile_of_its_own() {
        let s = Screen {
            name: "work".into(),
            wayland_display: "wayland-9".into(),
            olo_socket: "/x".into(),
            pid: 1,
            width: 1,
            height: 1,
            scale: 1.0,
            sound: false,
            started: 0,
            launch_token: None,
            bus: None,
            a11y: None,
        };
        let env: std::collections::HashMap<String, String> = s.env().into_iter().collect();
        let home = &env["CHROME_CONFIG_HOME"];
        assert!(home.ends_with("/screens/work"), "{home}");
        assert_ne!(Some(home.as_str()), std::env::var("CHROME_CONFIG_HOME").ok().as_deref());
    }

    #[test]
    fn keys_for_text() {
        assert_eq!(key_for('a'), Some((30, false)));
        assert_eq!(key_for('A'), Some((30, true)));
        assert_eq!(key_for('1'), Some((2, false)));
        assert_eq!(key_for('0'), Some((11, false)));
        assert_eq!(key_for('='), Some((13, false)));
        assert_eq!(key_for('`'), Some((41, false)));
        assert_eq!(key_for('~'), Some((41, true)));
        assert_eq!(key_for('@'), Some((3, true)));
        assert_eq!(key_for('\\'), Some((43, false)));
        assert_eq!(key_for('|'), Some((43, true)));
        assert_eq!(key_for('/'), Some((53, false)));
        assert_eq!(key_for('"'), Some((40, true)));
        assert_eq!(key_for('é'), None);
        assert!(type_text("Hi!").unwrap().len() == 10);
        assert_eq!(runs("café 👍🏽 ok\n"), vec![(true, "caf"), (false, "é"), (true, " "), (false, "👍🏽"), (true, " ok\n")]);
        assert!(runs("").is_empty());
    }

    #[test]
    fn chords() {
        let c = parse_chord("cmd+shift+t").unwrap();
        assert!(c.cmd && c.shift && !c.ctrl && c.key == 20);
        assert_eq!(parse_chord("Enter").unwrap().key, 28);
        assert_eq!(parse_chord("esc").unwrap().key, 1);
        assert_eq!(parse_chord("ctrl+/").unwrap().key, 53);
        assert!(parse_chord("hyper+x").is_err());
        // Other tools' names: X11's (xdotool's) and the web's.
        let page_down = parse_chord("PageDown").unwrap().key;
        for name in ["Page_Down", "page_down", "pgdn", "Next"] {
            assert_eq!(parse_chord(name).unwrap().key, page_down, "{name}");
        }
        let page_up = parse_chord("PageUp").unwrap().key;
        for name in ["Page_Up", "Prior", "pgup"] {
            assert_eq!(parse_chord(name).unwrap().key, page_up, "{name}");
        }
        assert_eq!(parse_chord("ArrowDown").unwrap().key, parse_chord("Down").unwrap().key);
        assert_eq!(parse_chord("shift+Arrow_Left").unwrap().key, parse_chord("Left").unwrap().key);
        assert_eq!(parse_chord("KP_Enter").unwrap().key, parse_chord("KeypadEnter").unwrap().key);
        assert_eq!(parse_chord("ctrl+-").unwrap().key, parse_chord("Minus").unwrap().key);
        let events = chord(&parse_chord("Cmd+W").unwrap());
        assert_eq!(events.first(), Some(&SyntheticEvent::Key { key: CMD, pressed: true }));
        assert_eq!(events.last(), Some(&SyntheticEvent::Key { key: CMD, pressed: false }));
    }

    #[test]
    fn paced_input() {
        // A scroll in finger-sized steps, resting before the lift.
        let s = scroll(0.0, -300.0, true);
        assert_eq!(s.len(), 16);
        assert!(s[..15].iter().all(|(e, _)| e == &vec![SyntheticEvent::Scroll { dx: 0.0, dy: -20.0, at_us: None }]));
        assert_eq!(s[14].1, Duration::from_millis(80));
        assert_eq!(s[15].0, vec![SyntheticEvent::Scroll { dx: 0.0, dy: 0.0, at_us: None }]);
        assert_eq!(scroll(0.0, 30.0, false).len(), 2);
        // A notch at a time, both ways at once.
        let w = wheel(1, -3);
        assert_eq!(
            w.iter().map(|(e, _)| e[0].clone()).collect::<Vec<_>>(),
            vec![SyntheticEvent::Wheel { dx: 1, dy: -1 }, SyntheticEvent::Wheel { dx: 0, dy: -1 }, SyntheticEvent::Wheel { dx: 0, dy: -1 }]
        );
        // Press, the moves, ending where asked, then let go.
        let d = drag((0.0, 0.0), (100.0, 50.0), 4, Duration::from_millis(200));
        assert_eq!(d.len(), 6);
        assert_eq!(d[4].0, vec![SyntheticEvent::Move { x: 100.0, y: 50.0 }]);
        assert_eq!(d[5].0, vec![SyntheticEvent::Button { button: LEFT, pressed: false }]);
    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn names_and_sockets() {
        assert!(valid_name("agent-2") && valid_name("claude_1"));
        assert!(!valid_name("") && !valid_name("a/b") && !valid_name("x y"));
        assert_eq!(sockets("session: WAYLAND_DISPLAY=wayland-4 OLO_SOCKET=/run/user/1000/olo-wayland-4.sock"), Some(("wayland-4".into(), "/run/user/1000/olo-wayland-4.sock".into())));
        assert_eq!(sockets("olo-session: hello"), None);
    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn settings_never_lock_or_sleep() {
        let mut person = Settings::default();
        person.power.sleep_minutes = 15;
        person.screen_saver.enabled = true;
        person.display.scale = 2.0;
        (person.keyboard.layout, person.keyboard.variant, person.keyboard.options) = ("de".into(), "neo".into(), "ctrl:swapcaps".into());
        let s = screen_settings(Some(person), 1.0);
        assert!(s.keyboard.same_layout(&Default::default()), "its keys are named by a US keyboard: {:?}", s.keyboard.layout);
        assert_eq!((s.power.sleep_minutes, s.power.display_off_minutes, s.screen_saver.enabled, s.display.scale), (0, 0, false, 1.0));
    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn review2_f5_and_f10_control_lock_safety_and_fifo_symlink_rejection() {
        use std::os::unix::fs::MetadataExt as _;
        let folder = crate::test_dir::new("olo-screen-pane-r2-f5-f10-");
        let dir = folder.path();

        // 1. Finding #5: if a replacement `.control` inode appears while an old
        //    `ControlLock` still exists, dropping the old handle MUST NOT unlink
        //    the new controller's marker.
        let mut old = try_acquire_control_in(dir, "qa").unwrap();
        let ctrl = control_file(dir, "qa");
        // Simulate an external replacement moving the old path aside and creating
        // a brand-new `.control` inode.
        let moved = dir.join("qa.control.old");
        std::fs::rename(&ctrl, &moved).unwrap();
        std::fs::write(&ctrl, "999999").unwrap();
        let new_ino = std::fs::symlink_metadata(&ctrl).unwrap().ino();
        old.release();
        assert!(ctrl.is_file(), "old ControlLock drop must never unlink replacement .control");
        assert_eq!(std::fs::symlink_metadata(&ctrl).unwrap().ino(), new_ino);
        let _ = std::fs::remove_file(&ctrl);
        let _ = std::fs::remove_file(&moved);

        // 2. Finding #10: FIFO at `.control` must be rejected immediately (never hang)
        //    and a symlink at `.control` must be rejected (never truncate target).
        let fifo = control_file(dir, "fifo");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let dir_c = dir.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(try_acquire_control_in(&dir_c, "fifo").is_err());
        });
        assert!(rx.recv_timeout(Duration::from_secs(2)).expect("FIFO .control must not hang"), "FIFO .control must be rejected");

        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"untouched").unwrap();
        std::os::unix::fs::symlink(&victim, control_file(dir, "sym")).unwrap();
        assert!(try_acquire_control_in(dir, "sym").is_err(), "symlink .control must be rejected");
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched", "symlink target must not be truncated");

        // 3. Finding #8: stale PID-reuse start_ticks mismatch is treated as NOT controlled.
        let stale = control_file(dir, "stale");
        let stale_lock = control_lock_file(dir, "stale");
        std::fs::write(&stale, std::process::id().to_string()).unwrap();
        std::fs::write(&stale_lock, format!("{} 1", std::process::id())).unwrap();
        assert!(!controlled_in(dir, "stale"), "mismatched start_ticks in lock sidecar must not report controlled");
    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn review2_f36_action_lease_serializes_with_take_control() {
        let folder = crate::test_dir::new("olo-screen-pane-r2-f36-");
        let dir = folder.path();

        // While an agent CLI action holds `ActionLease` (`LOCK_SH`), Take Control
        // (`LOCK_EX`) must be refused.
        let lease = acquire_action_lease_in(dir, "qa").expect("action lease");
        assert!(try_acquire_control_in(dir, "qa").is_err(), "Take Control must not preempt an in-flight agent action");
        drop(lease);

        // Once the action finishes, Take Control succeeds and blocks new actions.
        let ctrl = try_acquire_control_in(dir, "qa").expect("Take Control after action ends");
        assert!(acquire_action_lease_in(dir, "qa").is_err(), "agent action must not start while Take Control holds LOCK_EX");
        drop(ctrl);
    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn review2_f3_generation_guards_refuse_replaced_stop_and_running_clear_delete() {
        use std::os::unix::process::CommandExt as _;
        let folder = crate::test_dir::with_limit("olo-screen-pane-r2-f3-", 107 - "/rt/olo-test.sock".len());
        let dir = folder.path();
        let rt = dir.join("rt");
        let state = dir.join("state");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::create_dir_all(state.join("qa")).unwrap();
        std::fs::write(state.join("qa/actions.jsonl"), "{}\n").unwrap();

        // Spawn a real dummy process whose argv[0] ends with `olo-session` and
        // `OLO_SCREEN=qa` so `Screen::running()` validates it identically to a
        // live session.
        let mut fake_session = std::process::Command::new("/usr/bin/sleep").arg0("olo-session").arg("30").env("OLO_SCREEN", "qa").env("XDG_RUNTIME_DIR", dir).spawn().expect("spawn dummy session");
        let sock = rt.join("olo-test.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let scr = Screen {
            name: "qa".into(),
            wayland_display: "wayland-test".into(),
            olo_socket: sock,
            pid: fake_session.id() as i32,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: 2000,
            launch_token: None,
            bus: None,
            a11y: None,
        };
        std::fs::write(rt.join("qa.json"), serde_json::to_vec(&scr).unwrap()).unwrap();

        // Stop with older generation 1000 must refuse to stop generation 2000!
        let err = stop_if_generation_in(&rt, "qa", Some(1000)).unwrap_err();
        assert!(err.contains("replaced"), "expected replaced-session refusal, got: {err}");
        // Clear & Delete while running must both refuse!
        assert!(clear_history_if_stopped_in(&rt, &state, "qa").is_err(), "clear must refuse running screen");
        assert!(delete_if_stopped_in(&rt, &state, "qa").is_err(), "delete must refuse running screen");
        assert!(state.join("qa/actions.jsonl").is_file());

        let _ = fake_session.kill();
        let _ = fake_session.wait();
    }

    #[test]
    fn deleting_a_screen_forgets_its_commands_before_reuse() {
        // Give even the Trash its own home. No session runs in this fixture.
        let root = crate::test_dir::new("del.");
        if std::env::var_os("OLO_DELETE_FIXTURE").is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "screens::tests::deleting_a_screen_forgets_its_commands_before_reuse"])
                .env_clear()
                .env("OLO_DELETE_FIXTURE", root.path())
                .stdin(std::process::Stdio::null())
                .env("TMPDIR", root.path())
                .env("HOME", root.path())
                .env("XDG_DATA_HOME", root.path().join("data"))
                .spawn().unwrap();
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
            // SAFETY: the kernel returns a new descriptor for this child.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
            assert!(fd >= 0);
            // SAFETY: this process owns the returned descriptor.
            let pid = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            let mut p = libc::pollfd { fd: pid.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: poll has one valid entry for the whole wait.
            if unsafe { libc::poll(&mut p, 1, crate::test_wait::HANG_GUARD.as_millis() as i32) } <= 0 {
                let _ = child.kill();
                let _ = child.wait();
                panic!("screen deletion did not finish");
            }
            let status = child.wait().unwrap();
            assert!(status.success());
            return;
        }
        let home = PathBuf::from(std::env::var_os("OLO_DELETE_FIXTURE").unwrap());
        assert_eq!(home, crate::test_dir::root());
        assert_eq!(std::env::var_os("HOME").unwrap(), home);
        assert_eq!(std::env::var_os("XDG_DATA_HOME").unwrap(), home.join("data"));
        let rt = root.path().join("run");
        let state = root.path().join("screens");
        std::fs::create_dir(&rt).unwrap();
        let file = |name: &str| rt.join(format!("{name}-settings.commands.json"));
        for name in ["dana", "kim"] {
            std::fs::create_dir_all(state.join(name)).unwrap();
            std::fs::write(state.join(name).join("actions.jsonl"), "").unwrap();
            std::fs::write(file(name), name).unwrap();
        }
        assert!(delete_if_stopped_expected_in(&rt, &state, "dana", Some(42), None).is_err());
        assert_eq!(std::fs::read_to_string(file("dana")).unwrap(), "dana");
        delete_if_stopped_in(&rt, &state, "dana").unwrap();
        assert!(!file("dana").exists(), "a new screen would inherit a shortcut");
        assert_eq!(std::fs::read_to_string(file("kim")).unwrap(), "kim");
        std::fs::remove_file(file("kim")).unwrap();
        std::fs::create_dir(file("kim")).unwrap();
        assert!(delete_if_stopped_in(&rt, &state, "kim").is_err(), "cleanup failure must be visible");
        assert!(state.join("kim").exists());

        // The ordinary Delete action also accepts a stopped screen.
        let runtime = dir();
        let history = crate::history::root_dir();
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(history.join("dana")).unwrap();
        std::fs::write(history.join("dana/screen.json"), "{}").unwrap();
        let commands = runtime.join("dana-settings.commands.json");
        std::fs::write(&commands, "saved").unwrap();
        clear_history_if_stopped("dana").unwrap();
        assert!(commands.is_file());
        delete("dana").unwrap();
        assert!(!commands.exists());
    }

    #[test]
    fn control_followup_delete_refuses_live_control_and_actions() {
        let test = "screens::tests::control_followup_delete_refuses_live_control_and_actions";
        if crate::private_test_process_with(test, "delete-control-", |cmd| {
            let data = cmd.get_current_dir().unwrap().join("data");
            cmd.env("XDG_DATA_HOME", data).env_remove("AT_SPI_BUS_ADDRESS");
        }) {
            return;
        }
        keep_in_test_folders(std::env::current_dir().unwrap().join("screens"));
        let runtime = dir();
        std::fs::create_dir_all(&runtime).unwrap();
        let mut refused = Vec::new();
        for (name, exclusive) in [("shared", false), ("exclusive", true)] {
            let live = SafetySession::new(name);
            let descriptor = live.publish(name);
            let descriptor_path = runtime.join(format!("{name}.json"));
            let settings = settings_path(&runtime, name);
            let owner = runtime.join(format!("{name}.owner.json"));
            let state = crate::history::dir(name);
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(state.join("screen.json"), b"{}").unwrap();
            std::fs::write(&settings, b"{}").unwrap();
            std::fs::write(&owner, b"{}").unwrap();
            crate::history::record(name, &crate::history::Action { at: 100, kind: "move".into(), ..Default::default() });
            let exclusive_guard = exclusive.then(|| try_acquire_control(name).unwrap());
            let shared_guard = (!exclusive).then(|| acquire_action_lease(name).unwrap());
            let result = delete(name);
            let intact = is_screen_session_alive_in(&runtime, live.pid(), name, None)
                && std::fs::read(&descriptor_path).ok().as_deref() == Some(descriptor.as_slice())
                && settings.is_file()
                && owner.is_file()
                && state.join("screen.json").is_file()
                && crate::history::read(name).len() == 1;
            let blocked = result.as_ref().is_err_and(|error| says_controlled(error)) && intact;
            refused.push((name, blocked, result));
            drop(shared_guard);
            drop(exclusive_guard);
            if blocked {
                delete(name).unwrap();
                assert!(!descriptor_path.exists() && !settings.exists() && !owner.exists() && !state.exists());
                let trash = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("Trash/files").join(name);
                assert!(trash.join("screen.json").is_file());
                assert!(!trash.join("actions.jsonl").exists());
            }
        }
        assert!(refused.iter().all(|(_, blocked, _)| *blocked), "Delete did not respect shared/exclusive control: {refused:?}");
    }

    #[test]
    fn review2_f42_and_f43_option_names_rejected_and_runtime_never_tmp() {
        assert!(!valid_name("-x"));
        assert!(!valid_name("--clear"));
        assert!(!valid_name("_leading_underscore"));
        assert!(valid_name("agent-1_ok"));
        let fb = fallback_runtime_dir();
        assert!(!fb.starts_with("/tmp"), "fallback runtime dir must not live in /tmp: {}", fb.display());
    }

    #[test]
    fn review2_f57_recorder_spawn_falls_through_failing_candidate() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::new("olo-screen-pane-r2-f57-");
        let dir = folder.path();

        // First candidate has +x bit but invalid ELF/shebang (spawn returns ENOEXEC).
        let bad = dir.join("bad-screen");
        std::fs::write(&bad, b"#!/nonexistent/interpreter/path\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Second candidate is a real executable script that writes a marker file.
        let marker = dir.join("ran.txt");
        let good = dir.join("good-screen");
        std::fs::write(&good, format!("#!/bin/sh\necho ok > {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o755)).unwrap();

        let launch = LaunchIdentity { pid: 0, started: 0, token: None };
        spawn_recorder_from_candidates(&[bad, good], "qa", launch, false, None).expect("must fall through failing candidate to working one");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(marker.is_file(), "working fallback candidate must have executed");
    }

    #[test]
    fn history_fix4_queued_activity_invalidates_an_open_clear_confirmation() {
        let folder = crate::test_dir::new("history-queued-clear-");
        let rt = folder.path().join("rt");
        let state = folder.path().join("state");
        std::fs::create_dir_all(&rt).unwrap();
        let mut results = Vec::new();
        for (name, at) in [("early", 10), ("equal", 150)] {
            let screen = state.join(name);
            std::fs::create_dir_all(&screen).unwrap();
            let path = screen.join("actions.jsonl");
            let old = r#"{"at":100,"ms":50,"kind":"click","args":[]}"#;
            std::fs::write(&path, format!("{old}\n")).unwrap();
            let observed = crate::history::last_used_fast_in(&state, name);
            assert_eq!(observed, Some(150));

            let row = serde_json::json!({"at":at,"ms":0,"kind":"passkey","args":[]});
            let receipt = olo_screen_codec::history_files::queue_action(state.clone(), name.into(), row.to_string()).unwrap();
            receipt.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
            let current = crate::history::last_used_fast_in(&state, name);
            let before = std::fs::read(&path).unwrap();
            let refused = clear_history_if_stopped_expected_in(&rt, &state, name, Some(0), observed).is_err_and(|err| err.contains("newer activity"));
            results.push((current, refused, std::fs::read(&path).ok() == Some(before)));
        }
        assert_eq!(results, [(Some(151), true, true); 2]);
    }

    #[test]
    fn history_timestamp_progress_mixed_appends_invalidate_clear() {
        let folder = crate::test_dir::new("history-mixed-queued-clear-");
        let rt = folder.path().join("rt");
        let state = folder.path().join("state");
        let screen = state.join("qa");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::create_dir_all(&screen).unwrap();
        let path = screen.join("actions.jsonl");
        std::fs::write(
            &path,
            br#"{"at":100,"ms":50,"kind":"click","args":[]}
"#,
        )
        .unwrap();
        let observed = crate::history::last_used_fast_in(&state, "qa");
        assert_eq!(observed, Some(150));
        crate::history::record_in(&state, "qa", &crate::history::Action { at: 148, ms: 1, kind: "click".into(), ..Default::default() });
        let after_direct = crate::history::last_used_fast_in(&state, "qa");
        let row = r#"{"at":149,"ms":0,"kind":"passkey","args":[]}"#;
        let receipt = olo_screen_codec::history_files::queue_action(state.clone(), "qa".into(), row.into()).unwrap();
        receipt.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
        let after_queue = crate::history::last_used_fast_in(&state, "qa");
        let before = std::fs::read(&path).unwrap();
        let refused = clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), observed).is_err_and(|error| error.contains("newer activity"));
        assert_eq!((after_direct, after_queue, refused, std::fs::read(&path).ok() == Some(before)), (Some(151), Some(152), true, true));
    }

    #[test]
    fn history_timestamp_fix1_corrupt_tail_cannot_supply_a_clear_confirmation() {
        let folder = crate::test_dir::new("history-corrupt-clear-token-");
        let rt = folder.path().join("rt");
        let state = folder.path().join("state");
        std::fs::create_dir_all(&rt).unwrap();
        let cases = [
            ("array", br#"[150,0,"click"]"#.to_vec()),
            ("long", format!(r#"{{"at":150,"ms":0,"kind":"click","args":["{}"],}}"#, "x".repeat(96 * 1024)).into_bytes()),
            ("utf8", b"{\"at\":150,\"kind\":\"fill\",\"actor\":\"bad\xff\",\"outcome\":\"dispatched\"}".to_vec()),
            ("nbsp", b"\xc2\xa0{\"at\":150,\"ms\":0,\"kind\":\"click\"}".to_vec()),
            ("form-feed", b"\x0c{\"at\":150,\"ms\":0,\"kind\":\"click\"}".to_vec()),
        ];
        let mut results = Vec::new();
        for (name, corrupt) in cases {
            let screen = state.join(name);
            std::fs::create_dir_all(&screen).unwrap();
            let path = screen.join("actions.jsonl");
            std::fs::write(&path, b"{\"at\":148,\"ms\":0,\"kind\":\"click\"}\n").unwrap();
            let genuine = crate::history::last_used_fast_checked_in(&state, name).unwrap();
            assert_eq!(genuine, Some(148));
            {
                use std::io::Write as _;
                let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(&corrupt).unwrap();
                file.write_all(b"\n").unwrap();
            }
            let corrupt_observation = crate::history::last_used_fast_checked_in(&state, name);
            let rejected_corrupt = corrupt_observation.is_err();
            let confirmed = corrupt_observation.unwrap_or(genuine);
            crate::history::record_in(&state, name, &crate::history::Action { at: 147, ms: 1, kind: "click".into(), ..Default::default() });
            let receipt = olo_screen_codec::history_files::queue_action(state.clone(), name.into(), r#"{"at":149,"ms":0,"kind":"passkey"}"#.into()).unwrap();
            receipt.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
            assert_eq!(crate::history::last_used_fast_in(&state, name), Some(150));
            let before = std::fs::read(&path).unwrap();
            let refused = clear_history_if_stopped_expected_in(&rt, &state, name, Some(0), confirmed).is_err_and(|err| err.contains("newer activity"));
            results.push((name, rejected_corrupt, refused, std::fs::read(&path).ok() == Some(before)));
        }
        assert_eq!(results, [("array", true, true, true), ("long", true, true, true), ("utf8", true, true, true), ("nbsp", true, true, true), ("form-feed", true, true, true),]);
    }

    #[test]
    fn action_log_compaction_preserves_the_latest_activity() {
        use std::io::Write as _;
        let folder = crate::test_dir::new("history-compaction-token-");
        let rt = folder.path().join("rt");
        let state = folder.path().join("state");
        std::fs::create_dir_all(&rt).unwrap();
        let large = format!(r#"{{"at":100,"kind":"type","args":["{}"]}}"#, "x".repeat(8 * 1024 * 1024));
        let legacy_fill = r#"{"at":148,"ms":2,"kind":"fill","actor":"dana","outcome":"dispatched","args":["field marker"],"result":true,"error":"error marker"}"#;
        let placeholder = r#"{"at":0,"ms":0,"kind":"oversized","args":[],"actor":"dana","outcome":"dispatched"}"#;
        let real = r#"{"at":100,"ms":50,"kind":"click"}"#;
        let mut results = Vec::new();
        for (name, latest) in [("array", real), ("fill", legacy_fill), ("placeholder", real), ("two-placeholders", real)] {
            let screen = state.join(name);
            std::fs::create_dir_all(&screen).unwrap();
            let path = screen.join("actions.jsonl");
            std::fs::write(&path, format!("{large}\n{latest}\n")).unwrap();
            let observed = crate::history::last_used_fast_checked_in(&state, name).unwrap();
            assert_eq!(observed, Some(150));
            if name != "fill" {
                let row = if name == "array" { r#"[148,0,"click"]"# } else { placeholder };
                writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), "{row}").unwrap();
                if name == "two-placeholders" {
                    writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), r#"{{"at":0,"ms":0,"kind":"oversized","args":[]}}"#).unwrap();
                }
            }
            let original = std::fs::read(&path).unwrap();
            crate::history::record_in(&state, name, &crate::history::Action { at: 148, ms: 1, kind: "click".into(), ..Default::default() });
            let direct_end = crate::history::last_used_fast_in(&state, name);
            let compacted = std::fs::read_to_string(&path).unwrap();
            let retained = match name {
                "array" => compacted.as_bytes().starts_with(&original),
                "fill" => {
                    let row: serde_json::Value = serde_json::from_str(compacted.lines().next().unwrap()).unwrap();
                    row == serde_json::json!({"at":148,"ms":2,"kind":"fill","actor":"dana","outcome":"dispatched"})
                }
                "two-placeholders" => {
                    let rows: Vec<crate::history::Action> = compacted.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
                    rows.len() == 4 && rows[0].at.saturating_add(rows[0].ms) == 150 && rows[1..3].iter().all(crate::history::Action::is_oversized)
                }
                _ => {
                    let row: serde_json::Value = serde_json::from_str(compacted.lines().nth(1).unwrap()).unwrap();
                    row == serde_json::json!({"at":0,"ms":0,"kind":"oversized","args":[]})
                }
            };
            let receipt = olo_screen_codec::history_files::queue_action(state.clone(), name.into(), r#"{"at":149,"kind":"passkey"}"#.into()).unwrap();
            receipt.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
            let queued_end = crate::history::last_used_fast_in(&state, name);
            let before = std::fs::read(&path).unwrap();
            let refused = clear_history_if_stopped_expected_in(&rt, &state, name, Some(0), observed).is_err_and(|err| err.contains("newer activity"));
            results.push((name, direct_end, queued_end, retained, refused, std::fs::read(&path).ok() == Some(before)));
        }
        assert_eq!(
            results,
            [
                ("array", Some(151), Some(152), true, true, true),
                ("fill", Some(151), Some(152), true, true, true),
                ("placeholder", Some(151), Some(152), true, true, true),
                ("two-placeholders", Some(151), Some(152), true, true, true)
            ]
        );
    }

    #[test]
    fn action_log_malformed_oversized_rows_prevent_clear() {
        use std::io::Write as _;
        let folder = crate::test_dir::new("history-oversized-clear-");
        let rt = folder.path().join("rt");
        let state = folder.path().join("state");
        std::fs::create_dir_all(&rt).unwrap();
        let mut results = Vec::new();
        for (name, at) in [("nonzero", 150), ("zero", 0)] {
            std::fs::create_dir_all(state.join(name)).unwrap();
            let path = state.join(name).join("actions.jsonl");
            std::fs::write(&path, b"{\"at\":148,\"kind\":\"click\"}\n").unwrap();
            let observed = crate::history::last_used_fast_checked_in(&state, name).unwrap();
            assert_eq!(observed, Some(148));
            writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), r#"{{"at":{at},"ms":0,"kind":"oversized","actor":false}}"#).unwrap();
            let rejected = crate::history::last_used_fast_checked_in(&state, name).is_err();
            let before = std::fs::read(&path).unwrap();
            let refused = clear_history_if_stopped_expected_in(&rt, &state, name, Some(0), observed).is_err();
            results.push((rejected, refused, std::fs::read(&path).ok() == Some(before)));
        }
        assert_eq!(results, [(true, true, true); 2]);
    }

    #[test]
    fn round3_f2_f3_f4_expected_guards_enforce_last_used_and_zero_empty_under_lock() {
        let folder = crate::test_dir::new("olo-screen-pane-r3-f234-");
        let dir = folder.path();
        let rt = dir.join("rt");
        let state = dir.join("state");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::create_dir_all(state.join("qa")).unwrap();

        // Observed empty (`Some(0)`): once an action arrives at T1=5000, clear & delete
        // with `expected_last_used = Some(0)` MUST refuse rather than wiping unseen work!
        let a1 = r#"{"at":4990,"ms":10,"kind":"type","args":["hi"]}"#;
        std::fs::write(state.join("qa/actions.jsonl"), format!("{a1}\n")).unwrap();
        assert!(clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(0)).unwrap_err().contains("newer activity"));
        assert!(delete_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(0)).unwrap_err().contains("newer activity"));

        // Stale T1=5000 after T2=9000 arrived MUST refuse!
        let a2 = r#"{"at":8990,"ms":10,"kind":"click","args":["10","20"]}"#;
        std::fs::write(state.join("qa/actions.jsonl"), format!("{a1}\n{a2}\n")).unwrap();
        assert!(clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(5000)).unwrap_err().contains("newer activity"));
        assert!(delete_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(5000)).unwrap_err().contains("newer activity"));

        // Non-zero `expected_started` on a stopped screen MUST refuse!
        assert!(clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(1700), Some(9000)).unwrap_err().contains("started again"));

        // Matching `(Some(0), Some(9000))` succeeds cleanly!
        std::fs::create_dir(state.join("qa/pictures")).unwrap();
        std::fs::create_dir(rt.join("views")).unwrap();
        for (path, bytes) in [("qa/frames-9000.olof", b"OLOFRM1\n".as_slice()), ("qa/pictures/9000-after.png", b"\x89PNG\r\n\x1a\n"), ("qa/pictures/9000-look.jpg.part", b"\xff\xd8\xff")] {
            std::fs::write(state.join(path), bytes).unwrap();
        }
        let managed = ["qa-history-2.png", "qa-history-3.png.part", ".qa-history-1.png.102-4.part", "views/record-qa.rgba", "views/record-qa.rgba.part"];
        for path in managed.into_iter().chain(["qa-other-history-2.png"]) {
            std::fs::write(rt.join(path), b"picture").unwrap();
        }
        clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(9000)).unwrap();
        assert!(crate::history::last_used_fast_in(&state, "qa").is_none());
        assert!(!state.join("qa/frames-9000.olof").exists());
        assert!(!state.join("qa/pictures").exists());
        for path in managed {
            assert!(!rt.join(path).exists(), "{path}");
        }
        assert!(rt.join("qa-other-history-2.png").is_file());

        // Now screen is truly empty: `expected_last_used = Some(9000)` refuses ("changed"),
        // whereas `Some(0)` matches empty cleanly!
        assert!(clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(9000)).unwrap_err().contains("changed"));
        clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(0)).unwrap();
    }

    #[test]
    fn final_pass_b3_f2_f3_corrupt_descriptor_history_missing_marker_and_strict_flags() {
        let folder = crate::test_dir::new("olo-screen-pane-b3-f23-");
        let dir = folder.path();
        let rt = dir.join("rt");
        let state = dir.join("state");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::create_dir_all(state.join("qa")).unwrap();
        std::fs::write(state.join("qa/screen.json"), "{}").unwrap();

        // 1. Corrupt runtime descriptor `qa.json` MUST NOT be treated as stopped!
        std::fs::write(rt.join("qa.json"), "{corrupt json").unwrap();
        assert!(delete_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(0)).is_err(), "corrupt descriptor must refuse Delete");
        assert!(clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(0)).is_err(), "corrupt descriptor must refuse Clear");
        assert!(state.join("qa/screen.json").is_file());
        std::fs::remove_file(rt.join("qa.json")).unwrap();

        // 2. Corrupt non-empty `actions.jsonl` MUST NOT be treated as empty!
        std::fs::write(state.join("qa/actions.jsonl"), "not-valid-json\n").unwrap();
        assert!(delete_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(0)).is_err(), "corrupt actions.jsonl must refuse Delete");
        assert!(clear_history_if_stopped_expected_in(&rt, &state, "qa", Some(0), Some(0)).is_err(), "corrupt actions.jsonl must refuse Clear");
        assert!(state.join("qa/actions.jsonl").is_file(), "corrupt actions.jsonl must not be unlinked on refusal");

        // 3. Directory lacking both `screen.json` and `actions.jsonl` marker must be refused by guarded Delete!
        std::fs::create_dir_all(state.join("not-a-screen")).unwrap();
        std::fs::write(state.join("not-a-screen/notes.txt"), "keep").unwrap();
        let err = delete_if_stopped_expected_in(&rt, &state, "not-a-screen", Some(0), Some(0)).unwrap_err();
        assert!(err.contains("no screen"), "expected missing-marker refusal, got: {err}");
        assert!(state.join("not-a-screen/notes.txt").is_file());

        // 4. Strict guard flag parser rejects `=`, duplicates, missing/invalid values, and unknown flags.
        let s = |xs: &[&str]| xs.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert!(parse_expected_flags_strict(&s(&["--expected-started=0"]), false).is_err());
        assert!(parse_expected_flags_strict(&s(&["--expected-last-used=0"]), false).is_err());
        assert!(parse_expected_flags_strict(&s(&["--expected-started", "1", "--expected-started", "2"]), false).is_err());
        assert!(parse_expected_flags_strict(&s(&["--expected-last-used", "1", "--expected-last-used", "2"]), false).is_err());
        assert!(parse_expected_flags_strict(&s(&["--expected-started"]), false).is_err());
        assert!(parse_expected_flags_strict(&s(&["--expected-started", "nope"]), false).is_err());
        assert!(parse_expected_flags_strict(&s(&["--expected-started", "--clear", "0"]), true).is_err());
        assert!(parse_expected_flags_strict(&s(&["--clear", "--clear"]), true).is_err());
        assert!(parse_expected_flags_strict(&s(&["--clear"]), false).is_err());
        assert!(parse_expected_flags_strict(&s(&["--bogus"]), false).is_err());
        assert_eq!(parse_expected_flags_strict(&s(&["--expected-started", "10", "--expected-last-used", "20"]), false).unwrap(), (false, Some(10), Some(20)));
        assert_eq!(parse_expected_flags_strict(&s(&["--clear", "--expected-started", "0", "--expected-last-used", "0"]), true).unwrap(), (true, Some(0), Some(0)));
    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn final_pass_b5_deadline_timeout_and_pidfd_stop() {
        let folder = crate::test_dir::with_limit("olo-screen-pane-b5-", 107 - "/stalled.sock".len());
        let dir = folder.path();

        // 1. Stalled Unix socket that accepts and never replies must time out promptly under deadline.
        let sock = dir.join("stalled.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        crate::test_wait::silent(listener, Request::Ping, move || {
            let err = request_unix_deadline(&sock, &Request::Ping, Duration::from_millis(120)).unwrap_err();
            assert!(err.contains("timed out"), "expected a timeout, got {err}");
        });

        // 2. pidfd pins and signals ONLY the exact process instance.
        let mut child = SafetySession(Command::new("/usr/bin/sleep").arg("30").env_clear().spawn().expect("spawn sleep"));
        let pid = child.pid();
        let PidfdOpen::Opened(pidfd) = open_pidfd(pid) else { panic!("expected PidfdOpen::Opened") };
        assert!(signal_and_wait_pidfd(&pidfd, libc::SIGTERM, Duration::from_secs(2)), "pidfd SIGTERM must end child");
        let status = child.0.wait().unwrap();
        assert!(!status.success());
        // Signalling the already-exited pidfd returns ESRCH -> true without touching any recycled PID.
        assert!(signal_and_wait_pidfd(&pidfd, libc::SIGTERM, Duration::from_millis(100)));
    }

    #[test]
    fn agy_r1_f3_f5_and_da27_f3_non_0700_compositor_socket_pgid_sigkill_esrch_and_stale_owner() {
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::process::CommandExt as _;

        let folder = crate::test_dir::with_limit("olo-screen-pane-agyr1-", 107 - "/rt-0755/stalled-fast.sock".len());
        let dir = folder.path();
        let dir_0755 = dir.join("rt-0755");
        std::fs::create_dir_all(&dir_0755).unwrap();
        std::fs::set_permissions(&dir_0755, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. Finding #3: `request_unix_deadline` succeeds in a 0755 XDG_RUNTIME_DIR
        //    (without Rex's 0700 parent-dir restriction) while still rejecting symlinks.
        let sock = dir_0755.join("olo-comp.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = String::new();
            std::io::BufReader::new(conn.try_clone().unwrap()).read_line(&mut req).unwrap();
            let reply = serde_json::to_string(&Reply::Pong { version: "1".into() }).unwrap();
            conn.write_all(format!("{reply}\n").as_bytes()).unwrap();
        });
        let rep = request_unix_deadline(&sock, &Request::Ping, Duration::from_secs(2)).expect("compositor socket in 0755 dir must succeed");
        assert!(matches!(rep, Reply::Pong { .. }));
        srv.join().unwrap();

        let sym = dir_0755.join("sym.sock");
        std::os::unix::fs::symlink(&sock, &sym).unwrap();
        assert!(request_unix_deadline(&sym, &Request::Ping, Duration::from_secs(1)).is_err(), "symlinked socket must still be refused");

        // 2. Finding #3: `fastest` honours its bounded deadline against a stalled socket.
        let stalled_sock = dir_0755.join("stalled-fast.sock");
        let stalled_listener = std::os::unix::net::UnixListener::bind(&stalled_sock).unwrap();
        let dummy_screen = Screen {
            name: "qa".into(),
            wayland_display: "wayland-test".into(),
            olo_socket: stalled_sock,
            pid: std::process::id() as i32,
            width: 1280,
            height: 800,
            scale: 1.0,
            sound: false,
            started: 1000,
            launch_token: None,
            bus: None,
            a11y: None,
        };
        let stalled = dummy_screen.clone();
        crate::test_wait::silent(stalled_listener, Request::Outputs, move || fastest(&stalled, Duration::from_millis(120)));

        // 3. Finding #5a: `open_pidfd` distinguishes `ESRCH` (`Exited`) so when a
        //    session exits between `get_in` and `open_pidfd`, `stop_resolved_screen_locked`
        //    cleans up files immediately without waiting on `send_home` or falling
        //    back to unpinned `end_sessions`.
        let mut short = std::process::Command::new("/usr/bin/true").spawn().expect("spawn true");
        let dead_pid = short.id() as i32;
        let _ = short.wait();
        assert!(matches!(open_pidfd(dead_pid), PidfdOpen::Exited), "exited PID must map to PidfdOpen::Exited");
        let dead_screen = Screen { pid: dead_pid, ..dummy_screen.clone() };
        std::fs::write(dir_0755.join("qa.json"), serde_json::to_vec(&dead_screen).unwrap()).unwrap();
        std::fs::write(dir_0755.join("qa.owner.json"), b"{\"block_id\":\"stale\"}").unwrap();
        stop_resolved_screen_locked(&dir_0755, &dead_screen, Some(1000)).expect("exited pid between get_in and open_pidfd must clean up");
        assert!(!dir_0755.join("qa.json").exists());
        assert!(!dir_0755.join("qa.owner.json").exists());

        // 4. Finding #5b: `sigkill_pinned_process_group` kills BOTH a SIGTERM-ignoring
        //    session leader AND a background child inside its process group.
        let mut leader =
            std::process::Command::new("/bin/sh").arg("-c").arg("trap '' TERM; /usr/bin/sleep 30 & echo $!; wait").process_group(0).stdout(Stdio::piped()).spawn().expect("spawn pgid leader");
        let leader_pid = leader.id() as i32;
        let mut child_pid_line = String::new();
        std::io::BufReader::new(leader.stdout.take().unwrap()).read_line(&mut child_pid_line).unwrap();
        let child_pid: i32 = child_pid_line.trim().parse().expect("child sleep pid");
        let PidfdOpen::Opened(leader_pidfd) = open_pidfd(leader_pid) else { panic!("leader pidfd") };
        let PidfdOpen::Opened(child_pidfd) = open_pidfd(child_pid) else { panic!("child pidfd") };
        assert!(sigkill_pinned_process_group(&leader_pidfd, leader_pid, Duration::from_secs(2)), "leader must be killed");
        let _ = leader.wait();
        // Child in the leader's process group must also exit immediately via `-pgid` SIGKILL.
        let mut pfd = libc::pollfd { fd: std::os::fd::AsRawFd::as_raw_fd(&child_pidfd), events: libc::POLLIN, revents: 0 };
        let pr = unsafe { libc::poll(&mut pfd, 1, 2000) };
        assert!(pr > 0, "process-group child (pid {child_pid}) survived SIGKILL fallback");

        // 5. `agyrev-da27b4f6e1` Finding #3: `publish_started_screen_in` unlinks stale
        //    `{name}.owner.json` before atomically publishing `{name}.json`.
        std::fs::write(dir_0755.join("qa.owner.json"), b"{\"block_id\":\"old-pane\"}").unwrap();
        publish_started_screen_in(&dir_0755, &dummy_screen).expect("publish started screen");
        assert!(!dir_0755.join("qa.owner.json").exists(), "stale owner.json must be removed on start");
        assert!(dir_0755.join("qa.json").is_file(), "new screen.json must be published");
    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn astra_r2_f2_cross_runtime_and_start_ticks_identity_check() {
        use std::os::unix::process::CommandExt as _;
        let folder = crate::test_dir::new("olo-screen-pane-astra-f2-");
        let dir = folder.path();
        let rt_a = dir.join("run-a").join("olo-screens");
        let rt_b = dir.join("run-b").join("olo-screens");
        std::fs::create_dir_all(&rt_a).unwrap();
        std::fs::create_dir_all(&rt_b).unwrap();

        // Spawn a dummy session belonging strictly to `run-a`.
        let sess = SafetySession(
            Command::new("/usr/bin/sleep").arg0("olo-session").arg("30").env_clear().env("OLO_SCREEN", "agent").env("XDG_RUNTIME_DIR", dir.join("run-a")).spawn().expect("spawn dummy session"),
        );
        sess.wait_running(&rt_a, "agent");
        let pid = sess.pid();
        let ticks = proc_start_ticks(pid).expect("proc_start_ticks for live child");

        // Must match in `rt_a` with matching or absent start_ticks.
        assert!(is_screen_session_alive_in(&rt_a, pid, "agent", Some(ticks)));
        assert!(is_screen_session_alive_in(&rt_a, pid, "agent", None));

        // Must REJECT cross-runtime check from `rt_b` (PID reused across runtimes).
        assert!(!is_screen_session_alive_in(&rt_b, pid, "agent", Some(ticks)));
        assert!(!is_screen_session_alive_in(&rt_b, pid, "agent", None));

        // Must REJECT same-runtime check with mismatched start_ticks (same-runtime PID reuse).
        assert!(!is_screen_session_alive_in(&rt_a, pid, "agent", Some(ticks.wrapping_add(1))));

        // And `inspect_screen_in` on `rt_b` holding a stale descriptor pointing at `pid`
        // must see `Stopped`, never `Running`, and `stop_resolved_screen_locked` must clean
        // up the stale descriptor without signalling the live process in `rt_a`!
        let stale_b = Screen {
            name: "agent".into(),
            wayland_display: "wayland-b".into(),
            olo_socket: rt_b.join("olo.sock"),
            pid,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: 1000,
            launch_token: None,
            bus: None,
            a11y: None,
        };
        std::fs::write(rt_b.join("agent.json"), serde_json::to_vec(&ScreenOnDisk { screen: stale_b.clone(), start_ticks: Some(ticks) }).unwrap()).unwrap();
        assert!(matches!(inspect_screen_in(&rt_b, "agent"), InspectScreen::Stopped));
        // Also verify same-runtime descriptor with mismatched `start_ticks` is rejected as Stopped!
        let stale_a_ticks = Screen {
            name: "agent".into(),
            wayland_display: "wayland-a".into(),
            olo_socket: rt_a.join("olo.sock"),
            pid,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: 1000,
            launch_token: None,
            bus: None,
            a11y: None,
        };
        std::fs::write(rt_a.join("agent.json"), serde_json::to_vec(&ScreenOnDisk { screen: stale_a_ticks.clone(), start_ticks: Some(ticks.wrapping_add(1)) }).unwrap()).unwrap();
        assert!(matches!(inspect_screen_in(&rt_a, "agent"), InspectScreen::Stopped));
        // Matching `start_ticks` in `rt_a` resolves as Running!
        std::fs::write(rt_a.join("agent.json"), serde_json::to_vec(&ScreenOnDisk { screen: stale_a_ticks, start_ticks: Some(ticks) }).unwrap()).unwrap();
        assert!(matches!(inspect_screen_in(&rt_a, "agent"), InspectScreen::Running(_)));
        stop_resolved_screen_locked(&rt_b, &stale_b, Some(1000)).unwrap();
        assert!(!rt_b.join("agent.json").exists(), "stale cross-runtime descriptor cleaned up");
        assert!(is_screen_session_alive_in(&rt_a, pid, "agent", Some(ticks)), "live session in run-a must NOT be signalled!");

    }

    #[ignore = "live: screens, real processes and signals"]
    #[test]
    fn r3_polish_astra_f2_stop_if_expected_refuses_while_control_lock_held() {
        use std::os::unix::process::CommandExt as _;
        let folder = crate::test_dir::new("olo-screen-pane-r3-f2-");
        let dir = folder.path();
        let rt_dir = dir.join("run/olo-screens");
        let state_root = dir.join("state/screens");
        std::fs::create_dir_all(&rt_dir).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();

        let mut sess = SafetySession(
            Command::new("/usr/bin/sleep").arg0("olo-session").arg("30").env_clear().env("OLO_SCREEN", "qa").env("XDG_RUNTIME_DIR", dir.join("run")).spawn().expect("spawn dummy session"),
        );
        sess.wait_running(&rt_dir, "qa");
        let pid = sess.pid();
        let ticks = proc_start_ticks(pid).expect("proc_start_ticks");
        let scr = Screen {
            name: "qa".into(),
            wayland_display: "wayland-r3".into(),
            olo_socket: rt_dir.join("olo.sock"),
            pid,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: 1_000,
            launch_token: None,
            bus: None,
            a11y: None,
        };
        std::fs::write(rt_dir.join("qa.json"), serde_json::to_vec(&ScreenOnDisk { screen: scr, start_ticks: Some(ticks) }).unwrap()).unwrap();

        // While another viewer holds the exclusive control lock, `stop_if_expected_in`
        // MUST refuse before touching or signalling the running screen.
        let mut ctrl = try_acquire_control_in(&rt_dir, "qa").expect("acquire control lock");
        let err = stop_if_expected_in(&rt_dir, &state_root, "qa", Some(1_000), Some(0)).unwrap_err();
        assert!(err.contains("control") || err.contains("controlling"), "expected control-lease refusal, got: {err}");
        assert!(is_screen_session_alive_in(&rt_dir, pid, "qa", Some(ticks)), "running screen must stay alive when control lock is held");

        // Once the viewer releases control, `stop_if_expected_in` succeeds cleanly.
        ctrl.release();
        stop_if_expected_in(&rt_dir, &state_root, "qa", Some(1_000), Some(0)).expect("stop after control release");
        let _ = sess.0.wait();
        assert!(!rt_dir.join("qa.json").exists(), "screen descriptor removed on stop");
    }
}
