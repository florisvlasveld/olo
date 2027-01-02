//! `olo-rex-link screen …`: Agent Screens of this host's own. An agent on
//! a Rex host has had a screen on the person's desktop, asked through
//! Rex (`olo screen …`, the bridge): the desktop had to be connected and
//! awake, and the screen drew there. This is the same thing here (Ben,
//! 2026-11-26: "there should be an option for agents on a rex host to use
//! olo agent screens on the host itself … the host's olo agent screens
//! should use software rendering and provide a full olo desktop for the
//! agent and it should also have chrome installed and ready to use").
//!
//! A screen is what it is on the desktop: `olo-screen`'s, a headless Olo
//! session with Deskbar, Tracker's desktop and every app, drawn in
//! software where the host has no GPU (app_server takes Mesa's software
//! device by itself). So Olo itself is put on the host, under the account
//! and nowhere else, in a place of its own: `~/.local/share/olo/desktop`
//! (`bin`, `share/olo`), from Olo's release on GitHub, checked, without
//! its wallpapers (1.6 GB the screens do without). Its programs find
//! their data beside them (`olo_xdg::data_dirs`). Chrome is put in the
//! home folder by Olo's own `olo-chrome` (Google's package unpacked
//! there: no root, nothing outside the home). And a font with emoji,
//! where the host has none (a server seldom has; every emoji is a box
//! then, in Olo's windows and on a page): Noto Color Emoji, from its
//! makers' repository at one commit, checked against the SHA-256 written
//! here, into the account's fonts (`~/.local/share/fonts/olo-screens`),
//! where fontconfig finds it for Olo's programs and Chrome alike.
//!
//! ```text
//! olo-rex-link screen install [--tag TAG | --from ARCHIVE] [--repo OWNER/NAME] [--again] [--no-chrome] [--no-emoji-font]
//!     Olo put here (the newest release; the one tagged TAG; ARCHIVE, a
//!     file or a URL with its .sha256 beside it), or brought up to it
//!     (nothing fetched where that release is here already, unless
//!     `--again`; and not while screens run on the Olo that is here,
//!     which would each reload under whoever uses it, unless
//!     `--under-screens`: status 4, with which run),
//!     and Chrome: a line of JSON for each step as it goes, then what
//!     `status` says (status 3: it is put, and this host lacks something
//!     its screens need, which `missing` and `how` say). Releases come from
//!     OWNER/NAME on GitHub; without `--repo`, from the repository that
//!     published the Olo installed for this account, else the one that
//!     published the screens' Olo here, else the official one
//!     Rex sets OLO_REX_SCREEN_INSTALL=1 for its Host page. If Olo
//!     Desktop supplies the tools, the helper leaves them in use and
//!     reports desktop_managed with status 5.
//! olo-rex-link screen status
//!     what is here, as JSON: {"installed": VERSION|null, "prefix",
//!     "bytes" (Olo, Chrome and the font together), "chrome":
//!     VERSION|null, "missing": [libraries its
//!     programs need that this host hasn't], "older": {library:
//!     [versions of its symbols they need that this host's hasn't]},
//!     "software_drawing": true|false, "emoji_font": true|false (none:
//!     every emoji is a box, on Olo's windows and on a page), "default":
//!     "host"|"desktop", "committed": when the release here was made
//!     (seconds; by it a desktop knows its own is newer), "running":
//!     [the screens that run here, by name]}
//! olo-rex-link screen default [host|desktop]
//!     where `olo screen` goes on this host when it isn't said
//!     (`--on host`, `--on desktop`, `OLO_SCREENS_ON`); none: says it
//! olo-rex-link screen remove
//!     Olo taken off this host again (Chrome and the screens' own
//!     folders stay)
//! olo-rex-link screen COMMAND…
//!     `olo-screen COMMAND…` of the Olo here: start, run, look, tree,
//!     click, type, key, stop and the rest, as on the desktop
//! olo-rex-link screen start [NAME] [--keep] …
//!     the same, and the screen ends with the Rex tab it was started
//!     from (below); `--keep`: it stays until it is stopped
//! ```
//!
//! **A screen ends with the tab that started it.** On the desktop a
//! screen left running is seen by the person, in Agent Screens; on a
//! host nobody sees it, and one left by each agent that ever wanted a
//! page is a quarter of a gigabyte each, more with Chrome, for ever. So
//! a screen started from a Rex tab is stopped (kept, as a stopped one
//! is: its history, its Chrome profile) when that tab's own program
//! ends: the agent, or the shell. The tab is known by `REX_BLOCK`, and
//! its program is the furthest parent of ours started with the same one
//! (`/proc/PID/environ`). A keeper waits for that program's end, on a
//! file descriptor of the process itself (`pidfd_open`: no polling, and
//! no other process ever taken for it), and for the screen's own
//! session's the same way: a screen stopped first, by hand, leaves its
//! keeper nothing to do, and it ends. Outside a Rex tab there is no
//! such program to go by, and the screen stays until stopped, as with
//! `--keep`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use olo_rex_link::screen_wire::{ArchiveDirectory, ArchiveTarget, EXIT_STALE, ExpectedScreen, GuardedAction, GuardedVerb, LifecycleCliAction, PROTO, ScreenOwner, classify_lifecycle_cli_args, valid_screen_name};
use serde::Deserialize;
use serde_json::json;

const USAGE: &str = "usage: olo screen install [--tag TAG | --from ARCHIVE] [--repo OWNER/NAME] [--again] [--under-screens] [--no-chrome] [--no-emoji-font]
                                            Olo and Chrome put on this host for screens here (and a font with emoji, if it has none)
       olo screen status                    what is here, as JSON
       olo screen default [host|desktop]    where `olo screen` goes on this host when it isn't said
       olo screen remove                    Olo taken off this host again
       olo screen follow                    follow screens and host status as NDJSON (zero polling)
       olo screen stream NAME               stream live frames of screen NAME (binary tile deltas)
       olo screen history-stream NAME       follow history & frame index, serve frame_at on stdin (binary wire)
       olo screen export NAME [OPTIONS]     export screen history MP4 with progress and streamed bytes
       olo screen --on host COMMAND…        olo-screen's own commands, on this host (start, run, look, tree, click, …)";

/// Owned raw file descriptor closed automatically on drop.
pub(crate) struct OwnedFd(i32);

impl std::os::fd::AsFd for OwnedFd {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        // SAFETY: self owns the descriptor for the duration of the borrow.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(self.raw()) }
    }
}

impl OwnedFd {
    pub(crate) fn new(fd: i32) -> Self {
        Self(fd)
    }

    pub(crate) fn raw(&self) -> i32 {
        self.0
    }

    pub(crate) fn into_raw(mut self) -> i32 {
        let fd = self.0;
        self.0 = -1;
        fd
    }

    pub(crate) fn try_dup(&self) -> Option<Self> {
        if self.0 < 0 {
            return None;
        }
        // SAFETY: duplicates our owned fd with close-on-exec set atomically.
        let dup = unsafe { libc::fcntl(self.0, libc::F_DUPFD_CLOEXEC, 0) };
        (dup >= 0).then(|| Self(dup))
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: exclusively owned file descriptor.
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

/// Runtime screen descriptor written by `olo-screen start` in
/// `$XDG_RUNTIME_DIR/olo-screens/NAME.json`.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct RuntimeScreen {
    pub name: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub wayland_display: String,
    #[serde(alias = "tabula_socket")]
    pub olo_socket: PathBuf,
    pub pid: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_one")]
    pub scale: f64,
    #[serde(default)]
    pub sound: bool,
    /// Seconds since the Unix epoch when started (`None` on legacy descriptors
    /// lacking `started`; never conflated with `0`, Finding 25).
    #[serde(default)]
    pub started: Option<u64>,
    /// Older screen records have only the wall clock time.
    #[serde(default)]
    pub start_ticks: Option<u64>,
    #[serde(default)]
    pub launch_token: Option<[u8; 16]>,
}

impl RuntimeScreen {
    /// A stream already has a pidfd for its session. Check any new
    /// descriptor against that process before accepting its socket.
    pub(crate) fn matches_process(&self, pid: i32) -> bool {
        self.pid == pid && self.start_ticks.is_none_or(|when| proc_start_ticks(pid) == Some(when))
    }
}

fn default_one() -> f64 {
    1.0
}

/// Noto Color Emoji (SIL Open Font License 1.1), as its makers' own
/// repository has it at one commit (the release "unicode 18.0" of
/// 2026-09-24): 10.7 MB. What is fetched is refused unless it is this.
const EMOJI_FONT: &str = "NotoColorEmoji.ttf";
const EMOJI_FONT_URL: &str = "https://raw.githubusercontent.com/googlefonts/noto-emoji/e20cbc2bbec1926686be9f9bee7d1d2cfa1fea0e/2D/fonts/NotoColorEmoji.ttf";
const EMOJI_FONT_SHA256: &str = "15671215ab769fdc7162a045d56fd7d7e477c51b04e6b3c761d914d8fdd6cc44";

/// The account's own fonts (fontconfig's `<dir prefix="xdg">fonts</dir>`).
fn account_fonts() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".local/share")).join("fonts")
}

/// Where a font put here for the screens goes: a folder of its own
/// among the account's fonts, so `remove` knows what is Olo's.
fn screens_fonts() -> PathBuf {
    account_fonts().join("olo-screens")
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Only the separate host bundle belongs to the installer.
pub(crate) fn managed_prefix() -> PathBuf {
    std::env::var_os("OLO_HOST_DESKTOP").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| olo_screen_runtime::managed_prefix(&home()))
}

/// Never count, scan or remove the rest of the account's .local folder.
pub(crate) fn desktop_prefix(path: &Path) -> bool {
    desktop_folder(&home(), path)
}

fn desktop_folder(home: &Path, path: &Path) -> bool {
    let local = home.join(".local");
    path == local || matches!((local.metadata(), path.metadata()), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino())
}

fn install_target() -> PathBuf {
    let target = managed_prefix();
    if desktop_prefix(&target) {
        fail("Olo Desktop manages this folder. Choose a separate folder for the host bundle.");
    }
    target
}

/// The default location can use the desktop when the bundle is absent.
pub(crate) fn desktop_candidate(managed: &Path) -> Option<PathBuf> {
    let home = home();
    (home.is_absolute() && managed == olo_screen_runtime::managed_prefix(&home)).then(|| home.join(".local"))
}

fn desktop_tools(home: &Path, managed: &Path) -> Option<PathBuf> {
    olo_screen_runtime::desktop(home, managed).filter(|local| program_contains_markers(&local.join("bin/olo-screen"), &[b"OLO_SCREENS_STATE"], "screens-state", None).unwrap_or(false))
}

pub(crate) fn runtime_prefix(managed: &Path) -> PathBuf {
    desktop_tools(&home(), managed).unwrap_or_else(|| managed.to_owned())
}

pub fn prefix() -> PathBuf {
    runtime_prefix(&managed_prefix())
}

/// Where this host's default is kept: one word, `host` or `desktop`.
pub(crate) fn default_file() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("olo/screens-on")
}

pub(crate) fn default_now() -> &'static str {
    let Some(bytes) = read_bounded_regular(&default_file(), 64) else {
        return "desktop";
    };
    match std::str::from_utf8(&bytes).unwrap_or_default().trim() {
        "host" => "host",
        _ => "desktop",
    }
}

/// Valid screen name (delegates to `screen_wire::valid_screen_name`, rejecting
/// option-shaped names beginning with `-`).
pub(crate) fn valid_name(name: &str) -> bool {
    valid_screen_name(name)
}

/// Round any positive sub-millisecond remainder up to 1 ms so `poll(2)` never
/// spins with `timeout_ms == 0` during the final fraction of a millisecond.
pub(crate) fn timeout_ms_ceil(rem: Duration) -> i32 {
    if rem.is_zero() {
        0
    } else {
        let ms = rem.as_millis().saturating_add(u128::from(rem.subsec_nanos() % 1_000_000 != 0));
        ms.min(i32::MAX as u128) as i32
    }
}

pub(crate) fn set_nonblocking(fd: i32) {
    // SAFETY: standard fcntl on valid fd.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// What fd condition aborts a blocked non-blocking stdout write.
#[derive(Clone, Copy)]
pub(crate) enum CancelFd {
    /// Any readability cancels (broadcast stop pipe or `signalfd`).
    Readable(i32),
    /// Stdin peer closure cancels without consuming buffered request bytes.
    StdinEof(i32),
}

/// True when `fd` is a socket (`S_IFSOCK`), so `poll` can request `POLLRDHUP`
/// instead of waking on unread input bytes (Finding 27).
fn fd_is_socket(fd: i32) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fstat` on a valid open descriptor.
    unsafe { libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFSOCK }
}

/// True when `fd` (stdin pipe or socket) has reached peer EOF/hangup without
/// consuming any unread request bytes (Finding 27).
fn stdin_is_eof(_fd: i32, revents: i16) -> bool {
    revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Write all of `bytes` to non-blocking `fd`, aborting immediately with
/// `BrokenPipe` if any cancel fd triggers while waiting for `POLLOUT`.
///
/// For `CancelFd::StdinEof(f)` we poll with `events: 0` on pipes (Linux always
/// delivers `POLLHUP|POLLERR|POLLNVAL` on peer close without waking on unread
/// request bytes) and `events: POLLRDHUP` on sockets (waking only on peer write
/// shutdown, never on unread request bytes) so unread requests on stdin never
/// cause a 100% CPU busy-spin while stdout is backpressured (Finding 27).
pub(crate) fn write_all_cancellable(fd: i32, bytes: &[u8], cancels: &[CancelFd]) -> io::Result<()> {
    let mut written = 0usize;
    let cancel_specs: Vec<(i32, i16)> = cancels
        .iter()
        .map(|c| match *c {
            CancelFd::Readable(f) => (f, libc::POLLIN),
            CancelFd::StdinEof(f) => (f, if fd_is_socket(f) { libc::POLLRDHUP } else { 0 }),
        })
        .collect();
    let mut pfds = Vec::with_capacity(1 + cancels.len());
    while written < bytes.len() {
        // SAFETY: non-blocking write of valid slice to owned fd.
        let n = unsafe { libc::write(fd, bytes[written..].as_ptr().cast(), bytes.len() - written) };
        if n > 0 {
            written += n as usize;
            continue;
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "write returned zero"));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() != io::ErrorKind::WouldBlock {
            return Err(err);
        }

        pfds.clear();
        pfds.push(libc::pollfd { fd, events: libc::POLLOUT, revents: 0 });
        for &(cfd, events) in &cancel_specs {
            pfds.push(libc::pollfd { fd: cfd, events, revents: 0 });
        }
        // SAFETY: `pfds` holds valid open fds for the duration of `poll`.
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(io::Error::last_os_error());
        }
        if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdout closed"));
        }
        for (idx, c) in cancels.iter().enumerate() {
            let rev = pfds[1 + idx].revents;
            if rev == 0 {
                continue;
            }
            let cancelled = match *c {
                CancelFd::Readable(_) => true,
                CancelFd::StdinEof(f) => stdin_is_eof(f, rev),
            };
            if cancelled {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "canceled while writing stdout"));
            }
        }
    }
    Ok(())
}

/// Open a regular file without following symlinks and without ever blocking on
/// a FIFO, verifying `is_file()` and capping reads at `max_bytes`.
pub(crate) fn read_bounded_regular(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut out = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut out).ok()?;
    (out.len() <= max_bytes).then_some(out)
}

/// Open a regular file safely (`O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC` + `is_file()`).
pub(crate) fn open_regular_nonblock(path: &Path) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok((file, meta))
}

/// Open `root/name` as a verified real directory (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`),
/// atomically rejecting symlink screen directories and invalid names (Finding 6).
pub(crate) fn open_verified_subdir(root: &Path, name: &str) -> io::Result<OwnedFd> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    if !valid_name(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid screen name {name:?}")));
    }
    let root_c = CString::new(root.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in root path"))?;
    let name_c = CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in name"))?;
    // SAFETY: `root_c` is NUL-terminated; opens existing root directory.
    let rfd = unsafe { libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if rfd < 0 {
        return Err(io::Error::last_os_error());
    }
    let root_fd = OwnedFd::new(rfd);
    // SAFETY: `root_fd` is a valid directory fd, `name_c` is a validated single component.
    let dfd = unsafe { libc::openat(root_fd.raw(), name_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if dfd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedFd::new(dfd))
}

/// Open a regular file `file_name` directly inside a verified directory fd
/// (`openat` with `O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC` + `is_file()`).
pub(crate) fn open_regular_at(dir_fd: &OwnedFd, file_name: &str) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd as _;
    if file_name.is_empty() || file_name.contains('/') || file_name.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid file name"));
    }
    let c = CString::new(file_name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in file name"))?;
    // SAFETY: valid directory fd and NUL-terminated single filename component.
    let fd = unsafe { libc::openat(dir_fd.raw(), c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is freshly opened and exclusively owned.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok((file, meta))
}

/// Read a bounded regular file directly inside a verified directory fd.
pub(crate) fn read_bounded_regular_at(dir_fd: &OwnedFd, file_name: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let (file, meta) = open_regular_at(dir_fd, file_name).ok()?;
    if meta.len() > max_bytes as u64 {
        return None;
    }
    let mut out = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut out).ok()?;
    (out.len() <= max_bytes).then_some(out)
}

/// True when `file_name` exists directly inside a verified directory fd (without following symlinks).
pub(crate) fn exists_at(dir_fd: &OwnedFd, file_name: &str) -> bool {
    use std::ffi::CString;
    let Ok(c) = CString::new(file_name) else { return false };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid dirfd, NUL-terminated component, valid stat out-pointer.
    unsafe { libc::fstatat(dir_fd.raw(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0 }
}

/// True when `file_name` inside `dir_fd` is a regular file (NOT a directory,
/// symlink, dangling symlink, FIFO, or device — Item 8 / Finding 14).
pub(crate) fn is_regular_at(dir_fd: &OwnedFd, file_name: &str) -> bool {
    use std::ffi::CString;
    let Ok(c) = CString::new(file_name) else { return false };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid dirfd, NUL-terminated component, valid stat out-pointer.
    unsafe { libc::fstatat(dir_fd.raw(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG }
}

/// True when `dir_fd` carries a genuine regular-file screen marker (`screen.json`
/// or `actions.jsonl`), matching `screen_follow.rs` discovery (Item 8 / Finding 14).
fn has_screen_marker_at(dir_fd: &OwnedFd) -> bool {
    is_regular_at(dir_fd, "screen.json") || is_regular_at(dir_fd, "actions.jsonl")
}

/// Read a bounded regular file following symlinks (used for system `/etc/ld.so.conf.d/*.conf`)
/// without ever blocking on a FIFO (`O_NONBLOCK | O_CLOEXEC` + `is_file()`).
fn read_bounded_regular_follow(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut out = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut out).ok()?;
    (out.len() <= max_bytes).then_some(out)
}

/// True when `dir` is an existing real directory (not a symlink) owned by our
/// effective user ID. (Per-operation scratch directories additionally enforce
/// mode `0700` via [`TrustedTempDir`].)
pub(crate) fn verify_owned_dir(dir: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dir) else { return false };
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    meta.file_type().is_dir() && meta.uid() == uid
}

use olo_rex_link::screen_process::{desktop_session_command, task_has_exited, uid_owned_dir_mode_safe, verify_ancestors_safe};
#[cfg(test)]
use olo_rex_link::screen_process::{is_private_user_group, root_unmapped_owner};

/// Open or create `dir` as a real directory (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`)
/// owned by `geteuid()`, verifying ancestors (accepting standard UPG `0775`
/// user-owned dirs while rejecting world-writable or shared-group-writable ones)
/// and tightening the leaf directory itself to `0700` via `fchmod`.
fn open_or_create_private_dir_fd(dir: &Path) -> io::Result<OwnedFd> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let _inside_private = verify_ancestors_safe(dir, uid)?;
    if std::fs::symlink_metadata(dir).is_err() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(dir)?;
    }
    let c = CString::new(dir.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in directory path"))?;
    // SAFETY: NUL-terminated path opened with O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC.
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = OwnedFd::new(raw);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.raw(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_uid != uid {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("unsafe scratch directory {}", dir.display())));
    }
    // Item 8 / Finding 9 & 14: enforce private `mode & 0o077 == 0` on the opened fd.
    if (st.st_mode & 0o077) != 0 {
        if unsafe { libc::fchmod(fd.raw(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fstat(fd.raw(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if (st.st_mode & 0o077) != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("private directory {} remains accessible to others", dir.display())));
        }
    }
    Ok(fd)
}

/// Remove all entries inside `dir_fd` via `unlinkat` (never following symlinks
/// or traversing outside the pinned directory fd). Opens a fresh directory file
/// description via `openat(dir_fd, ".")` so filesystems like btrfs see entries
/// created after `dir_fd` was originally opened.
fn clear_dir_fd_contents(dir_fd: &OwnedFd) {
    use std::ffi::{CStr, CString};
    // SAFETY: `openat(dir_fd, ".")` opens a fresh fd on the same pinned inode.
    let fresh = unsafe { libc::openat(dir_fd.raw(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fresh < 0 {
        return;
    }
    // SAFETY: `fresh` is a valid directory fd now owned by `dp`.
    let dp = unsafe { libc::fdopendir(fresh) };
    if dp.is_null() {
        unsafe { libc::close(fresh) };
        return;
    }
    let mut names: Vec<CString> = Vec::new();
    loop {
        // SAFETY: `dp` is a valid open DIR*.
        let ent = unsafe { libc::readdir(dp) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(name.to_owned());
    }
    // SAFETY: closes `dp` and `fresh`.
    unsafe { libc::closedir(dp) };
    for name in &names {
        // Try unlinking as file/symlink first, then as empty subdir.
        // SAFETY: valid dirfd and NUL-terminated entry name.
        if unsafe { libc::unlinkat(dir_fd.raw(), name.as_ptr(), 0) } != 0 {
            unsafe { libc::unlinkat(dir_fd.raw(), name.as_ptr(), libc::AT_REMOVEDIR) };
        }
    }
}

/// Scan `base_fd` for stale operation directories matching `prefix` whose
/// `.owner.lock` is unlocked (meaning the owning helper crashed or was killed),
/// and reclaim them safely relative to `base_fd` (Finding 18).
fn reclaim_stale_temp_dirs(base_fd: &OwnedFd, matches: impl Fn(&[u8]) -> bool) {
    use std::ffi::CStr;
    // SAFETY: fresh open file description on `base_fd` so btrfs sees all current entries.
    let fresh = unsafe { libc::openat(base_fd.raw(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fresh < 0 {
        return;
    }
    let dp = unsafe { libc::fdopendir(fresh) };
    if dp.is_null() {
        unsafe { libc::close(fresh) };
        return;
    }
    loop {
        let ent = unsafe { libc::readdir(dp) };
        if ent.is_null() {
            break;
        }
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if !matches(bytes) {
            continue;
        }
        // SAFETY: open candidate child relative to `base_fd` without following symlinks.
        let cfd = unsafe { libc::openat(base_fd.raw(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if cfd < 0 {
            continue;
        }
        let child_fd = OwnedFd::new(cfd);
        let lock_c = std::ffi::CString::new(".owner.lock").unwrap();
        let lfd = unsafe { libc::openat(child_fd.raw(), lock_c.as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if lfd < 0 {
            continue;
        }
        let lock_fd = OwnedFd::new(lfd);
        // If we obtain LOCK_EX | LOCK_NB, the previous helper is gone!
        if unsafe { libc::flock(lock_fd.raw(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            clear_dir_fd_contents(&child_fd);
            unsafe {
                libc::unlinkat(base_fd.raw(), name.as_ptr(), libc::AT_REMOVEDIR);
                libc::flock(lock_fd.raw(), libc::LOCK_UN);
            }
        }
    }
    unsafe { libc::closedir(dp) };
}

/// Hardened per-operation private `0700` directory pinned by parent & child
/// directory descriptors and guarded by an exclusive `.owner.lock` flock so
/// crashes are reclaimed cleanly and cleanup never traverses mutable paths
/// (Findings 14 & 18).
pub(crate) struct TrustedTempDir {
    base_fd: OwnedFd,
    child_name: std::ffi::CString,
    child_fd: OwnedFd,
    lock_fd: OwnedFd,
    path: PathBuf,
}

impl TrustedTempDir {
    /// Exclusively allocate a private `0700` directory under `base` (tightening
    /// `base` and verifying its ownership/mode via `fstat`/`fchmod`), reclaim
    /// any crashed siblings with prefix `reclaim_prefix`, and lock `.owner.lock`.
    pub(crate) fn create(base: &Path, label: &str, reclaim_prefix: &str) -> io::Result<Self> {
        use std::ffi::CString;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // SAFETY: `geteuid()` has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let base_fd = open_or_create_private_dir_fd(base)?;
        reclaim_stale_temp_dirs(&base_fd, |name| name.starts_with(reclaim_prefix.as_bytes()));

        let pid = std::process::id();
        for _ in 0..32 {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let name_str = format!("{label}-{pid}-{seq}-{ns:09}");
            let child_name = CString::new(name_str.as_str()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in temp dir label"))?;
            // SAFETY: create exclusively relative to verified `base_fd`.
            if unsafe { libc::mkdirat(base_fd.raw(), child_name.as_ptr(), 0o700) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(err);
            }
            let cfd = unsafe { libc::openat(base_fd.raw(), child_name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
            if cfd < 0 {
                let err = io::Error::last_os_error();
                unsafe { libc::unlinkat(base_fd.raw(), child_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(err);
            }
            let child_fd = OwnedFd::new(cfd);
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fchmod(child_fd.raw(), 0o700) } != 0
                || unsafe { libc::fstat(child_fd.raw(), &mut st) } != 0
                || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || st.st_uid != uid
                || (st.st_mode & 0o777) != 0o700
            {
                unsafe { libc::unlinkat(base_fd.raw(), child_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "private temp dir failed mode/ownership check"));
            }
            let lock_c = CString::new(".owner.lock").unwrap();
            let lfd = unsafe { libc::openat(child_fd.raw(), lock_c.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
            if lfd < 0 {
                let err = io::Error::last_os_error();
                unsafe { libc::unlinkat(base_fd.raw(), child_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(err);
            }
            let lock_fd = OwnedFd::new(lfd);
            if unsafe { libc::flock(lock_fd.raw(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                clear_dir_fd_contents(&child_fd);
                unsafe { libc::unlinkat(base_fd.raw(), child_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "couldn't lock temp dir owner file"));
            }
            return Ok(Self { base_fd, child_name, child_fd, lock_fd, path: base.join(name_str) });
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "couldn't allocate unique private temp directory"))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn dir_fd(&self) -> &OwnedFd {
        &self.child_fd
    }

    /// Free bytes available to this user on the scratch directory's filesystem.
    pub(crate) fn available_bytes(&self) -> Option<u64> {
        let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `fstatvfs` on our pinned directory fd.
        if unsafe { libc::fstatvfs(self.child_fd.raw(), &mut vfs) } == 0 { Some((vfs.f_bavail as u64).saturating_mul(vfs.f_frsize as u64)) } else { None }
    }
}

impl Drop for TrustedTempDir {
    fn drop(&mut self) {
        clear_dir_fd_contents(&self.child_fd);
        // SAFETY: remove exclusively relative to pinned `base_fd` before releasing lock.
        unsafe {
            libc::unlinkat(self.base_fd.raw(), self.child_name.as_ptr(), libc::AT_REMOVEDIR);
            libc::flock(self.lock_fd.raw(), libc::LOCK_UN);
        }
    }
}

/// Private per-uid base directory on disk (`/var/tmp/olo-screens-UID`) for
/// fallback scratch and large export files so they never share a public temp
/// tree or exhaust tmpfs runtime memory.
pub(crate) fn disk_scratch_base() -> PathBuf {
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/var/tmp/olo-screens-{uid}"))
}

/// Unified private fallback runtime directory when `XDG_RUNTIME_DIR` is unset
/// (Item 8 / Finding 9 & 14): prefers a real non-symlink `/run/user/<uid>`
/// owned by `<uid>` with private permissions `(mode & 0o077) == 0`, else private
/// `0700` `/var/tmp/olo-runtime-<uid>` (never `/tmp`), propagating errors when
/// the private directory cannot be verified or created.
fn fallback_runtime_dir_in(uid: libc::uid_t, std_run: &Path, var_tmp_dir: &Path) -> io::Result<PathBuf> {
    if std::fs::symlink_metadata(std_run).is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid && (m.mode() & 0o077) == 0) {
        return Ok(std_run.to_path_buf());
    }
    let fallback = var_tmp_dir.join(format!("olo-runtime-{uid}"));
    let _fd = open_or_create_private_dir_fd(&fallback)?;
    Ok(fallback)
}

pub(crate) fn fallback_runtime_dir_checked() -> io::Result<PathBuf> {
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    fallback_runtime_dir_in(uid, Path::new(&format!("/run/user/{uid}")), Path::new("/var/tmp"))
}

/// Runtime-base resolver shared across `follow`, `stream`, and guarded
/// lifecycle mutations (Item 8 / Findings 9 & 14).
pub(crate) fn runtime_dir_checked() -> io::Result<PathBuf> {
    if let Some(v) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        // Match olo_xdg::screens_runtime_dir in a test desktop. A child
        // that got a different runtime has its own screens there.
        if let Some(test) = std::env::var_os("OLO_TEST_SCREENS_RUNTIME").map(PathBuf::from)
            && test.is_absolute()
            && std::env::var_os("OLO_TEST_SCREENS_RUNTIME_FOR").as_deref().map(Path::new) == Some(Path::new(&v))
        {
            return Ok(test);
        }
        return Ok(PathBuf::from(v));
    }
    fallback_runtime_dir_checked()
}

/// Both runtime directory names `follow`, `stream`, and guarded mutations inspect
/// from startup so an older host creating `tabula-screens` is still noticed,
/// failing closed if the fallback runtime directory is unsafe (Item 8).
pub(crate) fn screens_runtime_dir_candidates_checked() -> io::Result<Vec<PathBuf>> {
    let rt = runtime_dir_checked()?;
    Ok(vec![rt.join("olo-screens"), rt.join("tabula-screens")])
}

/// Non-blocking `AF_UNIX` connect bounded by absolute `deadline` and interruptible
/// via `stop_rd`, handling both `EINPROGRESS` and Linux's full-backlog `EAGAIN`
/// without ever blocking indefinitely in `unix_wait_for_peer` (Item 6 / Finding 25).
pub(crate) fn connect_unix_nonblocking_deadline(path: &Path, deadline: Instant, stop_rd: Option<i32>) -> io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    let path_bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path_bytes.is_empty() || path_bytes.len() >= addr.sun_path.len() || path_bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid unix socket path"));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // SAFETY: bounds checked above (`path_bytes.len() < addr.sun_path.len()`), remaining bytes are NUL.
    unsafe {
        std::ptr::copy_nonoverlapping(path_bytes.as_ptr(), addr.sun_path.as_mut_ptr().cast(), path_bytes.len());
    }
    let addrlen = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1) as libc::socklen_t;

    let connected_fd = loop {
        if let Some(sfd) = stop_rd {
            let mut p = libc::pollfd { fd: sfd, events: libc::POLLIN, revents: 0 };
            // SAFETY: non-blocking poll on valid stop pipe descriptor.
            if unsafe { libc::poll(&mut p, 1, 0) } > 0 && p.revents != 0 {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stream stopped during connect"));
            }
        }
        // SAFETY: standard AF_UNIX non-blocking close-on-exec socket.
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let sock = OwnedFd::new(raw_fd);
        // SAFETY: `sock` is valid and `addr`/`addrlen` describe a valid `sockaddr_un`.
        let r = unsafe { libc::connect(sock.raw(), (&addr as *const libc::sockaddr_un).cast(), addrlen) };
        if r == 0 {
            break sock;
        }
        let err = io::Error::last_os_error();
        let errno = err.raw_os_error().unwrap_or(0);
        if errno == libc::EINPROGRESS {
            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "unix socket connect timed out"));
                }
                let mut pfds = [libc::pollfd { fd: sock.raw(), events: libc::POLLOUT, revents: 0 }, libc::pollfd { fd: stop_rd.unwrap_or(-1), events: libc::POLLIN, revents: 0 }];
                let nfds: libc::nfds_t = if stop_rd.is_some() { 2 } else { 1 };
                // SAFETY: `pfds[..nfds]` holds valid open fds.
                let pr = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms_ceil(rem)) };
                if pr < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(io::Error::last_os_error());
                }
                if pr == 0 {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "unix socket connect timed out"));
                }
                if stop_rd.is_some() && pfds[1].revents != 0 {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "stream stopped during connect"));
                }
                if pfds[0].revents != 0 {
                    let mut so_err: libc::c_int = 0;
                    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                    // SAFETY: querying `SO_ERROR` on our valid socket.
                    if unsafe { libc::getsockopt(sock.raw(), libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut so_err).cast(), &mut len) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if so_err == 0 {
                        break;
                    }
                    return Err(io::Error::from_raw_os_error(so_err));
                }
            }
            break sock;
        }
        if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK || errno == libc::EINTR {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "unix socket connect timed out (peer backlog full)"));
            }
            let step = rem.min(Duration::from_millis(10));
            if let Some(sfd) = stop_rd {
                let mut p = libc::pollfd { fd: sfd, events: libc::POLLIN, revents: 0 };
                // SAFETY: waiting on stop pipe with bounded timeout.
                let pr = unsafe { libc::poll(&mut p, 1, timeout_ms_ceil(step)) };
                if pr > 0 && p.revents != 0 {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "stream stopped during connect"));
                }
            } else {
                std::thread::sleep(step);
            }
            continue;
        }
        return Err(err);
    };

    // Switch back to blocking mode with remaining deadline as read/write timeout.
    // SAFETY: valid connected socket fd.
    unsafe {
        let flags = libc::fcntl(connected_fd.raw(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(connected_fd.raw(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
    // SAFETY: transferring exclusive ownership of connected AF_UNIX fd to `UnixStream`.
    let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(connected_fd.into_raw()) };
    let io_timeout = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(50));
    stream.set_read_timeout(Some(io_timeout))?;
    stream.set_write_timeout(Some(io_timeout))?;
    Ok(stream)
}

pub(crate) fn connect_unix_nonblocking(path: &Path, timeout: Duration, stop_rd: Option<i32>) -> io::Result<std::os::unix::net::UnixStream> {
    connect_unix_nonblocking_deadline(path, Instant::now() + timeout, stop_rd)
}

/// Write `data` to `stream` bounded strictly by a single absolute `deadline` (Item 6).
fn write_all_unix_deadline(stream: &std::os::unix::net::UnixStream, data: &[u8], deadline: Instant) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    let mut written = 0usize;
    while written < data.len() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "unix socket write timed out"));
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        // SAFETY: polling our valid socket fd.
        let pr = unsafe { libc::poll(&mut pfd, 1, timeout_ms_ceil(rem)) };
        if pr < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(io::Error::last_os_error());
        }
        if pr == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "unix socket write timed out"));
        }
        // SAFETY: nonblocking `send(MSG_DONTWAIT | MSG_NOSIGNAL)` on valid socket fd.
        let n = unsafe { libc::send(fd, data[written..].as_ptr().cast(), data.len() - written, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if n > 0 {
            written += n as usize;
        } else if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "unix socket write returned 0"));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Read one `\n`-terminated line from `stream` capped at BOTH `max_bytes` AND
/// one absolute `deadline` (Item 6: an unterminated or trickle reply can never
/// grow memory or overrun the deadline).
fn read_line_unix_deadline(stream: &std::os::unix::net::UnixStream, max_bytes: usize, deadline: Instant) -> io::Result<String> {
    let fd = stream.as_raw_fd();
    let mut raw: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "unix socket read timed out"));
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: polling our valid socket fd.
        let pr = unsafe { libc::poll(&mut pfd, 1, timeout_ms_ceil(rem)) };
        if pr < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(io::Error::last_os_error());
        }
        if pr == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "unix socket read timed out"));
        }
        // Read in small chunks via MSG_PEEK first so we never consume past `\n` when reading multiple lines!
        let mut peek = [0u8; 1024];
        let cap = peek.len().min(max_bytes.saturating_sub(raw.len()).saturating_add(1));
        // SAFETY: nonblocking `recv(MSG_PEEK | MSG_DONTWAIT)` on valid socket fd.
        let pn = unsafe { libc::recv(fd, peek.as_mut_ptr().cast(), cap, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
        if pn < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if pn == 0 {
            if raw.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unix socket closed"));
            }
            break;
        }
        let pn = pn as usize;
        let (take, done) = match memchr::memchr(b'\n', &peek[..pn]) {
            Some(pos) => (pos + 1, true),
            None => (pn, false),
        };
        if raw.len() + take > max_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unix reply exceeded {max_bytes} bytes")));
        }
        // Consume exact `take` bytes.
        let mut got = 0usize;
        while got < take {
            let tmp = if take - got == 1 { &mut byte[..] } else { &mut peek[got..take] };
            // SAFETY: nonblocking `recv` consuming already-peeked bytes.
            let n = unsafe { libc::recv(fd, tmp.as_mut_ptr().cast(), tmp.len(), libc::MSG_DONTWAIT) };
            if n <= 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short recv after peek"));
            }
            raw.extend_from_slice(&tmp[..n as usize]);
            got += n as usize;
        }
        if done {
            break;
        }
    }
    String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Where screens keep persistent state (`$XDG_STATE_HOME/olo/screens`, or
/// an agent's own, `$OLO_SCREENS_STATE`), by `olo_xdg::screens_state_dir`'s
/// rule, which this crate doesn't link.
pub(crate) fn screens_state_dir() -> PathBuf {
    let given = std::env::var_os("OLO_SCREENS_STATE").map(PathBuf::from).filter(|p| p.is_absolute());
    let still = std::env::var_os("XDG_STATE_HOME") == std::env::var_os("OLO_SCREENS_STATE_FOR");
    given.filter(|_| still).unwrap_or_else(|| std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".local/state")).join("olo/screens"))
}

/// Bounded read of a runtime screen descriptor (`NAME.json`, max 64 KiB).
pub(crate) fn read_runtime_screen(path: &Path) -> Option<RuntimeScreen> {
    let bytes = read_bounded_regular(path, 64 * 1024)?;
    serde_json::from_slice(&bytes).ok()
}

/// Whether `/proc/{pid}/cmdline` identifies an `olo-session` or `tabula-session`
/// executable (matching `crates/screen-pane/src/screens.rs::is_session_of`).
pub(crate) fn is_session_cmdline(cmdline: &[u8]) -> bool {
    olo_rex_link::is_screen_session_command(cmdline)
}

/// What the process a screen's record names is, as far as this account can
/// read it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScreenPresence {
    /// A live `olo-session` (or `tabula-session`) whose environment has
    /// `OLO_SCREEN` set to the screen's name.
    Running,
    /// No such process, one that has ended, or another program's.
    Gone,
    /// It couldn't be read, and why: the screen may run.
    Unknown(String),
}

/// A file of a process's `/proc` folder, and whether it may be cut short.
/// A process that replaces itself (`exec`) between two `read`s of its
/// `cmdline` or `environ` leaves only what the first one gave, and
/// `std::fs::read` asks for 32 bytes first. The first `read` here asks for
/// 128 KiB, which normally holds the session program's name and most
/// environments in one call. A longer file takes more calls, and `exec`
/// can come between two of them. So the answer says whether the last
/// `read` that gave bytes filled all the room it had: the end met after it
/// is the file's own, or that of a process that replaced itself. A `read`
/// that gave less than it had room for met the end itself. Past 16 MiB it
/// is an error.
fn read_proc_file(path: impl AsRef<Path>) -> io::Result<(Vec<u8>, bool)> {
    const FIRST: usize = 128 * 1024;
    const MOST: usize = 16 * 1024 * 1024;
    let mut file = std::fs::File::open(path)?;
    let mut bytes = vec![0u8; FIRST];
    let (mut used, mut may_be_cut) = (0, false);
    loop {
        if used == bytes.len() {
            // (One byte past the most there may be, so a file of exactly
            // that length is told from a longer one.)
            if used > MOST {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "it is larger than 16 MiB"));
            }
            bytes.resize((used * 2).min(MOST + 1), 0);
        }
        match file.read(&mut bytes[used..]) {
            Ok(0) => break,
            Ok(n) => {
                used += n;
                may_be_cut = used == bytes.len();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    bytes.truncate(used);
    Ok((bytes, may_be_cut))
}

/// Whether process `pid` is screen `name`'s session. A missing procfs
/// entry alone cannot distinguish an exited process from a hidden one.
pub(crate) fn screen_presence(name: &str, pid: i32) -> ScreenPresence {
    if pid <= 0 {
        return ScreenPresence::Unknown(format!("it names no process ({pid})"));
    }
    screen_presence_from(name, pid, |file| read_of_process(pid, file))
}

/// File `file` of process `pid`'s `/proc` folder, as the looks at a session
/// take it: its bytes and whether they may be cut short ([`read_proc_file`]),
/// None for a process that is no longer there (`ENOENT` before the file
/// opens, `ESRCH` once it has), or why it couldn't be read.
fn read_of_process(pid: i32, file: &str) -> Result<Option<(Vec<u8>, bool)>, String> {
    match read_proc_file(format!("/proc/{pid}/{file}")) {
        Ok(read) => Ok(Some(read)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) && task_has_exited(pid) => Ok(None),
        Err(e) => Err(format!("/proc/{pid}/{file}: {e}")),
    }
}

/// [`screen_presence`], by what `read` gives of the process's `/proc` files
/// ([`read_of_process`]).
fn screen_presence_from(name: &str, pid: i32, read: impl FnMut(&str) -> Result<Option<(Vec<u8>, bool)>, String>) -> ScreenPresence {
    match session_environ_from(name, pid, None, read) {
        Ok(Some(_)) => ScreenPresence::Running,
        Ok(None) => ScreenPresence::Gone,
        Err(why) => ScreenPresence::Unknown(why),
    }
}

/// What was read of the environment of a screen's session.
struct SessionEnviron {
    /// Its command line, so pre-rename `tabula-session` precedence is preserved.
    cmdline: Vec<u8>,
    /// Its entries that are whole, each up to its NUL.
    whole: Vec<u8>,
    /// Whether it is cut short, or may be: more entries can have followed.
    cut: bool,
}

/// The environment of process `pid` where it is screen `name`'s session, by
/// what `read` gives of its `/proc` files (`stat`, `cmdline`, `environ`:
/// [`read_of_process`]). None for no such process, one that has ended, or
/// another program's. An error where that can't be known: the screen may
/// run. One reading for every look at a session, so that a session in the
/// middle of `exec` is taken for stopped by none of them.
fn session_environ_from(name: &str, pid: i32, start_ticks: Option<u64>, mut read: impl FnMut(&str) -> Result<Option<(Vec<u8>, bool)>, String>) -> Result<Option<SessionEnviron>, String> {
    /// The flag of a kernel thread in `stat`'s flags (the kernel's `PF_KTHREAD`).
    const KERNEL_THREAD: u64 = 0x0020_0000;
    let Some((stat, _)) = read("stat")? else { return Ok(None) };
    // (Read as bytes, after the last `)`: a program's name can hold any
    // bytes, a `)` and ones that are no UTF-8 among them. The state is
    // the first field there and the flags the seventh.)
    let fields: Vec<&[u8]> = stat.iter().rposition(|b| *b == b')').map(|at| stat[at + 1..].split(|b| b.is_ascii_whitespace()).filter(|f| !f.is_empty()).collect()).unwrap_or_default();
    let Some(state) = fields.first().and_then(|state| state.first()) else { return Err(format!("/proc/{pid}/stat has no state in it")) };
    if matches!(state, b'Z' | b'X' | b'x') {
        return Ok(None);
    }
    // (The command line before the environment: a number given again to
    // another account's process is no session, and its environment,
    // which this account can't read, is never asked for.)
    let Some((cmdline, cmdline_cut)) = read("cmdline")? else { return Ok(None) };
    // (A process in the middle of `exec` has neither a command line nor
    // an environment for a moment, and a session replaces itself in
    // place after an upgrade: it runs. A process that is ending reads
    // the same until it is a zombie. A kernel thread never has a
    // command line, and one given a stopped screen's number is no
    // session.)
    let between = || format!("process {pid} is starting or ending");
    if cmdline.is_empty() {
        let flags = fields.get(6).and_then(|flags| std::str::from_utf8(flags).ok()).and_then(|flags| flags.parse::<u64>().ok());
        return match flags {
            Some(flags) if flags & KERNEL_THREAD != 0 => Ok(None),
            Some(_) => Err(between()),
            None => Err(format!("/proc/{pid}/stat has no flags in it")),
        };
    }
    // (A first argument cut before its NUL is not known to be another
    // program's: a long path to `olo-session` begins like any other.)
    if !cmdline.contains(&0) {
        return Err(between());
    }
    if !is_session_cmdline(&cmdline) {
        return Ok(None);
    }
    if !cmdline_cut && desktop_session_command(&cmdline, false) {
        // A PID reused between these reads would identify another session.
        let Some((_, _, started)) = parse_proc_stat(&stat) else { return Err(between()) };
        let Some((after, false)) = read("stat")? else { return Err(between()) };
        return if parse_proc_stat(&after).is_some_and(|(_, _, ticks)| ticks == started) { Ok(None) } else { Err(between()) };
    }
    let Some((environ, may_be_cut)) = read("environ")? else { return Ok(None) };
    if environ.is_empty() {
        return Err(between());
    }
    // (Only what is said whole, up to a NUL: an environment cut short
    // says `OLO_SCREEN=work` of screen `workspace`, or stops before the
    // screen's name. This screen's name first: with another's beside
    // it, the session is still this screen's. Then an environment that
    // is cut, or may be, says no more: this screen's name can be in
    // what is missing, whatever other name came before. Read whole,
    // another screen's name is known, and no screen's name is not.)
    let cut = may_be_cut || !environ.ends_with(&[0]);
    let mut whole = environ;
    whole.truncate(whole.iter().rposition(|b| *b == 0).unwrap_or(0));
    let primary = if olo_rex_link::screen_session_executable(&cmdline) == Some(b"tabula-session") { b"TABULA_SCREEN=".as_slice() } else { b"OLO_SCREEN=".as_slice() };
    if whole.split(|b| *b == 0).any(|v| v.strip_prefix(primary) == Some(name.as_bytes())) || (!cut && olo_rex_link::screen_session_name(&cmdline, &whole) == Some(name.as_bytes())) {
        // Another screen with the same name can inherit the PID. Keep
        // its history intact until we can identify the running session.
        if start_ticks.is_some() && parse_proc_stat(&stat).map(|(_, _, began)| began) != start_ticks {
            return Err(format!("the process start time doesn't match the record for {name}"));
        }
        Ok(Some(SessionEnviron { cmdline, whole, cut }))
    } else if cut {
        Err(environ_cut(pid))
    } else if olo_rex_link::screen_session_name(&cmdline, &whole).is_some() {
        Ok(None)
    } else {
        Err(format!("process {pid} is a session whose environment names no screen"))
    }
}

/// Why an environment that is cut short, or may be, says no more.
fn environ_cut(pid: i32) -> String {
    format!("process {pid}'s environment was not read whole")
}

/// Whether process `pid` is alive (not zombie), runs `olo-session` /
/// `tabula-session`, and carries its screen name in its environment.
pub(crate) fn screen_pid_running(name: &str, pid: i32, start_ticks: Option<u64>) -> io::Result<bool> {
    session_environ_from(name, pid, start_ticks, |file| read_of_process(pid, file)).map(|session| session.is_some()).map_err(io::Error::other)
}

/// Pin a session or one of its processes. Report a reaped leader as
/// gone even while its process group still holds the number.
pub(crate) fn pidfd_open_result(pid: i32) -> io::Result<OwnedFd> {
    if pid <= 0 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // SAFETY: Linux `pidfd_open(pid, 0)` returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) as i32 };
    if fd >= 0 {
        return Ok(OwnedFd::new(fd));
    }
    Err(pidfd_error(pid, io::Error::last_os_error()))
}

fn pidfd_error(pid: i32, error: io::Error) -> io::Error {
    // Older kernels also return EINVAL for a live thread other than the
    // leader. Only a missing task confirms that the leader was reaped.
    if error.raw_os_error() == Some(libc::EINVAL) && read_proc_stat(pid).is_err_and(|e| matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))) && task_has_exited(pid) {
        io::Error::from_raw_os_error(libc::ESRCH)
    } else {
        error
    }
}

/// Open a `pidfd` for `pid`, or `None` if it has already exited.
pub(crate) fn pidfd_open(pid: i32) -> Option<OwnedFd> {
    pidfd_open_result(pid).ok()
}

/// True when `pidfd` has become readable (meaning the pinned process exited).
pub(crate) fn pidfd_exited(fd: &OwnedFd) -> bool {
    let mut pfd = libc::pollfd { fd: fd.raw(), events: libc::POLLIN, revents: 0 };
    // SAFETY: valid owned pidfd polled with timeout 0.
    let r = unsafe { libc::poll(&mut pfd, 1, 0) };
    r > 0 && pfd.revents != 0
}

pub(crate) enum PinResult {
    Alive(OwnedFd),
    Exited,
    Failed(io::Error),
}

/// Pin `pid` via `pidfd_open` BEFORE validating `check(pid)`, then verify the
/// pinned process is still alive after validation (eliminating exit/PID-reuse
/// TOCTOU races).
pub(crate) fn pin_live_pid(pid: i32, check: impl FnOnce(i32) -> io::Result<bool>) -> PinResult {
    match pidfd_open_result(pid) {
        Ok(fd) => match check(pid) {
            _ if pidfd_exited(&fd) => PinResult::Exited,
            Ok(true) => PinResult::Alive(fd),
            Ok(false) => PinResult::Exited,
            Err(error) => PinResult::Failed(error),
        },
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => PinResult::Exited,
        Err(e) => PinResult::Failed(e),
    }
}

/// Find a currently running screen `name`, its runtime directory, and a pinned
/// `pidfd` for its original session process within `rt_dirs`.
pub(crate) fn find_running_screen_pinned_in(rt_dirs: &[PathBuf], name: &str) -> io::Result<Option<(PathBuf, RuntimeScreen, OwnedFd)>> {
    for rt in rt_dirs {
        let path = rt.join(format!("{name}.json"));
        let Some(screen) = read_runtime_screen(&path) else {
            if path.try_exists()? || path.is_symlink() {
                return Err(io::Error::other(format!("couldn't read {}", path.display())));
            }
            continue;
        };
        if screen.name != name {
            return Err(io::Error::other(format!("wrong screen name in {}", path.display())));
        }
        match pin_live_pid(screen.pid, |p| screen_pid_running(name, p, screen.start_ticks)) {
            PinResult::Alive(pidfd) => return Ok(Some((rt.clone(), screen, pidfd))),
            PinResult::Failed(error) => return Err(error),
            PinResult::Exited => {}
        }
    }
    Ok(None)
}

/// Find a currently running screen `name` using the single fallible runtime
/// resolver (Item 8: propagates unsafe fallback errors instead of silently
/// falling back to a symlink path).
pub(crate) fn find_running_screen_pinned_checked(name: &str) -> io::Result<Option<(PathBuf, RuntimeScreen, OwnedFd)>> {
    let candidates = screens_runtime_dir_candidates_checked()?;
    find_running_screen_pinned_in(&candidates, name)
}

/// Whether `exe` (resolved from `/proc/PID/exe`) is an Olo viewer or Rex
/// helper. A `.control` marker without a start time counts only for one of
/// these (matches `crates/screen-pane/src/screens.rs::is_controller_exe`,
/// excluding unrelated binaries such as `olo-screenshot`).
pub(crate) fn is_controller_exe(exe: &Path) -> bool {
    let Some(raw) = exe.file_name().and_then(|n| n.to_str()) else { return false };
    let clean = raw.trim_end_matches(" (deleted)");
    clean == "olo-screen" || clean == "tabula-screen" || clean == "olo-rex" || clean.starts_with("olo-rex-link")
}

/// Parse `"<pid>"` or `"<pid> <start_ticks>"` from a `.control` or
/// `.control.lock` sidecar (matching `crates/screen-pane/src/screens.rs`).
pub(crate) fn parse_control_lock_meta(bytes: &[u8]) -> Option<(i32, Option<u64>)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse::<i32>().ok().filter(|&p| p > 0)?;
    let ticks = parts.next().and_then(|s| s.parse::<u64>().ok());
    Some((pid, ticks))
}

/// Process start ticks since boot (`/proc/{pid}/stat` field 22), matching
/// `crates/screen-pane/src/screens.rs::proc_start_ticks`.
pub(crate) fn proc_start_ticks(pid: i32) -> Option<u64> {
    parent_and_start(pid).map(|(_, ticks)| ticks)
}

/// Open the stable per-screen `NAME.control.lock` file (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`,
/// mode `0600`), verifying regular-file type and ownership by `geteuid()`.
pub(crate) fn open_stable_control_lock(path: &Path) -> io::Result<std::fs::File> {
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.uid() != uid {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("unsafe control lock {}", path.display())));
    }
    Ok(file)
}

/// Whether `pid` is a live (non-zombie) controller process. Its recorded
/// `/proc/{pid}/stat` start ticks reject PID reuse (Finding 8) and identify it
/// whichever program it is: the OTalk Rex client runs as `olo-otalk`, as every
/// OTalk app does. Without them it has to be a viewer or helper by name.
pub(crate) fn is_controller_pid_alive_with_ticks(pid: i32, expected_ticks: Option<u64>) -> bool {
    if pid <= 0 {
        return false;
    }
    let Some((state, _, actual)) = proc_state_ppid_start(pid) else { return false };
    if matches!(state, b'Z' | b'X' | b'x') {
        return false;
    }
    match expected_ticks {
        Some(started) => actual == started,
        None => std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| is_controller_exe(&exe)),
    }
}

/// Read the active controller `(pid, expected_ticks)` from `NAME.control` and
/// optional `NAME.control.lock` sidecar.
pub(crate) fn read_control_meta(rt: &Path, name: &str) -> Option<(i32, Option<u64>)> {
    let bytes = read_bounded_regular(&rt.join(format!("{name}.control")), 64)?;
    let (pid, inline_ticks) = parse_control_lock_meta(&bytes)?;
    let expected_ticks =
        inline_ticks.or_else(|| read_bounded_regular(&rt.join(format!("{name}.control.lock")), 64).and_then(|b| parse_control_lock_meta(&b)).filter(|(p, _)| *p == pid).and_then(|(_, t)| t));
    Some((pid, expected_ticks))
}

/// If `NAME.control` is stale (dead or PID-reused) and unlocked, clean it up
/// safely under `NAME.control.lock` + `NAME.control` `LOCK_EX` (Finding 8).
pub(crate) fn try_cleanup_stale_control(rt: &Path, name: &str) {
    let lock_path = rt.join(format!("{name}.control.lock"));
    let ctl_path = rt.join(format!("{name}.control"));
    let Ok(stable) = open_stable_control_lock(&lock_path) else { return };
    // SAFETY: valid owned fd.
    if unsafe { libc::flock(stable.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return;
    }
    if let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(&ctl_path)
        && let Ok(fm) = file.metadata()
        && fm.file_type().is_file()
        && unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0
    {
        // Re-check liveness while holding BOTH exclusive locks.
        let still_live = read_control_meta(rt, name).is_some_and(|(pid, ticks)| is_controller_pid_alive_with_ticks(pid, ticks));
        if !still_live && std::fs::symlink_metadata(&ctl_path).is_ok_and(|pm| pm.file_type().is_file() && pm.dev() == fm.dev() && pm.ino() == fm.ino()) {
            let _ = std::fs::remove_file(&ctl_path);
            let _ = stable.set_len(0);
        }
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    }
    unsafe { libc::flock(stable.as_raw_fd(), libc::LOCK_UN) };
}

/// True ONLY in unit tests (`cfg!(test)`) or when an integration test explicitly
/// opts in via `OLO_ALLOW_TEST_SCREEN_CAPS=1`. Never enabled in production so
/// non-ELF scripts cannot spoof capabilities and absent `bin/olo-screen` fails
/// closed (Item 10 / Findings 6 & 26).
fn allow_test_screen_caps() -> bool {
    cfg!(test) || std::env::var_os("OLO_ALLOW_TEST_SCREEN_CAPS").is_some_and(|v| v == "1")
}

/// Inspect `program` (executable ELF64 `.rodata`/`.data` sections, or an explicit
/// `OLO_TEST_SCREEN_CAPS=` declaration in a non-ELF test stand-in script ONLY
/// when `allow_test_screen_caps()` is enabled) for required markers without
/// spawning the binary. Requires an executable regular file (`(mode & 0o111) != 0`)
/// and ignores `#` comments (Item 10 / Findings 6 & 26).
fn program_contains_markers(program: &Path, elf_needles: &[&[u8]], script_cap: &str, allow_script_code_needle: Option<&[u8]>) -> io::Result<bool> {
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(program)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "host olo-screen binary is not a regular file"));
    }
    if (meta.mode() & 0o111) == 0 {
        return Ok(false);
    }
    let file_len = meta.len();
    let mut head = [0u8; 64];
    let is_elf64 = file.read_exact_at(&mut head, 0).is_ok() && head[..4] == *b"\x7fELF" && head[4] == 2 && head[5] == 1;
    if is_elf64 {
        let shoff = u64_of(&head, 0x28);
        let shentsize = u16_of(&head, 0x3a);
        let shnum = u16_of(&head, 0x3c);
        let mut ranges = Vec::new();
        if shentsize >= 64 && shnum > 0 && shnum <= 4096 {
            for i in 0..shnum {
                let mut sh = [0u8; 64];
                if file.read_exact_at(&mut sh, shoff.saturating_add(i * shentsize)).is_err() {
                    break;
                }
                let sh_type = u32_of(&sh, 4);
                let sh_flags = u64_of(&sh, 8);
                let sh_offset = u64_of(&sh, 24);
                let sh_size = u64_of(&sh, 32);
                // SHT_PROGBITS (1), SHF_ALLOC (2), NOT SHF_EXECINSTR (4) -> .rodata / .data.
                if sh_type == 1 && (sh_flags & 0x2) != 0 && (sh_flags & 0x4) == 0 && sh_size > 0 && sh_offset < file_len {
                    ranges.push((sh_offset, sh_size.min(file_len - sh_offset)));
                }
            }
        }
        if ranges.is_empty() {
            ranges.push((0, file_len.min(64 * 1024 * 1024)));
        }
        return olo_screen_runtime::program_markers(&file, &ranges, elf_needles).map(|found| found.into_iter().all(|seen| seen));
    }
    // Non-ELF script stand-ins are honored ONLY in tests (`allow_test_screen_caps()`).
    if !allow_test_screen_caps() {
        return Ok(false);
    }
    let cap = file_len.min(64 * 1024) as usize;
    let mut buf = vec![0u8; cap];
    let got = file.read_at(&mut buf, 0)?;
    let text = String::from_utf8_lossy(&buf[..got]);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("OLO_TEST_SCREEN_CAPS=") {
            let unquoted = rest.trim_matches(|c| c == '"' || c == '\'');
            if unquoted.split(',').any(|tok| tok.trim() == script_cap) {
                return Ok(true);
            }
        }
        if let Some(needle) = allow_script_code_needle
            && trimmed.as_bytes().windows(needle.len()).any(|w| w == needle)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Probe installed `prefix()/bin/olo-screen` for a capability. Returns `Ok(false)`
/// if `bin/olo-screen` is absent (`ENOENT`) or non-executable, `Err(...)` if
/// unreadable/unsafe, and `Ok(true)` ONLY for an executable installed binary
/// (or test stand-in under `allow_test_screen_caps()`) with positive markers
/// (Item 10 / Findings 6 & 26).
fn probe_installed_cli_cap(elf_needles: &[&[u8]], script_cap: &str, allow_script_code_needle: Option<&[u8]>) -> Result<bool, String> {
    let program = prefix().join("bin/olo-screen");
    match program_contains_markers(&program, elf_needles, script_cap, allow_script_code_needle) {
        Ok(yes) => Ok(yes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("couldn't inspect host olo-screen: {e}")),
    }
}

/// Strict installed-CLI check for `screen --protocol`'s `control-lock` capability
/// (Finding 26: never returns `true` on empty or unreadable prefix).
pub(crate) fn host_cli_honors_helper_control_installed() -> Result<bool, String> {
    probe_installed_cli_cap(&[b"olo-rex-link", b".control.lock"], "control-lock", None)
}

/// Strict installed-CLI check for `NAME.lifecycle.lock` participation (Finding 6:
/// gates advertising AND execution of guarded `stop`/`delete`/`history --clear`).
pub(crate) fn host_cli_honors_lifecycle_lock() -> Result<bool, String> {
    probe_installed_cli_cap(&[b".lifecycle.lock"], "lifecycle-lock", None)
}

fn host_cli_purges_history() -> bool {
    probe_installed_cli_cap(&[olo_screen_codec::history_files::STOP_TO_CLEAR.as_bytes()], "history-purge", None).is_ok_and(|yes| yes)
}

/// Strict installed-CLI check for per-agent screens state (`OLO_SCREENS_STATE`,
/// added in `5fcf3ed2f`, 2026-12-08): older `olo-screen` builds ignore the
/// variable and read/write the account's `~/.local/state/olo/screens`.
pub(crate) fn host_cli_honors_screens_state() -> Result<bool, String> {
    probe_installed_cli_cap(&[b"OLO_SCREENS_STATE"], "screens-state", None)
}

/// Verify whether the host's installed `bin/olo-screen` honors `olo-rex-link`
/// helper PIDs and `NAME.control.lock` leases (used inside `screen stream`).
/// Fails closed if `bin/olo-screen` is absent in production; allows an absent
/// binary ONLY in isolated test rigs opting in via `OLO_ALLOW_TEST_SCREEN_CAPS=1`
/// (Item 10 / Findings 6 & 26).
pub(crate) fn host_cli_honors_helper_control() -> Result<(), String> {
    let program = prefix().join("bin/olo-screen");
    match program_contains_markers(&program, &[b"olo-rex-link", b".control.lock"], "control-lock", None) {
        Ok(true) => Ok(()),
        Ok(false) => Err("This host's installed olo-screen is too old to honor remote Take Control; run `olo screen install` to upgrade.".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if allow_test_screen_caps() {
                Ok(())
            } else {
                Err("Olo isn't installed on this host yet; run `olo screen install` before taking control.".into())
            }
        }
        Err(e) => Err(format!("couldn't inspect host olo-screen: {e}")),
    }
}

/// True when the installed host `olo-screen` binary/script supports `--part`
/// for discontiguous history video exports (Finding 44).
pub(crate) fn host_cli_supports_export_part(program: &Path) -> bool {
    program_contains_markers(program, &[b"--part"], "discontiguous_part", Some(b"--part")).unwrap_or(false)
}

fn read_owner_file(path: &Path) -> Option<ScreenOwner> {
    let bytes = read_bounded_regular(path, 64 * 1024)?;
    let owner = serde_json::from_slice::<ScreenOwner>(&bytes).ok()?;
    (!owner.block_id.is_empty()).then_some(owner)
}

/// Older owners without a launch identity still describe a stopped history.
/// A running screen needs its own matching launch.
pub(crate) fn owner_matches_running(owner: &ScreenOwner, s: &RuntimeScreen) -> bool {
    owner.screen_pid == Some(s.pid) && s.started.is_some() && owner.screen_started == s.started && owner.screen_start_ticks.is_none_or(|ticks| proc_start_ticks(s.pid) == Some(ticks))
}

/// Read `NAME.owner.json` for a RUNNING screen `s`, discarding stale records
/// bound to a different session generation (Finding 54).
pub(crate) fn read_owner_for_running(rt: &Path, state_root: &Path, name: &str, s: &RuntimeScreen) -> Option<ScreenOwner> {
    for path in [rt.join(format!("{name}.owner.json")), state_root.join(name).join("owner.json")] {
        if let Some(owner) = read_owner_file(&path)
            && owner_matches_running(&owner, s)
        {
            return Some(owner);
        }
    }
    None
}

/// Read the owner of a stopped screen from the active runtime directory or
/// its persistent state. An inactive legacy directory may contain a sidecar
/// from before a standalone Start cleared the owner.
pub(crate) fn read_owner_for_stopped(rt: Option<&Path>, state_root: &Path, name: &str) -> Option<ScreenOwner> {
    rt.and_then(|rt| read_owner_file(&rt.join(format!("{name}.owner.json")))).or_else(|| read_owner_file(&state_root.join(name).join("owner.json")))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn say(v: serde_json::Value) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn fail(why: impl std::fmt::Display) -> ! {
    eprintln!("olo screen: {why}");
    std::process::exit(1);
}

/// Release tag/version stamped into this `olo-rex-link` binary at build time
/// (or a test override when `OLO_ALLOW_TEST_SCREEN_CAPS=1`).
fn helper_release() -> Option<String> {
    if std::env::var("OLO_ALLOW_TEST_SCREEN_CAPS").ok().as_deref() == Some("1")
        && let Ok(v) = std::env::var("OLO_TEST_HELPER_RELEASE")
    {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(tag) = option_env!("OLO_RELEASE_TAG").map(str::trim).filter(|s| !s.is_empty()) {
        return Some(tag.to_owned());
    }
    let ver = option_env!("OLO_RELEASE_VERSION").map(str::trim).filter(|s| !s.is_empty())?;
    let base = match ver.rsplit_once('-') {
        Some((head, tail)) if !head.is_empty() && tail.len() >= 6 && tail.bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => ver,
    };
    Some(if base.starts_with('v') { base.to_owned() } else { format!("v{base}") })
}

pub fn run(args: Vec<String>) -> ! {
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            std::process::exit(0);
        }
        Some("--protocol") => {
            // (`install-repo`: `install` takes `--repo`. A helper from before it ignores the
            // flag and installs the official release of the tag, so Armada's daemon asks a
            // fork's release only of a helper that says this. `own-repeats`: `stream` takes a
            // viewer's `OwnRepeats` and its `repeat` events, and says before each grant
            // whether the screen repeats the lease's keys only when told.)
            let mut caps = vec!["control-ack", "warning-status", "history-frame-error", "history-snapshot-done", "export-part-ranges", "install-repo", "list-current", "own-repeats"];
            let prog = prefix().join("bin/olo-screen");
            if prog.is_file() && host_cli_supports_export_part(&prog) {
                caps.push("discontiguous_part");
            }
            if host_cli_honors_helper_control_installed().is_ok_and(|yes| yes) {
                caps.push("control-lock");
            }
            if host_cli_honors_lifecycle_lock().is_ok_and(|yes| yes) {
                caps.push("stop-expected");
                caps.push("stop-expected-started");
                caps.push("stop-expected-pid");
                caps.push("delete-expected");
                caps.push("archive-expected");
                caps.push("clear-expected");
                if host_cli_purges_history() {
                    caps.push("history-purge");
                }
            }
            if host_cli_honors_screens_state().is_ok_and(|yes| yes) {
                caps.push("screens-state");
            }
            let mut proto = json!({
                "proto": PROTO,
                "commands": ["follow", "stream", "history-stream", "export"],
                "capabilities": caps,
            });
            if let Some(rel) = helper_release() {
                proto["release"] = json!(rel);
            }
            if let Some(ver) = option_env!("OLO_RELEASE_VERSION").map(str::trim).filter(|s| !s.is_empty()) {
                proto["release_version"] = json!(ver);
            }
            say(proto);
            std::process::exit(0);
        }
        Some("install") => install(&args[1..]),
        Some("status") => {
            say(status());
            std::process::exit(0);
        }
        Some("default") => default(&args[1..]),
        Some("remove") => remove(),
        // A Live relay asks about one process. Do not run the installed
        // viewer or enumerate the other screens and their histories.
        Some("list") if args.get(1).is_some_and(|arg| arg == "--current") => {
            let [_, _, name] = args.as_slice() else {
                fail("list --current needs one screen name");
            };
            if !valid_name(name) {
                fail("invalid screen name");
            }
            match find_running_screen_pinned_checked(name) {
                Ok(Some((_, screen, _pin))) => say(json!([{"name":name, "state":"running", "pid":screen.pid, "started":screen.started}])),
                Ok(None) => say(json!([])),
                Err(_) => fail("couldn't verify the running screen"),
            }
            std::process::exit(0);
        }
        Some("follow") => crate::screen_follow::run(&args[1..]),
        Some("stream") => crate::screen_stream::run(&args[1..]),
        // Distinct binary wire verb (`history-stream NAME`, or `history --wire NAME`)
        // so human/agent `olo screen --on host history NAME` keeps forwarding to
        // host `olo-screen history NAME` unchanged (Astra finding 12).
        Some("history-stream") => crate::screen_history::run(&args[1..]),
        Some("history") if args.len() == 3 && ((args[1] == "--wire" && valid_name(&args[2])) || (valid_name(&args[1]) && args[2] == "--wire")) => {
            let name = if args[1] == "--wire" { args[2].clone() } else { args[1].clone() };
            crate::screen_history::run(&[name]);
        }
        Some("history") => history_cmd(&args),
        Some("export") => crate::screen_export::run(&args[1..]),
        // (The window that shows screens is a window: the desktop's.)
        Some("watch") => fail("watching a screen is done from the Olo desktop; here, `olo screen --on host look NAME` is a picture of it"),
        Some("start") => start(&args),
        Some("stop") => stop_cmd(&args),
        Some("delete") => delete_cmd(&args),
        Some("archive" | "unarchive") if args.len() > 2 || args.get(1).is_some_and(|a| a.starts_with("--expected")) => {
            let (name, archived, target) = match ArchiveTarget::parse_command(&args) {
                Ok(parsed) => parsed,
                Err(message) => exit_guarded_error(GuardedError::Usage(message)),
            };
            run_guarded_action_cli(GuardedAction { name: name.to_owned(), verb: GuardedVerb::Archive { archived, target }, expected: ExpectedScreen::default() })
        }
        // (Its own: what waits for a tab's program to end.)
        Some("keep-until") => keep_until(&args[1..]),
        Some(_) => exec(&args),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum GuardedError {
    /// Expected `started` or `last_used` no longer matches live state (exit 75).
    Stale(String),
    /// Invalid CLI options/arguments (exit 2).
    Usage(String),
    /// Operational error (exit 1).
    Other(String),
}

fn exit_guarded_error(err: GuardedError) -> ! {
    match err {
        GuardedError::Stale(msg) => {
            eprintln!("{msg}");
            std::process::exit(EXIT_STALE);
        }
        GuardedError::Usage(msg) => {
            eprintln!("olo screen: {msg}");
            std::process::exit(2);
        }
        GuardedError::Other(msg) => fail(msg),
    }
}

fn lifecycle_lock_timeout() -> Duration {
    std::env::var("OLO_SCREEN_LOCK_TIMEOUT_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&ms| ms > 0).map(Duration::from_millis).unwrap_or(Duration::from_secs(10))
}

/// Pinned runtime directory descriptor + exclusive `NAME.lifecycle.lock` handle.
struct LockedRuntime {
    path: PathBuf,
    dir_fd: OwnedFd,
    _lock: std::fs::File,
}

fn unlink_at_ignore_enoent(dir_fd: &OwnedFd, file_name: &str) {
    let Ok(c) = std::ffi::CString::new(file_name) else { return };
    // SAFETY: `dir_fd` is a valid directory descriptor and `c` is a single component.
    unsafe {
        libc::unlinkat(dir_fd.raw(), c.as_ptr(), 0);
    }
}

fn open_verified_owned_dir(dir: &Path, create_private: bool) -> io::Result<OwnedFd> {
    if create_private {
        return open_or_create_private_dir_fd(dir);
    }
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let inside_private = verify_ancestors_safe(dir, uid)?;
    let c = CString::new(dir.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in directory path"))?;
    // SAFETY: NUL-terminated path opened with O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC.
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = OwnedFd::new(raw);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.raw(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || !uid_owned_dir_mode_safe(uid, st.st_uid, st.st_gid, st.st_mode, inside_private) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("unsafe directory {}", dir.display())));
    }
    Ok(fd)
}

/// Open `<dir_fd>/<name>.lifecycle.lock` (`O_CREAT | O_RDWR | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`,
/// mode `0600`, regular file owned by `geteuid()`) and acquire `flock(LOCK_EX)`
/// within the shared operation `deadline` (Item 6 / Findings 14 & 19).
fn lock_lifecycle_at_deadline(dir_fd: &OwnedFd, dir_path: &Path, name: &str, deadline: Instant, total_timeout: Duration) -> Result<std::fs::File, GuardedError> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd as _;
    if !valid_name(name) {
        return Err(GuardedError::Usage(format!("invalid screen name {name:?}")));
    }
    let fname = format!("{name}.lifecycle.lock");
    let cname = CString::new(fname.as_str()).map_err(|_| GuardedError::Usage("invalid lock name".into()))?;
    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    // SAFETY: `dir_fd` is our verified owned directory fd and `cname` is a validated single component.
    let fd = unsafe { libc::openat(dir_fd.raw(), cname.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(GuardedError::Other(format!("couldn't open lock {}/{fname}: {}", dir_path.display(), io::Error::last_os_error())));
    }
    // SAFETY: `fd` is freshly opened and exclusively owned.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| GuardedError::Other(format!("stat {}/{fname}: {e}", dir_path.display())))?;
    if !meta.file_type().is_file() || meta.uid() != uid {
        return Err(GuardedError::Other(format!("refusing unsafe lock file {}/{fname}", dir_path.display())));
    }
    let mut backoff = Duration::from_millis(2);
    loop {
        // SAFETY: nonblocking `flock` on our owned lock file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(GuardedError::Other(format!("couldn't lock lifecycle for {name}: {err}")));
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let secs = total_timeout.as_secs().max(1);
            return Err(GuardedError::Other(format!("screen {name} is busy (another screen action didn't finish within {secs} s)")));
        }
        std::thread::sleep(backoff.min(rem));
        backoff = (backoff * 2).min(Duration::from_millis(25));
    }
}

/// Lock ALL existing candidate runtime directories in fixed canonical order
/// under ONE shared total deadline (not restarted per candidate dir — Item 6),
/// creating the primary directory only when `create_if_none` is true and none
/// exist, binding each lock to its verified directory descriptor (Findings 9, 14 & 19).
fn acquire_runtime_locks(candidates: &[PathBuf], name: &str, timeout: Duration, create_if_none: bool) -> Result<Vec<LockedRuntime>, GuardedError> {
    if !valid_name(name) {
        return Err(GuardedError::Usage(format!("invalid screen name {name:?}")));
    }
    let deadline = Instant::now() + timeout;
    let mut existing: Vec<PathBuf> = candidates.iter().filter(|d| std::fs::symlink_metadata(d).is_ok()).cloned().collect();
    if existing.is_empty() {
        if !create_if_none {
            return Ok(Vec::new());
        }
        if let Some(first) = candidates.first() {
            existing.push(first.clone());
        }
    }
    let mut locked = Vec::with_capacity(existing.len());
    for rt in existing {
        let dir_fd = open_verified_owned_dir(&rt, create_if_none).map_err(|e| GuardedError::Other(format!("unsafe runtime directory {}: {e}", rt.display())))?;
        let lock = lock_lifecycle_at_deadline(&dir_fd, &rt, name, deadline, timeout)?;
        locked.push(LockedRuntime { path: rt, dir_fd, _lock: lock });
    }
    Ok(locked)
}

/// Snapshot of `actions.jsonl` inode metadata `(dev, ino, len, mtime_sec, mtime_nsec)`.
type ActionsMetaSnap = (u64, u64, u64, i64, i64);

/// Tri-state result of probing `actions.jsonl` for the latest action timestamp
/// (`at + ms`), distinguishing verified absence from read/parse errors (Finding 5).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LastUsedProbe {
    Value { last_used: u64, meta: ActionsMetaSnap },
    Absent { meta: Option<ActionsMetaSnap> },
    Unreadable(String),
}

/// Result of a budgeted tail probe used by `screen_follow.rs` (Item 10 / Findings 20 & 24).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BudgetedTailProbe {
    Value(u64),
    Absent,
    Inconclusive,
    Unreadable(String),
}

/// Check the latest action using the shared decoder and the remaining read budget.
pub(crate) fn probe_last_used_from_file_budgeted(f: &std::fs::File, len: u64, budget_bytes: &mut u64, bytes_read_out: &mut u64) -> BudgetedTailProbe {
    use olo_screen_codec::history_files::{self, ActionTail};
    match history_files::last_action_end_checked_budgeted(f, len, budget_bytes, bytes_read_out) {
        Ok(ActionTail::End(end)) => BudgetedTailProbe::Value(end),
        Ok(ActionTail::Absent) => BudgetedTailProbe::Absent,
        Ok(ActionTail::Limit) => BudgetedTailProbe::Inconclusive,
        Err(error) => BudgetedTailProbe::Unreadable(format!("couldn't read actions.jsonl: {error}")),
    }
}

/// Check the latest activity in a verified action log and keep its file stamp
/// for the confirmation guard.
pub(crate) fn probe_last_used_at(dir_fd: &OwnedFd) -> LastUsedProbe {
    let (file, meta) = match open_regular_at(dir_fd, "actions.jsonl") {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LastUsedProbe::Absent { meta: None },
        Err(e) => return LastUsedProbe::Unreadable(format!("couldn't read actions.jsonl: {e}")),
    };
    let snap: ActionsMetaSnap = (meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec());
    match olo_screen_codec::history_files::last_action_end_checked(&file, meta.len()) {
        Ok(Some(last_used)) => LastUsedProbe::Value { last_used, meta: snap },
        Ok(None) => LastUsedProbe::Absent { meta: Some(snap) },
        Err(error) => LastUsedProbe::Unreadable(format!("couldn't read actions.jsonl: {error}")),
    }
}

/// Tri-state session liveness verification for a pinned PID (Item 1 / Findings 5, 9, 11, 12).
#[derive(Debug, PartialEq, Eq)]
enum PidVerify {
    Alive,
    DeadOrUnrelated,
    Unverifiable(String),
}

fn fstat_dev_ino(fd: &OwnedFd) -> io::Result<(u64, u64)> {
    let folder = archive_directory(fd)?;
    Ok((folder.device, folder.inode))
}

pub(crate) fn archive_directory(fd: &OwnedFd) -> io::Result<ArchiveDirectory> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fstat` on a valid open directory fd.
    if unsafe { libc::fstat(fd.raw(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ArchiveDirectory { device: st.st_dev as u64, inode: st.st_ino as u64, changed: st.st_ctime as i64, changed_ns: st.st_ctime_nsec as i64 })
}

/// Whether process `pid` is screen `name`'s session in the runtime folder
/// `rt_path` (open as `rt_dir_fd`), for a guarded stop, delete or clear.
fn verify_session_process(name: &str, rt_dir_fd: &OwnedFd, rt_path: &Path, pid: i32, start_ticks: Option<u64>) -> PidVerify {
    if pid <= 0 {
        return PidVerify::Unverifiable(format!("descriptor for {name} has invalid session pid {pid}"));
    }
    verify_session_process_from(name, rt_dir_fd, rt_path, pid, start_ticks, |file| read_of_process(pid, file))
}

/// [`verify_session_process`], by what `read` gives of the process's `/proc`
/// files ([`read_of_process`]). The reading is an install's own
/// ([`session_environ_from`]). A session replaces itself in place after an
/// upgrade, and for a moment has no command line, or an environment that is
/// empty or cut short. Read as stopped then, a guarded delete took the
/// history and state of a screen that ran.
fn verify_session_process_from(name: &str, rt_dir_fd: &OwnedFd, rt_path: &Path, pid: i32, start_ticks: Option<u64>, read: impl FnMut(&str) -> Result<Option<(Vec<u8>, bool)>, String>) -> PidVerify {
    let unknown = |why: String| PidVerify::Unverifiable(format!("couldn't inspect session pid {pid}: {why}"));
    let environ = match session_environ_from(name, pid, start_ticks, read) {
        Ok(Some(environ)) => environ,
        Ok(None) => return PidVerify::DeadOrUnrelated,
        Err(why) => return unknown(why),
    };
    // (Where its settings are, among the entries read whole. With none
    // there, an environment that is cut or may be can have it in what is
    // missing, so which runtime folder the session belongs to isn't known.)
    let primary_settings = if olo_rex_link::screen_session_executable(&environ.cmdline) == Some(b"tabula-session") {
        b"TABULA_APP_SERVER_SETTINGS=".as_slice()
    } else {
        b"OLO_APP_SERVER_SETTINGS=".as_slice()
    };
    let has_primary = environ.whole.split(|b| *b == 0).any(|v| v.starts_with(primary_settings));
    if environ.cut && !has_primary {
        return unknown(environ_cut(pid));
    }
    let settings = olo_rex_link::screen_session_settings(&environ.cmdline, &environ.whole);
    // Item 1 (Findings 5, 9, 11, 12): compare runtime/settings directory identity
    // via `(dev, ino)` rather than raw path strings so symlinked spellings like
    // `/var/run/user/UID` vs `/run/user/UID` match. Treat any unexplained identity
    // mismatch on a live `olo-session` for `name` as an observation error (fail
    // closed, NEVER classify as stopped!).
    if let Some(settings) = settings.filter(|path| !path.is_empty()) {
        use std::os::unix::ffi::OsStrExt as _;
        let settings_path = Path::new(std::ffi::OsStr::from_bytes(settings));
        let absolute;
        let settings_path = if settings_path.is_relative() {
            let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
                return PidVerify::Unverifiable(format!("couldn't resolve session pid {pid}'s settings directory"));
            };
            absolute = cwd.join(settings_path);
            absolute.as_path()
        } else {
            settings_path
        };
        let Ok((rt_dev, rt_ino)) = fstat_dev_ino(rt_dir_fd) else {
            return PidVerify::Unverifiable(format!("couldn't stat runtime directory {}", rt_path.display()));
        };
        let Some(parent) = settings_path.parent() else {
            return PidVerify::Unverifiable(format!("session pid {pid} has invalid OLO_APP_SERVER_SETTINGS path"));
        };
        let parent_meta = match std::fs::metadata(parent) {
            Ok(m) if m.is_dir() => m,
            Ok(_) => {
                return PidVerify::Unverifiable(format!("session pid {pid} settings parent {} is not a directory", parent.display()));
            }
            Err(e) => {
                return PidVerify::Unverifiable(format!("couldn't verify session pid {pid} settings directory {}: {e}", parent.display()));
            }
        };
        if (parent_meta.dev(), parent_meta.ino()) != (rt_dev, rt_ino) {
            return PidVerify::Unverifiable(format!("session pid {pid} for {name} belongs to runtime directory {} rather than {}", parent.display(), rt_path.display()));
        }
    }
    PidVerify::Alive
}

/// Tri-state result of probing locked runtime dirs for a running session (Finding 5).
enum RunningProbe {
    Running { rt_idx: usize, screen: RuntimeScreen, pidfd: OwnedFd },
    Stopped,
    Unverifiable(String),
}

fn probe_running_in_locked_rts(locked: &[LockedRuntime], name: &str) -> RunningProbe {
    let fname = format!("{name}.json");
    let mut found: Option<(usize, RuntimeScreen, OwnedFd)> = None;
    for (idx, rt) in locked.iter().enumerate() {
        let (file, meta) = match open_regular_at(&rt.dir_fd, &fname) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return RunningProbe::Unverifiable(format!("couldn't read {}/{fname}: {e}", rt.path.display())),
        };
        if meta.len() > 64 * 1024 {
            return RunningProbe::Unverifiable(format!("{}/{fname} is too large", rt.path.display()));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        if let Err(e) = file.take(64 * 1024 + 1).read_to_end(&mut bytes) {
            return RunningProbe::Unverifiable(format!("couldn't read {}/{fname}: {e}", rt.path.display()));
        }
        let screen: RuntimeScreen = match serde_json::from_slice(&bytes) {
            Ok(s) => s,
            Err(e) => return RunningProbe::Unverifiable(format!("corrupt descriptor {}/{fname}: {e}", rt.path.display())),
        };
        if screen.name != name {
            return RunningProbe::Unverifiable(format!("descriptor {}/{fname} names {:?}, not {:?}", rt.path.display(), screen.name, name));
        }
        if screen.pid <= 0 {
            return RunningProbe::Unverifiable(format!("descriptor {}/{fname} has invalid pid {}", rt.path.display(), screen.pid));
        }
        let pidfd = match pidfd_open_result(screen.pid) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => continue,
            Err(e) => return RunningProbe::Unverifiable(format!("couldn't verify session pid {} via pidfd_open: {e}", screen.pid)),
        };
        match verify_session_process(name, &rt.dir_fd, &rt.path, screen.pid, screen.start_ticks) {
            PidVerify::Alive => {
                if pidfd_exited(&pidfd) {
                    continue;
                }
                if found.is_some() {
                    return RunningProbe::Unverifiable(format!("screen {name} appears running in multiple runtime directories"));
                }
                found = Some((idx, screen, pidfd));
            }
            PidVerify::DeadOrUnrelated => continue,
            PidVerify::Unverifiable(why) => return RunningProbe::Unverifiable(why),
        }
    }
    match found {
        Some((rt_idx, screen, pidfd)) => RunningProbe::Running { rt_idx, screen, pidfd },
        None => RunningProbe::Stopped,
    }
}

/// Phase 1 expectation check (Item 9 / Finding 25): check running-state and
/// `--expected-started` mismatches IMMEDIATELY BEFORE reading `actions.jsonl`,
/// so a proved state change (e.g. live screen against `--expected-started 0`)
/// returns exit `75` even if `actions.jsonl` is unreadable.
fn check_expected_started_state(name: &str, verb: GuardedVerb, expected: ExpectedScreen, running_started: Option<Option<u64>>) -> Result<(), GuardedError> {
    match verb {
        GuardedVerb::Stop => {
            let Some(live_started) = running_started else {
                return Err(GuardedError::Stale(format!("{name} isn't running any more")));
            };
            if let Some(exp_started) = expected.expected_started
                && (exp_started == 0 || live_started != Some(exp_started))
            {
                return Err(GuardedError::Stale(format!("{name} was started again since you asked")));
            }
        }
        GuardedVerb::Delete | GuardedVerb::Archive { .. } => {
            if running_started.is_some() {
                return Err(GuardedError::Stale(format!("{name} was started again since you asked")));
            }
            if let Some(exp_started) = expected.expected_started
                && exp_started > 0
            {
                return Err(GuardedError::Stale(format!("{name} isn't running any more")));
            }
        }
        GuardedVerb::ClearHistory => match (running_started, expected.expected_started) {
            (Some(_), Some(0)) => {
                return Err(GuardedError::Stale(format!("{name} was started again since you asked")));
            }
            (Some(live_started), Some(exp_started)) if live_started != Some(exp_started) => {
                return Err(GuardedError::Stale(format!("{name} was started again since you asked")));
            }
            (None, Some(exp_started)) if exp_started > 0 => {
                return Err(GuardedError::Stale(format!("{name} isn't running any more")));
            }
            _ => {}
        },
    }
    Ok(())
}

/// Phase 2 expectation check: compare observed `actual_last_used` against
/// `--expected-last-used` (`Some(0)` matches observed empty history).
fn check_expected_last_used(name: &str, expected_lu: Option<u64>, actual: Option<u64>) -> Result<(), GuardedError> {
    if let Some(exp_lu) = expected_lu {
        if actual.is_some_and(|at| exp_lu == 0 || at > exp_lu) {
            return Err(GuardedError::Stale(format!("{name} has newer activity since you asked")));
        }
        if exp_lu != 0 && actual != Some(exp_lu) {
            return Err(GuardedError::Stale(format!("{name}'s activity changed since you asked")));
        }
    }
    Ok(())
}

fn wait_pidfd(pidfd: &OwnedFd, max: Duration) -> bool {
    let deadline = Instant::now() + max;
    loop {
        if pidfd_exited(pidfd) {
            return true;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return pidfd_exited(pidfd);
        }
        let mut pfd = libc::pollfd { fd: pidfd.raw(), events: libc::POLLIN, revents: 0 };
        // SAFETY: valid owned pidfd.
        let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms_ceil(rem)) };
        if r > 0 && pfd.revents != 0 {
            return true;
        }
        if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return pidfd_exited(pidfd);
        }
    }
}

/// Wait until EVERY pidfd in `fds` has exited or `deadline` expires.
fn wait_all_pidfds(fds: &[&OwnedFd], deadline: Instant) -> bool {
    loop {
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(fds.len());
        for fd in fds {
            if !pidfd_exited(fd) {
                pfds.push(libc::pollfd { fd: fd.raw(), events: libc::POLLIN, revents: 0 });
            }
        }
        if pfds.is_empty() {
            return true;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return fds.iter().all(|fd| pidfd_exited(fd));
        }
        // SAFETY: `pfds` holds valid owned pidfds.
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms_ceil(rem)) };
        if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return fds.iter().all(|fd| pidfd_exited(fd));
        }
    }
}

/// Signal ONLY the verified `pidfd` (never a numeric PID or process group,
/// Findings 1 & 11), propagating non-`ESRCH` kernel errors.
fn signal_pidfd(pidfd: &OwnedFd, sig: i32) -> io::Result<()> {
    // SAFETY: `pidfd` pins the exact session process.
    let rc = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, pidfd.raw(), sig, std::ptr::null::<libc::siginfo_t>(), 0 as libc::c_uint) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(err) }
}

fn open_control_file_in_rt(rt: &LockedRuntime, lock_name: &str) -> Result<std::fs::File, GuardedError> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd as _;

    // SAFETY: `geteuid()` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let clock = CString::new(lock_name).map_err(|_| GuardedError::Usage("invalid control lock name".into()))?;
    // SAFETY: `rt.dir_fd` is our verified owned runtime dir fd; open non-blocking without following symlinks.
    let raw = unsafe { libc::openat(rt.dir_fd.raw(), clock.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if raw < 0 {
        return Err(GuardedError::Other(format!("couldn't open control lock {}/{lock_name}: {}", rt.path.display(), io::Error::last_os_error())));
    }
    // SAFETY: freshly opened owned file descriptor.
    let file = unsafe { std::fs::File::from_raw_fd(raw) };
    let meta = file.metadata().map_err(|e| GuardedError::Other(format!("couldn't stat control lock {}/{lock_name}: {e}", rt.path.display())))?;
    if !meta.file_type().is_file() || meta.uid() != uid {
        return Err(GuardedError::Other(format!("refusing unsafe control lock {}/{lock_name}", rt.path.display())));
    }
    Ok(file)
}

/// Keep exclusive control through the operation, checking legacy viewers
/// while the lock is held.
fn acquire_control_lock_in_rt(rt: &LockedRuntime, name: &str) -> Result<std::fs::File, GuardedError> {
    let file = open_control_file_in_rt(rt, &format!("{name}.control.lock"))?;
    loop {
        // SAFETY: non-blocking `flock` strictly ordered after `NAME.lifecycle.lock`.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN) {
            return Err(GuardedError::Other(format!("screen {name} is being controlled or acted on right now; try again in a moment")));
        }
        return Err(GuardedError::Other(format!("couldn't lock control for {name}: {err}")));
    }

    // While holding `NAME.control.lock`, inspect any legacy `NAME.control` marker inside `rt.dir_fd`.
    let ctl_name = format!("{name}.control");
    match open_regular_at(&rt.dir_fd, &ctl_name) {
        Ok((ctl_file, ctl_meta)) => {
            if ctl_meta.len() > 64 {
                return Err(GuardedError::Other(format!("refusing oversized control marker {}/{ctl_name}", rt.path.display())));
            }
            let mut bytes = Vec::new();
            ctl_file.take(65).read_to_end(&mut bytes).map_err(|e| GuardedError::Other(format!("couldn't read control marker {}/{ctl_name}: {e}", rt.path.display())))?;
            if let Some((pid, inline_ticks)) = parse_control_lock_meta(&bytes) {
                let mut sidecar = [0u8; 64];
                let side_ticks = file.read_at(&mut sidecar, 0).ok().and_then(|n| parse_control_lock_meta(&sidecar[..n])).filter(|(p, _)| *p == pid).and_then(|(_, t)| t);
                let expected_ticks = inline_ticks.or(side_ticks);
                if is_controller_pid_alive_with_ticks(pid, expected_ticks) {
                    return Err(GuardedError::Other(format!("screen {name} is being controlled right now; hand it back first")));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(GuardedError::Other(format!("couldn't inspect control marker {}/{ctl_name}: {e}", rt.path.display())));
        }
    }
    Ok(file)
}

/// Acquire and retain exclusive control locks across all locked runtime dirs
/// in canonical order (Item 5).
fn acquire_control_locks_in_rts(locked: &[LockedRuntime], name: &str) -> Result<Vec<std::fs::File>, GuardedError> {
    let mut guards = Vec::with_capacity(locked.len());
    for rt in locked {
        guards.push(acquire_control_lock_in_rt(rt, name)?);
    }
    Ok(guards)
}

/// Clean up a stale `NAME.control` marker while ALREADY holding the exclusive
/// `NAME.control.lock` fd (`stable_lock`), avoiding self-contention on `flock` (Item 5).
fn cleanup_stale_control_with_lock(rt: &LockedRuntime, name: &str, stable_lock: &std::fs::File) {
    use std::ffi::CString;
    use std::os::fd::FromRawFd as _;

    let ctl_name = format!("{name}.control");
    let Ok(cctl) = CString::new(ctl_name.as_str()) else { return };
    // SAFETY: valid owned runtime dir fd and validated component.
    let raw = unsafe { libc::openat(rt.dir_fd.raw(), cctl.as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if raw < 0 {
        return;
    }
    let file = unsafe { std::fs::File::from_raw_fd(raw) };
    let Ok(fm) = file.metadata() else { return };
    if !fm.file_type().is_file() {
        return;
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return;
    }
    let mut bytes = Vec::new();
    let live = file
        .try_clone()
        .ok()
        .and_then(|f| {
            let _ = f.take(65).read_to_end(&mut bytes);
            parse_control_lock_meta(&bytes)
        })
        .is_some_and(|(pid, inline_ticks)| {
            let mut sidecar = [0u8; 64];
            let side_ticks = stable_lock.read_at(&mut sidecar, 0).ok().and_then(|n| parse_control_lock_meta(&sidecar[..n])).filter(|(p, _)| *p == pid).and_then(|(_, t)| t);
            is_controller_pid_alive_with_ticks(pid, inline_ticks.or(side_ticks))
        });
    if !live && stat_at_nofollow(&rt.dir_fd, &ctl_name).is_ok_and(|id| id == (fm.dev(), fm.ino())) {
        unlink_at_ignore_enoent(&rt.dir_fd, &ctl_name);
        let _ = stable_lock.set_len(0);
    }
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

/// Query a screen compositor's window PIDs speaking the REAL newline-delimited
/// `olo_protocol` JSON wire format (`{"type":"list_windows"}\n` -> top-level
/// `"windows"` array, skipping any interleaved `{"type":"event",...}` lines),
/// bounded strictly by a single absolute `deadline` and capped reply bytes
/// (Items 3 & 6 / Finding 13).
fn query_compositor_window_pids_deadline(olo_socket: &Path, deadline: Instant) -> Option<Vec<u32>> {
    if Instant::now() >= deadline {
        return None;
    }
    let stream = connect_unix_nonblocking_deadline(olo_socket, deadline, None).ok()?;
    write_all_unix_deadline(&stream, b"{\"type\":\"list_windows\"}\n", deadline).ok()?;
    for _ in 0..64 {
        let line = read_line_unix_deadline(&stream, 2 * 1024 * 1024, deadline).ok()?;
        let reply: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        if reply.get("type").and_then(|t| t.as_str()) == Some("event") {
            continue;
        }
        let windows = reply.get("windows").and_then(|w| w.as_array())?;
        let mut pids: Vec<u32> = windows.iter().filter_map(|w| w.get("pid").and_then(|p| p.as_i64())).filter(|&p| p > 0).map(|p| p as u32).collect();
        pids.sort_unstable();
        pids.dedup();
        return Some(pids);
    }
    None
}

/// Mirror `crates/screen-pane/src/moving.rs::send_home` (Items 3 & 6 / Finding 13):
/// - Uses ONE absolute `deadline` across ALL sockets, non-blocking `connect`s,
///   writes, bounded reply reads, and arrival polling.
/// - Asks live `olo-wlproxy-*.sock` proxies to move windows home, using byte
///   paths when the runtime path cannot be sent as a single legacy field.
/// - Queries `s.olo_socket` with newline-delimited `{"type":"list_windows"}\n`
///   reading top-level `"windows"`, reads each PID's `OLO_HOME` JSON `MoveTo`,
///   sends `{"move": <MoveTo>}\n` to `olo-menus-PID.sock`, and waits up to
///   `deadline` for acknowledged windows to leave the screen.
fn send_home_best_effort_until(rt_parent: &Path, s: &RuntimeScreen, deadline: Instant) {
    let began = Instant::now();
    if began >= deadline {
        return;
    }
    let proxy_deadline = began + deadline.saturating_duration_since(began) / 2;
    let display_leaf = Path::new(&s.wayland_display).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !display_leaf.is_empty()
        && let Ok(rd) = std::fs::read_dir(rt_parent)
    {
        let proxied_new = rt_parent.join(format!("olo-{display_leaf}-proxied"));
        let proxied_old = rt_parent.join(format!("tabula-{display_leaf}-proxied"));
        let proxied = if proxied_new.exists() || !proxied_old.exists() { proxied_new } else { proxied_old };
        use std::os::unix::ffi::OsStrExt as _;
        let legacy = proxied.to_str().filter(|path| !path.is_empty() && *path != "-" && path.trim() == *path && !path.bytes().any(|byte| byte.is_ascii_whitespace() || byte == 0));
        let cmd = if let Some(path) = legacy {
            format!("home {path}\n")
        } else {
            use std::fmt::Write as _;
            let mut field = String::from("home-v4 p");
            for byte in proxied.as_os_str().as_bytes() {
                write!(&mut field, "{byte:02x}").unwrap();
            }
            field.push('\n');
            field
        };
        let mut socks: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_prefix("olo-wlproxy-").and_then(|n| n.strip_suffix(".sock")).and_then(|p| p.parse::<u32>().ok()).is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
            })
            .map(|e| e.path())
            .collect();
        socks.sort();
        let count = socks.len();
        for (index, sock) in socks.into_iter().enumerate() {
            let now = Instant::now();
            let Some(remaining) = proxy_deadline.checked_duration_since(now) else { break };
            let candidates = u32::try_from(count - index).unwrap_or(u32::MAX);
            let until = now + remaining / candidates;
            let exchange = |line: &[u8]| -> io::Result<String> {
                let stream = connect_unix_nonblocking_deadline(&sock, until, None)?;
                write_all_unix_deadline(&stream, line, until)?;
                read_line_unix_deadline(&stream, 4096, until)
            };
            if legacy.is_some() || exchange(b"version\n").ok().and_then(|line| line.strip_suffix('\n')?.strip_prefix("ok ")?.parse::<u32>().ok()).is_some_and(|version| version >= 4) {
                let _ = exchange(cmd.as_bytes());
            }
        }
    }

    if Instant::now() >= deadline {
        return;
    }
    let Some(pids) = query_compositor_window_pids_deadline(&s.olo_socket, deadline) else {
        return;
    };
    let mut moved_pids: Vec<u32> = Vec::new();
    for pid in pids {
        if Instant::now() >= deadline {
            return;
        }
        let Ok(env_bytes) = std::fs::read(format!("/proc/{pid}/environ")) else { continue };
        let Some(home_raw) = env_bytes.split(|b| *b == 0).find_map(|kv| kv.strip_prefix(b"OLO_HOME=")) else {
            continue;
        };
        let Ok(home_val) = serde_json::from_slice::<serde_json::Value>(home_raw) else {
            continue;
        };
        if !home_val.is_object() {
            continue;
        }
        let Ok(mut payload) = serde_json::to_vec(&json!({ "move": home_val })) else {
            continue;
        };
        payload.push(b'\n');
        let menus_sock = rt_parent.join(format!("olo-menus-{pid}.sock"));
        if let Ok(stream) = connect_unix_nonblocking_deadline(&menus_sock, deadline, None)
            && write_all_unix_deadline(&stream, &payload, deadline).is_ok()
            && let Ok(reply_line) = read_line_unix_deadline(&stream, 16 * 1024, deadline)
            && serde_json::from_str::<serde_json::Value>(reply_line.trim()).is_ok_and(|v| v.get("ok").and_then(|o| o.as_bool()) == Some(true))
        {
            moved_pids.push(pid);
        }
    }

    // Allow acknowledged kit moves to finish leaving the screen before signaling,
    // strictly within the same overall `deadline`.
    while !moved_pids.is_empty() && Instant::now() < deadline {
        let Some(left) = query_compositor_window_pids_deadline(&s.olo_socket, deadline) else {
            break;
        };
        if !left.iter().any(|p| moved_pids.contains(p)) {
            break;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50).min(rem));
    }
}

fn send_home_best_effort(rt_parent: &Path, s: &RuntimeScreen) {
    send_home_best_effort_until(rt_parent, s, Instant::now() + Duration::from_secs(3));
}

/// Parse `(state, ppid, start_ticks)` from `/proc/<pid>/stat`.
fn parse_proc_stat(stat: &[u8]) -> Option<(u8, i32, u64)> {
    // Linux comm can contain arbitrary bytes and closing parentheses.
    let end = stat.iter().rposition(|&byte| byte == b')')?;
    let mut fields = stat[end + 1..].split(|byte| byte.is_ascii_whitespace()).filter(|field| !field.is_empty());
    let [state] = fields.next()? else { return None };
    if !state.is_ascii_alphabetic() {
        return None;
    }
    let ppid = std::str::from_utf8(fields.next()?).ok()?.parse::<i32>().ok()?;
    let start_ticks = std::str::from_utf8(fields.nth(17)?).ok()?.parse::<u64>().ok()?;
    Some((*state, ppid, start_ticks))
}

pub(crate) fn read_proc_stat(pid: i32) -> io::Result<(u8, i32, u64)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
    parse_proc_stat(&stat).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed process stat"))
}

fn proc_state_ppid_start(pid: i32) -> Option<(u8, i32, u64)> {
    read_proc_stat(pid).ok()
}

fn read_proc_parent(pid: i32) -> io::Result<i32> {
    let status = std::fs::read(format!("/proc/{pid}/status"))?;
    status
        .split(|&byte| byte == b'\n')
        .find_map(|line| line.strip_prefix(b"PPid:"))
        .and_then(|value| std::str::from_utf8(value).ok()?.trim().parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process parent"))
}

struct ProcSnapshot {
    parent: i32,
    state_and_start: Option<(u8, u64)>,
}

/// Keep a known parent edge even if stat was unavailable at snapshot time.
fn snapshot_process(pid: i32, read_stat: &impl Fn(i32) -> io::Result<(u8, i32, u64)>) -> Result<Option<ProcSnapshot>, String> {
    if let Ok((state, parent, start)) = read_stat(pid) {
        return Ok(Some(ProcSnapshot { parent, state_and_start: Some((state, start)) }));
    }
    let pin = match pidfd_open_result(pid) {
        Ok(fd) => fd,
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(error) => return Err(format!("couldn't pin process {pid} after stat failed: {error}")),
    };
    if pidfd_exited(&pin) {
        return Ok(None);
    }
    let parent = read_proc_parent(pid);
    if pidfd_exited(&pin) {
        return Ok(None);
    }
    let parent = parent.map_err(|error| format!("couldn't verify live process {pid} parent: {error}"))?;
    Ok(Some(ProcSnapshot { parent, state_and_start: None }))
}

fn live_proc_field(pid: i32, pin: &OwnedFd, field: &str) -> Result<Option<Vec<u8>>, String> {
    let result = std::fs::read(format!("/proc/{pid}/{field}"));
    if pidfd_exited(pin) {
        return Ok(None);
    }
    result.map(Some).map_err(|error| format!("couldn't inspect session process {pid} {field}: {error}"))
}

fn child_settings_directory(pid: i32, settings: &[u8]) -> io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt as _;
    let settings = Path::new(std::ffi::OsStr::from_bytes(settings));
    let path = if settings.is_relative() { PathBuf::from(format!("/proc/{pid}/cwd")).join(settings) } else { settings.to_owned() };
    let parent = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "settings file has no parent directory"))?;
    let metadata = std::fs::metadata(parent)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "settings parent is not a directory"));
    }
    Ok((metadata.dev(), metadata.ino()))
}

/// Snapshot and pin via `pidfd_open` every live verified descendant process of
/// `session_pid` (whose start ticks match `session_start_ticks`) BEFORE sending
/// `SIGKILL` to a wedged/suspended session supervisor (Item 4: prevents forced
/// Stop from leaving a live compositor behind and trashing an active profile).
fn collect_verified_session_descendants(session_pid: i32, session_start_ticks: u64, name: &str, rt_dir_fd: &OwnedFd, session_pidfd: &OwnedFd) -> Result<Vec<(i32, OwnedFd)>, String> {
    collect_verified_session_descendants_with_stat(session_pid, session_start_ticks, name, rt_dir_fd, session_pidfd, read_proc_stat)
}

fn collect_verified_session_descendants_with_stat(
    session_pid: i32,
    session_start_ticks: u64,
    name: &str,
    rt_dir_fd: &OwnedFd,
    session_pidfd: &OwnedFd,
    read_stat: impl Fn(i32) -> io::Result<(u8, i32, u64)>,
) -> Result<Vec<(i32, OwnedFd)>, String> {
    let rd = std::fs::read_dir("/proc").map_err(|e| format!("couldn't scan /proc to verify session children: {e}"))?;
    let mut proc_map = std::collections::HashMap::new();
    for entry in rd {
        let entry = entry.map_err(|error| format!("couldn't read /proc entry: {error}"))?;
        let Ok(s) = entry.file_name().into_string() else { continue };
        let Ok(pid) = s.parse::<i32>() else { continue };
        if pid <= 1 {
            continue;
        }
        if let Some(info) = snapshot_process(pid, &read_stat)? {
            proc_map.insert(pid, info);
        }
    }
    if pidfd_exited(session_pidfd) {
        return Ok(Vec::new());
    }
    if proc_map.get(&session_pid).and_then(|entry| entry.state_and_start).is_none_or(|(_, st)| st != session_start_ticks) {
        return Err(format!("session pid {session_pid} identity changed while inspecting children"));
    }

    let rt_id = fstat_dev_ino(rt_dir_fd).map_err(|error| format!("couldn't stat runtime directory: {error}"))?;
    let Some(root_command) = live_proc_field(session_pid, session_pidfd, "cmdline")? else { return Ok(Vec::new()) };
    if root_command.is_empty() {
        return Err(format!("couldn't identify session pid {session_pid} command"));
    }
    let root_scope: Option<std::sync::Arc<[u8]>> = olo_rex_link::is_screen_session_command(&root_command).then(|| root_command.into());
    let mut children = std::collections::HashMap::<i32, Vec<_>>::new();
    for (pid, ProcSnapshot { parent, state_and_start }) in proc_map {
        if pid != session_pid && pid != parent {
            children.entry(parent).or_default().push((pid, state_and_start));
        }
    }

    // Visit a branch only after its parent has passed the identity checks.
    // Ordinary children inherit the nearest session's environment spelling.
    let mut pending = vec![(session_pid, session_start_ticks, root_scope)];
    let mut pinned = Vec::new();
    while let Some((parent, parent_start, inherited)) = pending.pop() {
        if pidfd_exited(session_pidfd) {
            break;
        }
        let Some(branches) = children.remove(&parent) else { continue };
        for (cpid, snapshot) in branches {
            if snapshot.is_some_and(|(state, start)| start < parent_start || matches!(state, b'Z' | b'X' | b'x')) {
                continue;
            }
            let cfd = match pidfd_open_result(cpid) {
                Ok(fd) => fd,
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => continue,
                Err(e) => return Err(format!("couldn't pin session child pid {cpid}: {e}")),
            };
            // Re-verify child identity and the branch after pinning.
            let (state2, parent2, start2) = match read_stat(cpid) {
                Ok(stat) => stat,
                Err(_) if pidfd_exited(&cfd) => continue,
                Err(error) => return Err(format!("couldn't inspect session child pid {cpid} stat: {error}")),
            };
            if matches!(state2, b'Z' | b'X' | b'x') || start2 < parent_start || snapshot.is_some_and(|(_, start)| start != start2) || parent2 != parent || pidfd_exited(&cfd) {
                continue;
            }
            let Some(cmdline) = live_proc_field(cpid, &cfd, "cmdline")? else { continue };
            if cmdline.is_empty() {
                return Err(format!("couldn't identify session child pid {cpid} command"));
            }
            let Some(env_bytes) = live_proc_field(cpid, &cfd, "environ")? else { continue };
            let nested = olo_rex_link::is_screen_session_command(&cmdline);
            let scope = if nested { Some(std::sync::Arc::<[u8]>::from(cmdline)) } else { inherited.clone() };
            let (screen, settings) = if let Some(command) = &scope {
                (olo_rex_link::screen_session_name(command, &env_bytes), olo_rex_link::screen_session_settings(command, &env_bytes))
            } else {
                let field = |key: &[u8]| env_bytes.split(|b| *b == 0).find_map(|v| v.strip_prefix(key));
                (field(b"OLO_SCREEN="), field(b"OLO_APP_SERVER_SETTINGS="))
            };
            if screen.is_some_and(|scr| scr != name.as_bytes()) || (nested && screen.is_none()) {
                continue;
            }
            if let Some(settings) = settings.filter(|path| !path.is_empty()) {
                match child_settings_directory(cpid, settings) {
                    Ok(identity) if identity == rt_id => {}
                    Ok(_) => continue,
                    Err(_) if pidfd_exited(&cfd) => continue,
                    Err(error) => return Err(format!("couldn't verify session child pid {cpid} settings directory: {error}")),
                }
            }
            if pidfd_exited(&cfd) {
                continue;
            }
            pending.push((cpid, start2, scope));
            pinned.push((cpid, cfd));
        }
    }
    Ok(pinned)
}

/// Only remove legacy settings if the file can't describe another screen.
fn unlink_screen_settings_if_not_descriptor(rt: &LockedRuntime, name: &str) {
    let settings_name = format!("{name}-settings.json");
    let other_name = format!("{name}-settings");
    let _other_lock = if valid_name(&other_name) {
        let Ok(lock) = lock_lifecycle_at_deadline(&rt.dir_fd, &rt.path, &other_name, Instant::now(), Duration::ZERO) else { return };
        Some(lock)
    } else {
        None
    };

    let (file, meta) = match open_regular_at(&rt.dir_fd, &settings_name) {
        Ok(v) => v,
        Err(_) => return,
    };
    if meta.len() > 256 * 1024 {
        return;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if file.take(256 * 1024 + 1).read_to_end(&mut bytes).is_err() {
        return;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    let Some(obj) = val.as_object() else {
        return;
    };
    // Any runtime screen descriptor field marks this file as belonging to screen
    // `<NAME>-settings` rather than `<NAME>`'s app_server settings: preserve it!
    if obj.contains_key("olo_socket") || obj.contains_key("tabula_socket") || obj.contains_key("pid") || obj.contains_key("wayland_display") || obj.contains_key("name") {
        return;
    }
    if stat_at_nofollow(&rt.dir_fd, &settings_name).is_ok_and(|id| id == (meta.dev(), meta.ino())) {
        unlink_at_ignore_enoent(&rt.dir_fd, &settings_name);
    }
}

/// Record a successful guarded `stop` in `actions.jsonl` while still holding
/// `NAME.lifecycle.lock`, using the ALREADY-PINNED `pinned_state_dir` fd (never
/// reopening by name after signaling — Item 7), opening `actions.jsonl`
/// non-blocking and checking `is_file()` (FIFO-safe — Item 6), and prepending
/// `\n` when an existing non-empty file lacks a trailing newline (Item 7).
/// Returns any recording failure explicitly so the caller can surface it
/// separately from the completed process stop (Item 6).
fn record_stop_action_locked(pinned_state_dir: Option<&OwnedFd>, state_root_fd: Option<&OwnedFd>, state_root: &Path, name: &str, at_ms: u64, elapsed_ms: u64) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::fd::AsFd as _;

    let owned_dir_fd: Option<OwnedFd>;
    let dir_fd: &OwnedFd = if let Some(dfd) = pinned_state_dir {
        dfd
    } else {
        let owned_root_fd: Option<OwnedFd>;
        let rfd: &OwnedFd = if let Some(r) = state_root_fd {
            r
        } else {
            std::fs::create_dir_all(state_root).map_err(|e| format!("couldn't create screens state folder: {e}"))?;
            owned_root_fd = Some(open_verified_owned_dir(state_root, false).map_err(|e| format!("couldn't open screens state folder: {e}"))?);
            owned_root_fd.as_ref().unwrap()
        };
        let cname = CString::new(name).map_err(|_| format!("invalid screen name {name:?}"))?;
        // SAFETY: `rfd` is our verified owned state root fd.
        unsafe {
            libc::mkdirat(rfd.raw(), cname.as_ptr(), 0o755);
        }
        let raw = unsafe { libc::openat(rfd.raw(), cname.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(format!("couldn't open screen folder {name:?}: {}", io::Error::last_os_error()));
        }
        owned_dir_fd = Some(OwnedFd::new(raw));
        owned_dir_fd.as_ref().unwrap()
    };

    let _actions = olo_screen_codec::history_files::lock_actions(dir_fd.as_fd(), false).map_err(|e| format!("couldn't lock action log: {e}"))?;
    let line = json!({ "at": at_ms, "ms": elapsed_ms, "kind": "stop", "args": [] });
    olo_screen_codec::history_files::append_action_locked(dir_fd.as_fd(), &line.to_string()).map_err(|e| format!("couldn't append stop action: {e}"))
}

fn stop_term_wait() -> Duration {
    if allow_test_screen_caps()
        && let Some(ms) = std::env::var("OLO_SCREEN_STOP_TERM_MS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&ms| ms >= 50)
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(5)
}

struct StopStateTarget<'a> {
    pinned_dir: Option<&'a OwnedFd>,
    root_fd: Option<&'a OwnedFd>,
    root_path: &'a Path,
}

/// Escalate a wedged/suspended session supervisor after `SIGTERM` times out:
/// inspect `/proc/<pid>/stat` BEFORE sending `SIGSTOP` (to preserve prior `T`/`t`
/// state and recover `session_start_ticks` if missing), fail closed if start
/// ticks remain unavailable while the supervisor is still alive, send `SIGCONT`
/// on descendant-scan error if WE stopped the supervisor, then terminate both
/// supervisor and verified descendants via pidfd (Item 4 + agy-review F5).
fn force_stop_supervisor_and_descendants(
    name: &str,
    session_pid: i32,
    mut session_start_ticks: Option<u64>,
    pidfd: &OwnedFd,
    read_stat: impl FnOnce(i32) -> Option<(u8, i32, u64)>,
    mut collect_descendants: impl FnMut(u64) -> Result<Vec<(i32, OwnedFd)>, String>,
) -> Result<(), GuardedError> {
    let pre_stat = read_stat(session_pid);
    if session_start_ticks.is_none() {
        session_start_ticks = pre_stat.map(|(_, _, ticks)| ticks);
    }
    if pidfd_exited(pidfd) {
        return Ok(());
    }
    let Some(ticks) = session_start_ticks else {
        return Err(GuardedError::Other(format!("screen {name} forced stop incomplete (couldn't read session start time to verify children)")));
    };
    let Some((state, _, actual)) = pre_stat.filter(|(_, _, start)| *start == ticks) else {
        return Err(GuardedError::Other(format!("screen {name} forced stop incomplete (couldn't verify the supervisor)")));
    };
    let was_stopped = matches!(state, b'T' | b't');
    if !was_stopped {
        signal_pidfd(pidfd, libc::SIGSTOP).map_err(|e| GuardedError::Other(format!("couldn't pause screen {name}: {e}")))?;
    }
    // A child can start another helper while its parent is being inspected.
    // Compare two verified snapshots while holding the first set of pins.
    // Never signal an earlier snapshot after a process leaves the branch.
    let checked = (|| {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut previous = collect_descendants(actual)?;
        previous.sort_unstable_by_key(|(pid, _)| *pid);
        for _ in 0..3 {
            if Instant::now() >= deadline {
                break;
            }
            let mut current = collect_descendants(actual)?;
            current.sort_unstable_by_key(|(pid, _)| *pid);
            if previous.len() == current.len() && previous.iter().zip(&current).all(|((pid, pin), (next, _))| pid == next && !pidfd_exited(pin)) {
                signal_pidfd(pidfd, libc::SIGKILL).map_err(|e| format!("couldn't end the supervisor: {e}"))?;
                return Ok(current);
            }
            previous = current;
        }
        Err("the screen's child processes kept changing".to_owned())
    })();
    let descendants = match checked {
        Ok(list) => list,
        Err(why) => {
            if !was_stopped {
                let _ = signal_pidfd(pidfd, libc::SIGCONT);
            }
            return Err(GuardedError::Other(format!("screen {name} forced stop incomplete ({why})")));
        }
    };
    for (_, cfd) in &descendants {
        let _ = signal_pidfd(cfd, libc::SIGTERM);
    }
    let child_refs: Vec<&OwnedFd> = descendants.iter().map(|(_, fd)| fd).collect();
    if !child_refs.is_empty() && !wait_all_pidfds(&child_refs, Instant::now() + Duration::from_millis(400)) {
        for (_, cfd) in &descendants {
            if !pidfd_exited(cfd) {
                signal_pidfd(cfd, libc::SIGKILL).map_err(|e| GuardedError::Other(format!("couldn't end screen {name} child process: {e}")))?;
            }
        }
    }
    let mut all_fds: Vec<&OwnedFd> = Vec::with_capacity(1 + child_refs.len());
    all_fds.push(pidfd);
    all_fds.extend(child_refs);
    let _ = wait_all_pidfds(&all_fds, Instant::now() + Duration::from_secs(2));
    if !pidfd_exited(pidfd) || descendants.iter().any(|(_, fd)| !pidfd_exited(fd)) {
        return Err(GuardedError::Other(format!("screen {name} is still ending (session or child processes remain alive)")));
    }
    Ok(())
}

fn stop_screen_in_process(rt: &LockedRuntime, state: StopStateTarget<'_>, name: &str, s: &RuntimeScreen, pidfd: &OwnedFd, control_lock: &std::fs::File) -> Result<Option<String>, GuardedError> {
    let began_ms = now_ms();
    let session_start_ticks = proc_start_ticks(s.pid);

    // Items 3, 5 & 6: return moved windows home while RETAINING `control_lock`
    // and under ONE single absolute deadline (non-blocking connect + bounded reads).
    if let Some(rt_parent) = rt.path.parent() {
        send_home_best_effort(rt_parent, s);
    }

    // Findings 1 & 11: signal ONLY the pinned session pidfd first (clean shutdown).
    signal_pidfd(pidfd, libc::SIGTERM).map_err(|e| GuardedError::Other(format!("couldn't signal screen {name}: {e}")))?;
    if !wait_pidfd(pidfd, stop_term_wait()) {
        force_stop_supervisor_and_descendants(name, s.pid, session_start_ticks, pidfd, proc_state_ppid_start, |ticks| collect_verified_session_descendants(s.pid, ticks, name, &rt.dir_fd, pidfd))?;
    }
    if !pidfd_exited(pidfd) {
        return Err(GuardedError::Other(format!("screen {name} is still ending")));
    }

    // Items 2, 5, 9 & 14: unlink ONLY inside the pinned runtime directory fd,
    // preserving `<NAME>-settings.json` when it is another screen's descriptor.
    unlink_at_ignore_enoent(&rt.dir_fd, &format!("{name}.json"));
    unlink_at_ignore_enoent(&rt.dir_fd, &format!("{name}-settings.conf"));
    unlink_screen_settings_if_not_descriptor(rt, name);
    unlink_at_ignore_enoent(&rt.dir_fd, &format!("{name}.owner.json"));
    if let Ok(views_fd) = open_verified_subdir(&rt.path, "views") {
        unlink_at_ignore_enoent(&views_fd, &format!("record-{name}.rgba"));
        unlink_at_ignore_enoent(&views_fd, &format!("record-{name}.rgba.part"));
    }
    cleanup_stale_control_with_lock(rt, name, control_lock);

    // Items 6 & 7: record `"stop"` in History/Stats via pinned state dir fd while
    // still holding `NAME.lifecycle.lock`, surfacing any recording error separately.
    let rec_err = record_stop_action_locked(state.pinned_dir, state.root_fd, state.root_path, name, began_ms, now_ms().saturating_sub(began_ms)).err();
    Ok(rec_err)
}

fn xdg_trash_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(".local/share")).join("Trash")
}

fn percent_encode_trash_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let mut out = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Local-time Freedesktop Trash `DeletionDate` (`YYYY-MM-DDTHH:MM:SS`),
/// matching `crates/xdg/src/trash.rs::format_iso_now` without writing the
/// musl-deprecated `libc::time_t` type alias (Finding 27).
fn deletion_date_now() -> String {
    // SAFETY: `libc::time(null)` returns current epoch seconds in the platform's
    // native time integer type; `localtime_r` writes into our stack `tm`.
    let (ok, tm) = unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        let ok = !libc::localtime_r(&t, &mut tm).is_null();
        (ok, tm)
    };
    if ok { format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec) } else { "1970-01-01T00:00:00".to_owned() }
}

/// Linux `renameat2` `RENAME_NOREPLACE` flag (kernel UAPI constant = 1).
const RENAME_NOREPLACE: libc::c_uint = 1;

fn stat_at_nofollow(dir_fd: &OwnedFd, name: &str) -> io::Result<(u64, u64)> {
    let c = std::ffi::CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in name"))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid dirfd, NUL-terminated component, valid stat out-pointer.
    if unsafe { libc::fstatat(dir_fd.raw(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((st.st_dev as u64, st.st_ino as u64))
}

fn renameat2_noreplace(old_dir: &OwnedFd, old_name: &str, new_dir: &OwnedFd, new_name: &str) -> io::Result<()> {
    let cold = std::ffi::CString::new(old_name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in old name"))?;
    let cnew = std::ffi::CString::new(new_name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in new name"))?;
    // SAFETY: valid pinned directory fds and NUL-terminated single filename components.
    let rc = unsafe { libc::syscall(libc::SYS_renameat2, old_dir.raw(), cold.as_ptr(), new_dir.raw(), cnew.as_ptr(), RENAME_NOREPLACE) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Unlink `info_name` inside `info_fd` ONLY if it still has our expected inode
/// AND exact `expected_body` (avoiding clobbering a `.trashinfo` concurrently
/// overwritten by another writer).
fn unlink_own_trashinfo(info_fd: &OwnedFd, info_name: &str, expected_id: (u64, u64), expected_body: &[u8]) {
    let Ok((f, m)) = open_regular_at(info_fd, info_name) else { return };
    if (m.dev(), m.ino()) != expected_id || m.len() != expected_body.len() as u64 {
        return;
    }
    let mut cur = Vec::with_capacity(expected_body.len());
    if f.take(expected_body.len() as u64 + 1).read_to_end(&mut cur).is_ok() && cur == expected_body {
        unlink_at_ignore_enoent(info_fd, info_name);
    }
}

/// Move verified screen directory `state_root_fd/name` (pinned at `expected_dev_ino`)
/// into Freedesktop Trash via two-step staging + same-volume `renameat2(RENAME_NOREPLACE)`
/// (Item 8 / Findings 2, 3, 14 & 27):
/// 1. Atomically move `state_root_fd/name` into a private staging name inside the
///    same pinned `state_root_fd` and verify the STAGED inode matches `expected_dev_ino`.
///    On mismatch, restore via `RENAME_NOREPLACE` (retaining both entries if `name`
///    is already occupied) and return `Stale` without trashing the replacement!
/// 2. Publish `stage_name` -> `Trash/files/<stem>` via `RENAME_NOREPLACE` only after
///    identity is proved. On `EXDEV` or fatal error, restore `stage_name` -> `name`
///    via `RENAME_NOREPLACE`, unlink only our unmodified `.trashinfo`, and return error.
fn trash_screen_pinned_with_hooks(
    state_root: &Path,
    state_root_fd: &OwnedFd,
    expected_dev_ino: (u64, u64),
    trash_root: &Path,
    name: &str,
    mut before_stage: impl FnMut(),
    mut before_publish: impl FnMut(&str) -> Option<io::Error>,
) -> Result<(), GuardedError> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd as _;
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

    let screen_dir = state_root.join(name);
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    let files_fd = open_verified_owned_dir(&files_dir, true).map_err(|e| GuardedError::Other(format!("{}: {e}", files_dir.display())))?;
    let info_fd = open_verified_owned_dir(&info_dir, true).map_err(|e| GuardedError::Other(format!("{}: {e}", info_dir.display())))?;

    // Step 1: Move `state_root_fd/name` into a private staging name in the same
    // pinned parent directory, then verify the STAGED inode matches `expected_dev_ino`.
    before_stage();
    let pid = std::process::id();
    let stage_name = loop {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = format!(".delete-stage-{name}-{pid}-{seq}");
        match renameat2_noreplace(state_root_fd, name, state_root_fd, &cand) {
            Ok(()) => break cand,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(libc::EEXIST) || e.raw_os_error() == Some(libc::ENOTEMPTY) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(GuardedError::Stale(format!("{name} was removed since you asked")));
            }
            Err(e) => {
                return Err(GuardedError::Other(format!("couldn't stage {name:?} for Trash: {e}")));
            }
        }
    };

    // Helper: restore staged dir back to `name` via `RENAME_NOREPLACE` (retaining
    // both if another entry already occupies `name`).
    let restore_staged = || {
        let _ = renameat2_noreplace(state_root_fd, &stage_name, state_root_fd, name);
    };

    match stat_at_nofollow(state_root_fd, &stage_name) {
        Ok(staged_id) if staged_id == expected_dev_ino => {}
        _ => {
            restore_staged();
            return Err(GuardedError::Stale(format!("{name} was started again since you asked")));
        }
    }

    // Step 2: Now `stage_name` is proved to be the exact pinned inode and hidden
    // from other callers under `name`; reserve `.trashinfo` and publish to Trash.
    let encoded_path = percent_encode_trash_path(&screen_dir);
    let date = deletion_date_now();
    let info_body = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate={date}\n");

    for n in 1..=10_000u32 {
        let stem = if n == 1 { name.to_owned() } else { format!("{name}.{n}") };
        let info_name = format!("{stem}.trashinfo");
        if exists_at(&files_fd, &stem) {
            continue;
        }
        let cinfo = CString::new(info_name.as_str()).map_err(|_| {
            restore_staged();
            GuardedError::Other("invalid trashinfo name".into())
        })?;
        // SAFETY: `info_fd` is our verified owned directory fd; `O_CREAT | O_EXCL | O_NOFOLLOW` reserves exclusively.
        let raw = unsafe { libc::openat(info_fd.raw(), cinfo.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
        if raw < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            restore_staged();
            return Err(GuardedError::Other(format!("{}/{info_name}: {err}", info_dir.display())));
        }
        // SAFETY: freshly created exclusively owned file descriptor.
        let mut info_file = unsafe { std::fs::File::from_raw_fd(raw) };
        let info_id = info_file.metadata().map(|m| (m.dev(), m.ino())).unwrap_or((0, 0));
        if let Err(e) = info_file.write_all(info_body.as_bytes()).and_then(|()| info_file.sync_all()) {
            drop(info_file);
            unlink_at_ignore_enoent(&info_fd, &info_name);
            restore_staged();
            return Err(GuardedError::Other(format!("{}/{info_name}: {e}", info_dir.display())));
        }
        drop(info_file);

        let rename_res = match before_publish(&stem) {
            Some(injected_err) => Err(injected_err),
            None => renameat2_noreplace(state_root_fd, &stage_name, &files_fd, &stem),
        };
        match rename_res {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(libc::EEXIST) || e.raw_os_error() == Some(libc::ENOTEMPTY) => {
                // Remove ONLY our own unmodified `.trashinfo` (never touch `Trash/files/<stem>` or another writer's info) and try next slot.
                unlink_own_trashinfo(&info_fd, &info_name, info_id, info_body.as_bytes());
                continue;
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                unlink_own_trashinfo(&info_fd, &info_name, info_id, info_body.as_bytes());
                restore_staged();
                return Err(GuardedError::Other(format!("couldn't move {name:?} to Trash across filesystems (source left intact)")));
            }
            Err(e) => {
                unlink_own_trashinfo(&info_fd, &info_name, info_id, info_body.as_bytes());
                restore_staged();
                return Err(GuardedError::Other(format!("couldn't move {name:?} to Trash: {e}")));
            }
        }
    }
    restore_staged();
    Err(GuardedError::Other("couldn't reserve a Trash entry name".into()))
}

/// The caller holds both lifecycle and recorder locks.
fn clear_history_pinned_with_hook(
    state_dir_fd: &OwnedFd,
    name: &str,
    expected_actions_meta: Option<Option<ActionsMetaSnap>>,
    before_actions: impl FnOnce(),
    clear_runtime: impl FnOnce() -> io::Result<()>,
) -> Result<(), GuardedError> {
    use olo_screen_codec::history_files::{self, ClearError};
    use std::os::fd::AsFd as _;
    let expected_actions_meta = match expected_actions_meta {
        Some(stamp) => stamp,
        None => history_files::action_stamp(state_dir_fd.as_fd()).map_err(|e| GuardedError::Other(format!("couldn't check {name}'s activity: {e}")))?,
    };
    history_files::clear(state_dir_fd.as_fd(), expected_actions_meta, before_actions, clear_runtime).map_err(|e| match e {
        ClearError::NewerActivity => GuardedError::Stale(format!("{name} has newer activity since you asked")),
        ClearError::Files(e) => GuardedError::Other(format!("couldn't clear {name}'s history: {e}")),
    })
}

fn reclaim_screen_scratch(base: &Path, label: &str, name: &str) {
    let Ok(base) = open_verified_owned_dir(base, false) else { return };
    let prefix = format!("{label}-{name}-");
    reclaim_stale_temp_dirs(&base, |entry| {
        let Some(tail) = entry.strip_prefix(prefix.as_bytes()) else { return false };
        let mut fields = tail.split(|&b| b == b'-');
        (0..3).all(|_| fields.next().is_some_and(|f| !f.is_empty() && f.iter().all(u8::is_ascii_digit))) && fields.next().is_none()
    });
}

fn clear_history_runtime(runtimes: &[LockedRuntime], name: &str) -> io::Result<()> {
    use std::os::fd::AsFd as _;
    for rt in runtimes {
        olo_screen_codec::history_files::clear_runtime(rt.dir_fd.as_fd(), name)?;
        reclaim_screen_scratch(&rt.path.join("views"), "stream", name);
    }
    Ok(())
}

struct GuardedPaths<'a> {
    rt_dirs: &'a [PathBuf],
    state_root: &'a Path,
    trash_root: &'a Path,
}

struct KeptSession {
    pid: i32,
    pinned: OwnedFd,
    token: Option<[u8; 16]>,
}

#[cfg(test)]
fn run_guarded_action_with_hook(paths: &GuardedPaths<'_>, verb: GuardedVerb, name: &str, expected: ExpectedScreen, after_check: impl FnOnce()) -> Result<Option<String>, GuardedError> {
    run_guarded_action(paths, verb, name, expected, None, after_check)
}

/// Core atomic check + act under canonical `NAME.lifecycle.lock`(s) and retained
/// `NAME.control.lock`(s) with pinned runtime & state directory descriptors
/// (Items 1–9). Returns `Ok(Some(warning))` if a completed Stop failed to record
/// its history entry so the caller surfaces the recording error separately.
fn run_guarded_action(
    paths: &GuardedPaths<'_>,
    verb: GuardedVerb,
    name: &str,
    expected: ExpectedScreen,
    kept: Option<KeptSession>,
    after_check: impl FnOnce(),
) -> Result<Option<String>, GuardedError> {
    let timeout = lifecycle_lock_timeout();
    let until = Instant::now() + timeout;
    let probe = |locked: &[LockedRuntime]| match probe_running_in_locked_rts(locked, name) {
        RunningProbe::Running { rt_idx, screen, pidfd } => Ok(Some((rt_idx, screen, pidfd))),
        RunningProbe::Stopped => Ok(None),
        RunningProbe::Unverifiable(why) => Err(GuardedError::Other(why)),
    };
    let mut locked_rts = acquire_runtime_locks(paths.rt_dirs, name, timeout, true)?;
    let mut running = probe(&locked_rts)?;
    // The keeper pinned the original session before waiting for the tab.
    // Its name might have changed hands while the lifecycle lock was busy.
    if let Some(kept) = kept
        && (pidfd_exited(&kept.pinned) || running.as_ref().is_none_or(|(_, screen, _)| screen.pid != kept.pid || screen.launch_token != kept.token))
    {
        return Ok(None);
    }

    // Item 9 (Finding 25): check already-proved state / `expected_started`
    // mismatches BEFORE opening `actions.jsonl`!
    check_expected_started_state(name, verb, expected, running.as_ref().map(|(_, s, _)| s.started))?;
    if let Some(pid) = expected.expected_pid
        && running.as_ref().is_none_or(|(_, screen, _)| screen.pid != pid)
    {
        return Err(GuardedError::Stale(format!("{name} was started again since you asked")));
    }
    // A confirmed Stop gives the current action time to finish. It may
    // need the lifecycle lock for its history entry. Check the pinned
    // launch again after waiting, then check the latest activity below.
    let _turn = if verb == GuardedVerb::Stop && expected.expected_started.is_some() && expected.expected_last_used.is_some() {
        let (idx, previous, pinned) = running.as_ref().unwrap();
        let rt = &locked_rts[*idx];
        let request = open_control_file_in_rt(rt, &olo_rex_link::ScreenControlRequest::file_name(name))?;
        let actions = open_control_file_in_rt(rt, &format!("{name}.control.lock"))?;
        drop(locked_rts);
        let stale = || GuardedError::Stale(format!("{name} was replaced while waiting to stop it"));
        let pending =
            olo_rex_link::ScreenControlRequest::wait(request, &actions, until, &|| !pidfd_exited(pinned)).map_err(|error| if pidfd_exited(pinned) { stale() } else { GuardedError::Other(error) })?;
        locked_rts = acquire_runtime_locks(paths.rt_dirs, name, until.saturating_duration_since(Instant::now()), true)?;
        let now = probe(&locked_rts)?;
        if pidfd_exited(pinned) || now.as_ref().is_none_or(|(_, screen, _)| screen.pid != previous.pid || screen.started != previous.started || screen.launch_token != previous.launch_token) {
            return Err(stale());
        }
        running = now;
        Some(pending)
    } else {
        None
    };
    if verb == GuardedVerb::ClearHistory && running.is_some() {
        return Err(GuardedError::Other(olo_screen_codec::history_files::STOP_TO_CLEAR.into()));
    }

    // Pin `state_root` and `state_root/name` ONCE BEFORE checking activity so
    // the look and act operate on the exact same directory inode (Items 7 & 8).
    let state_root_fd = match open_verified_owned_dir(paths.state_root, false) {
        Ok(fd) => Some(fd),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(GuardedError::Other(format!("couldn't open screens state folder: {e}"))),
    };
    let state_dir_pinned: Option<(OwnedFd, (u64, u64))> = match state_root_fd.as_ref() {
        Some(rfd) => {
            let cname = std::ffi::CString::new(name).map_err(|_| GuardedError::Usage(format!("invalid screen name {name:?}")))?;
            // SAFETY: valid verified directory fd and validated screen name component.
            let raw = unsafe { libc::openat(rfd.raw(), cname.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
            if raw < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    None
                } else {
                    return Err(GuardedError::Other(format!("refusing to open screen folder {name:?}: {err}")));
                }
            } else {
                let dfd = OwnedFd::new(raw);
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(dfd.raw(), &mut st) } != 0 {
                    return Err(GuardedError::Other(format!("stat screen folder {name:?}: {}", io::Error::last_os_error())));
                }
                Some((dfd, (st.st_dev as u64, st.st_ino as u64)))
            }
        }
        None => None,
    };

    // Item 9 (Finding 25): if a stopped confirmed Delete/Clear target vanished
    // during confirmation, return exit 75 (`Stale`) rather than exit 1!
    if matches!(verb, GuardedVerb::Delete | GuardedVerb::ClearHistory) && running.is_none() && state_dir_pinned.is_none() {
        return Err(GuardedError::Stale(format!("{name} was removed since you asked")));
    }

    // Finding 5: read activity ONLY when requested (`expected_last_used.is_some()`),
    // and propagate unreadable errors when actually needed to decide!
    let (actual_last_used, actions_meta_snapshot) = if expected.expected_last_used.is_some() {
        match state_dir_pinned.as_ref() {
            Some((dfd, _)) => match probe_last_used_at(dfd) {
                LastUsedProbe::Value { last_used, meta } => (Some(last_used), Some(Some(meta))),
                LastUsedProbe::Absent { meta } => (None, Some(meta)),
                LastUsedProbe::Unreadable(why) => return Err(GuardedError::Other(why)),
            },
            None => (None, Some(None)),
        }
    } else {
        (None, None)
    };

    check_expected_last_used(name, expected.expected_last_used, actual_last_used)?;

    // Item 8: require a regular-file screen marker (`screen.json` or `actions.jsonl`)
    // in BOTH Delete and ClearHistory (matching `screen_follow.rs`).
    let _recorder = if matches!(verb, GuardedVerb::Delete | GuardedVerb::ClearHistory) {
        use std::os::fd::AsFd as _;
        let Some((ref dfd, _)) = state_dir_pinned else {
            return Err(GuardedError::Stale(format!("{name} was removed since you asked")));
        };
        if !has_screen_marker_at(dfd) {
            let act_word = if verb == GuardedVerb::Delete { "delete" } else { "clear" };
            return Err(GuardedError::Other(format!("refusing to {act_word} {name:?}: not a screen folder")));
        }
        let (lock, before) = olo_screen_codec::history_files::lock_stopped_recorder(dfd.as_fd(), until, || locked_rts.clear()).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                GuardedError::Other("The screen's recorder is still stopping. Try again.".into())
            } else {
                GuardedError::Other(format!("couldn't lock {name}'s recorder: {e}"))
            }
        })?;
        if let Some(before) = before {
            // A new launch has priority over a pending Clear or Delete.
            locked_rts = acquire_runtime_locks(paths.rt_dirs, name, Duration::ZERO, true)?;
            let stale = || GuardedError::Stale(format!("{name} changed since you asked"));
            if probe(&locked_rts)?.is_some() || !open_verified_subdir(paths.state_root, name).and_then(|current| before.unchanged(current.as_fd())).map_err(|_| stale())? {
                return Err(stale());
            }
        }
        Some(lock)
    } else {
        None
    };

    // Item 5: acquire and RETAIN exclusive `NAME.control.lock` across the entire
    // mutation (including `send_home` + Stop, Delete, and Clear), failing closed
    // on lock/marker errors.
    let control_locks = match verb {
        GuardedVerb::Stop => {
            let Some((rt_idx, _, _)) = running.as_ref() else {
                return Err(GuardedError::Stale(format!("{name} isn't running any more")));
            };
            vec![acquire_control_lock_in_rt(&locked_rts[*rt_idx], name)?]
        }
        GuardedVerb::Delete | GuardedVerb::ClearHistory | GuardedVerb::Archive { .. } => acquire_control_locks_in_rts(&locked_rts, name)?,
    };

    after_check();

    match verb {
        GuardedVerb::Stop => {
            let Some((rt_idx, s, pidfd)) = running else {
                return Err(GuardedError::Stale(format!("{name} isn't running any more")));
            };
            stop_screen_in_process(
                &locked_rts[rt_idx],
                StopStateTarget { pinned_dir: state_dir_pinned.as_ref().map(|(fd, _)| fd), root_fd: state_root_fd.as_ref(), root_path: paths.state_root },
                name,
                &s,
                &pidfd,
                &control_locks[0],
            )
        }
        GuardedVerb::Archive { archived, target } => {
            let stale = || GuardedError::Stale(format!("{name} changed since you asked"));
            let (dfd, _) = state_dir_pinned.ok_or_else(stale)?;
            if !has_screen_marker_at(&dfd) || archive_directory(&dfd).ok() != Some(target.directory) {
                return Err(stale());
            }
            let activity = match probe_last_used_at(&dfd) {
                LastUsedProbe::Value { last_used, .. } => Some(last_used),
                LastUsedProbe::Absent { .. } => None,
                LastUsedProbe::Unreadable(why) => return Err(GuardedError::Other(why)),
            };
            if activity != target.last_used || open_verified_subdir(paths.state_root, name).and_then(|current| archive_directory(&current)).ok() != Some(target.directory) {
                return Err(stale());
            }
            let failed = |e| GuardedError::Other(format!("couldn't change the archive marker for {name}: {e}"));
            if archived {
                // SAFETY: only create a new marker inside the pinned directory.
                let raw = unsafe { libc::openat(dfd.raw(), c"archived".as_ptr(), libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW, 0o644) };
                if raw < 0 {
                    return Err(failed(io::Error::last_os_error()));
                }
                drop(OwnedFd::new(raw));
            } else {
                open_regular_at(&dfd, "archived").map_err(failed)?;
                // SAFETY: remove only that name inside the pinned directory.
                if unsafe { libc::unlinkat(dfd.raw(), c"archived".as_ptr(), 0) } != 0 {
                    return Err(failed(io::Error::last_os_error()));
                }
            }
            Ok(None)
        }
        GuardedVerb::Delete => {
            let Some(ref rfd) = state_root_fd else {
                return Err(GuardedError::Stale(format!("{name} was removed since you asked")));
            };
            let Some((ref dfd, expected_dev_ino)) = state_dir_pinned else {
                return Err(GuardedError::Stale(format!("{name} was removed since you asked")));
            };
            clear_history_pinned_with_hook(dfd, name, actions_meta_snapshot, || {}, || clear_history_runtime(&locked_rts, name))?;
            // Remove owner markers after Trash receives the folder.
            trash_screen_pinned_with_hooks(paths.state_root, rfd, expected_dev_ino, paths.trash_root, name, || {}, |_| None)?;
            for rt in &locked_rts {
                unlink_at_ignore_enoent(&rt.dir_fd, &format!("{name}.owner.json"));
            }
            drop(control_locks);
            Ok(None)
        }
        GuardedVerb::ClearHistory => {
            let Some((ref dfd, _)) = state_dir_pinned else {
                return Err(GuardedError::Stale(format!("{name} was removed since you asked")));
            };
            clear_history_pinned_with_hook(dfd, name, actions_meta_snapshot, || {}, || clear_history_runtime(&locked_rts, name))?;
            drop(control_locks);
            Ok(None)
        }
    }
}

fn run_guarded_action_cli(parsed: GuardedAction) -> ! {
    run_guarded_action_for(parsed, None)
}

fn run_guarded_action_for(parsed: GuardedAction, kept: Option<KeptSession>) -> ! {
    // Finding 6: require installed executable host `olo-screen` to honor `NAME.lifecycle.lock`!
    match host_cli_honors_lifecycle_lock() {
        Ok(true) => {}
        Ok(false) => exit_guarded_error(GuardedError::Other("This host's installed olo-screen is too old for guarded screen actions; run `olo screen install` to upgrade.".into())),
        Err(e) => exit_guarded_error(GuardedError::Other(e)),
    }
    let rt_base = match runtime_dir_checked() {
        Ok(r) => r,
        Err(e) => exit_guarded_error(GuardedError::Other(format!("unsafe fallback runtime directory: {e}"))),
    };
    let rt_dirs = vec![rt_base.join("olo-screens"), rt_base.join("tabula-screens")];
    let state_root = screens_state_dir();
    let trash_root = xdg_trash_dir();
    let paths = GuardedPaths { rt_dirs: &rt_dirs, state_root: &state_root, trash_root: &trash_root };
    match run_guarded_action(&paths, parsed.verb, &parsed.name, parsed.expected, kept, || {}) {
        Ok(Some(rec_err)) => {
            // Item 6: surface history recording error separately from completed stop.
            eprintln!("olo screen: warning: stopped {}, but couldn't record stop in history: {rec_err}", parsed.name);
            std::process::exit(0);
        }
        Ok(None) => {
            if matches!(parsed.verb, GuardedVerb::ClearHistory | GuardedVerb::Delete) {
                let disk = disk_scratch_base();
                reclaim_screen_scratch(&disk.join("views"), "stream", &parsed.name);
                let exports = std::env::var_os("OLO_SCREEN_EXPORT_TMPDIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| disk.join("exports"));
                reclaim_screen_scratch(&exports, "export", &parsed.name);
            }
            std::process::exit(0)
        }
        Err(e) => exit_guarded_error(e),
    }
}

fn print_lifecycle_help(cmd: &str) -> ! {
    match cmd {
        "stop" => println!("usage: olo screen stop NAME [--quick] [--expected-started SECONDS [--expected-pid PID]] [--expected-last-used MILLIS]"),
        "delete" => println!("usage: olo screen delete NAME [--expected-started SECONDS] [--expected-last-used MILLIS]"),
        "history" => println!(
            "usage: olo screen history NAME [--clear [--expected-started SECONDS] [--expected-last-used MILLIS]] [--kind KIND] [--search TEXT] [--last N] [--json] [--look N [OUT]] [--export OUT …]"
        ),
        _ => println!("{USAGE}"),
    }
    std::process::exit(0);
}

/// `stop NAME [--quick] [--expected-started S] [--expected-last-used M]` (Item 9 / Finding 16).
fn stop_cmd(args: &[String]) -> ! {
    match classify_lifecycle_cli_args(args) {
        Ok(LifecycleCliAction::Help) => print_lifecycle_help("stop"),
        Ok(LifecycleCliAction::Guarded(parsed)) => run_guarded_action_cli(parsed),
        Ok(LifecycleCliAction::Forward) => exec(args),
        Err(msg) => exit_guarded_error(GuardedError::Usage(msg)),
    }
}

/// `delete NAME [--expected-started S] [--expected-last-used M]` (Item 9 / Finding 16).
fn delete_cmd(args: &[String]) -> ! {
    match classify_lifecycle_cli_args(args) {
        Ok(LifecycleCliAction::Help) => print_lifecycle_help("delete"),
        Ok(LifecycleCliAction::Guarded(parsed)) => run_guarded_action_cli(parsed),
        Ok(LifecycleCliAction::Forward) => exec(args),
        Err(msg) => exit_guarded_error(GuardedError::Usage(msg)),
    }
}

/// `history NAME [--clear [--expected-started S] [--expected-last-used M]] …` (Item 9 / Finding 16).
fn history_cmd(args: &[String]) -> ! {
    match classify_lifecycle_cli_args(args) {
        Ok(LifecycleCliAction::Help) => print_lifecycle_help("history"),
        Ok(LifecycleCliAction::Guarded(parsed)) => run_guarded_action_cli(parsed),
        Ok(LifecycleCliAction::Forward) => exec(args),
        Err(msg) => exit_guarded_error(GuardedError::Usage(msg)),
    }
}

/// The Olo here's `olo-screen`, to be run with `args`: its own programs
/// first on the path (`olo screen run NAME olo-chrome …`).
fn screen_tool(args: &[String]) -> Command {
    let prefix = prefix();
    let program = prefix.join("bin/olo-screen");
    if !program.is_file() {
        fail(format_args!("Olo isn't on this host yet: `olo screen install` puts it here, under {} (about 600 MB to download; nothing needs root)", prefix.display()));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(prefix.join("bin")).chain(std::env::split_paths(&path))).unwrap_or(path);
    let mut tool = Command::new(&program);
    tool.args(args).env("PATH", path);
    tool
}

/// Forward to the installed CLI with its inherited Rex pane environment.
/// The CLI records ownership under the screen's lifecycle and owner locks.
fn exec(args: &[String]) -> ! {
    let mut tool = screen_tool(args);
    let e = tool.exec();
    fail(format_args!("{}: {e}", tool.get_program().to_string_lossy()));
}

/// `start`: the screen started, and (from a Rex tab, unless `--keep`)
/// a keeper left that stops it when the tab's program ends. The CLI itself
/// records or clears ownership for the launch it started.
fn start(args: &[String]) -> ! {
    let keep = args.iter().any(|a| a == "--keep");
    let passed: Vec<String> = args.iter().filter(|a| *a != "--keep").cloned().collect();
    let out = match screen_tool(&passed).stdin(std::process::Stdio::inherit()).stderr(std::process::Stdio::inherit()).output() {
        Ok(out) => out,
        Err(e) => fail(format_args!("olo-screen: {e}")),
    };
    {
        use std::io::Write as _;
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&out.stdout);
        let _ = stdout.flush();
    }
    if !keep
        && out.status.success()
        && let Ok(screen) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(name) = screen["name"].as_str()
        && let Some(session) = screen["pid"].as_i64()
        && let Some((owner, began)) = tab_program()
        && let Some((_, session_began)) = parent_and_start(session as i32)
    {
        // (In the screen's process group, so that it is seen with it.
        // Execute our own running image via `/proc/self/exe` on Linux so
        // replacing or pruning the helper binary never breaks spawning.)
        let me = if Path::new("/proc/self/exe").exists() { PathBuf::from("/proc/self/exe") } else { std::env::current_exe().unwrap_or_else(|_| "olo-rex-link".into()) };
        let kept = Command::new(me)
            .args(["screen", "keep-until", name, &owner.to_string(), &began.to_string(), &session.to_string(), &session_began.to_string()])
            .arg(screen["launch_token"].to_string())
            .process_group(session as i32)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Err(e) = kept {
            eprintln!("olo screen: {name} will stay until it is stopped (what would stop it with this tab couldn't start: {e})");
        }
    }
    std::process::exit(out.status.code().unwrap_or(1));
}

/// A process's parent and when it began (in the kernel's ticks since
/// boot: with its number, what it is and no other), from
/// `/proc/PID/stat`.
pub(crate) fn parent_and_start(pid: i32) -> Option<(i32, u64)> {
    proc_state_ppid_start(pid).map(|(_, parent, start)| (parent, start))
}

/// What a process was started with for `REX_BLOCK`: the Rex tab's pane
/// it is in.
fn block_of(pid: i32) -> Option<Vec<u8>> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    environ.split(|b| *b == 0).find_map(|var| var.strip_prefix(b"REX_BLOCK=")).filter(|v| !v.is_empty()).map(<[u8]>::to_vec)
}

/// The program of the Rex tab this was run from: the furthest of our
/// parents started in the same pane as we were (`REX_BLOCK`), with when
/// it began. None outside a Rex tab.
fn tab_program() -> Option<(i32, u64)> {
    let block = std::env::var_os("REX_BLOCK").filter(|b| !b.is_empty())?;
    let block = std::os::unix::ffi::OsStrExt::as_bytes(block.as_os_str());
    let mut found = None;
    let mut pid = unsafe { libc::getppid() };
    // (A chain of parents is short; a hundred is a loop that isn't one.)
    for _ in 0..100 {
        if pid <= 1 || block_of(pid).as_deref() != Some(block) {
            break;
        }
        let (parent, began) = parent_and_start(pid)?;
        found = Some((pid, began));
        pid = parent;
    }
    found
}

/// A process held: a descriptor of the process itself (the one that
/// began at `began`), readable when it has ended. Its number given to
/// another after it ends is never taken for it. None where it has ended
/// already.
fn held(pid: i32, began: u64) -> io::Result<Option<OwnedFd>> {
    let fd = match pidfd_open_result(pid) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(e) => return Err(e),
    };
    match parent_and_start(pid) {
        Some((_, start)) => Ok((start == began).then_some(fd)),
        None if pidfd_exited(&fd) => Ok(None),
        None => Err(io::Error::other("couldn't verify process start time")),
    }
}

/// `keep-until NAME PID BEGAN SESSION SESSION_BEGAN [TOKEN]`: wait for the
/// process PID (the tab's program) to end, then stop screen NAME; or
/// for the screen's own session to end, and then there is nothing to
/// stop. (The session too: a screen stopped by hand ends its session,
/// not its process group, and its keeper, left waiting for the tab,
/// would have stopped whatever screen had that name by then: seen on
/// the dev server's own account, 2026-11-26.)
fn keep_until(args: &[String]) -> ! {
    let [name, owner, began, session, session_began, token @ ..] = args else { std::process::exit(2) };
    if !valid_name(name) {
        std::process::exit(2);
    }
    let token = match token {
        [] => None,
        [value] => serde_json::from_str::<Option<[u8; 16]>>(value).unwrap_or_else(|_| std::process::exit(2)),
        _ => std::process::exit(2),
    };
    let (Ok(owner), Ok(began), Ok(session), Ok(session_began)) = (owner.parse::<i32>(), began.parse::<u64>(), session.parse::<i32>(), session_began.parse::<u64>()) else { std::process::exit(2) };
    // The screen it was left for has ended already: nothing to keep.
    let Ok(Some(pinned)) = held(session, session_began) else { std::process::exit(0) };
    let Ok(owner) = held(owner, began) else { std::process::exit(0) };
    if let Some(owner) = owner {
        let mut waiting = [libc::pollfd { fd: owner.raw(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: pinned.raw(), events: libc::POLLIN, revents: 0 }];
        // (Each readable when its process has ended. Interrupted: wait again.)
        // SAFETY: two descriptors of ours, in an array of two.
        while unsafe { libc::poll(waiting.as_mut_ptr(), 2, -1) } < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {}
        // The screen ended first, stopped by hand or by itself.
        if waiting[1].revents != 0 || waiting[0].revents & libc::POLLIN == 0 {
            std::process::exit(0);
        }
    }
    let stop = GuardedAction { verb: GuardedVerb::Stop, name: name.clone(), expected: ExpectedScreen::default() };
    run_guarded_action_for(stop, Some(KeptSession { pid: session, pinned, token }));
}

/// Says how far a step has got: when the step changes, when it ends,
/// and each quarter second between.
struct Told {
    doing: &'static str,
    last: Option<Instant>,
}

impl Told {
    fn tell(&mut self, doing: &'static str, done: u64, total: u64) {
        let now = Instant::now();
        if self.doing == doing && done < total && self.last.is_some_and(|t| now.duration_since(t) < Duration::from_millis(250)) {
            return;
        }
        (self.doing, self.last) = (doing, Some(now));
        let fraction = if total > 0 { (done as f64 / total as f64).min(1.0) } else { 0.0 };
        say(json!({ "doing": doing, "fraction": (fraction * 1000.0).round() / 1000.0 }));
    }
}

fn option(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

/// Why an install leaves Olo as it is for its screens.
#[derive(Debug)]
enum Held {
    /// The Host page offered an install before the desktop supplied the tools.
    Desktop,
    /// These run on it.
    Screens(Vec<String>),
    /// They couldn't be checked, and why: some may run.
    Unchecked(String),
}

fn desktop_refusal() -> serde_json::Value {
    json!({ "desktop_managed": true, "error": "This host uses the Agent Screens tools from Olo Desktop." })
}

/// Olo put under `prefix` by `put`, unless it is here already or screens
/// run on it (`running`: their names). The screens are looked for twice:
/// before anything is fetched, and again by `put`, which is given that
/// second look to ask as the last thing before it changes anything under
/// `prefix`. Fetching and unpacking take minutes, and a screen started
/// meanwhile had its programs replaced under it.
fn install_olo(
    prefix: &Path,
    rex_home: Option<&Path>,
    wanted: Option<&olo_release::Release>,
    running: impl Fn() -> Result<Vec<String>, String>,
    put: impl FnOnce(&mut dyn FnMut() -> Result<(), Held>) -> Result<(Vec<String>, String), olo_release::NotInstalled<Held>>,
) -> Result<serde_json::Value, String> {
    // A handoff can stop the installer after it writes version but before
    // it writes release.json. Let the next install finish the repair. The
    // same release from another repository is put again too, so that the
    // record names the repository later installs by tag alone ask (a record
    // from before repositories were recorded names none). As on GitHub, a
    // repository spelled in other case is the same one.
    let here = read_installed_version(prefix);
    if wanted.is_some_and(|r| {
        here.as_ref() == Some(&r.version)
            && olo_release::installed_release_in(prefix).is_ok_and(|record| {
                record.tag.as_ref() == Some(&r.tag)
                    && record.version.as_ref() == Some(&r.version)
                    && record.repo.is_some_and(|have| have.eq_ignore_ascii_case(&r.repo))
            })
    }) {
        return Ok(json!({ "installed": here, "changed": 0, "was": true }));
    }
    // (Asked whatever is installed: a session outlasts a version file that
    // went, and `olo-screen` itself. Screens that couldn't be checked may
    // run, so Olo is left as it is for them too.)
    let mut look = || {
        let screens = running();
        // The desktop can take over while Rex downloads a release.
        // Check after the inventory, before placement creates the bundle.
        if rex_home.is_some_and(|root| desktop_folder(root, prefix) || desktop_tools(root, prefix).is_some()) {
            return Err(Held::Desktop);
        }
        match screens {
            Ok(screens) if screens.is_empty() => Ok(()),
            Ok(screens) => Err(Held::Screens(screens)),
            Err(why) => Err(Held::Unchecked(why)),
        }
    };
    // (What is installed is read as the answer is made: another install
    // may have put another Olo here while this one fetched, and the screens
    // that hold this one run on that.)
    let left = |held: Held| match held {
        Held::Desktop => Ok(desktop_refusal()),
        Held::Screens(running) => Ok(
            json!({ "installed": read_installed_version(prefix), "changed": 0, "held": running, "how": "screens run on the Olo that is here, and each would reload a moment after it changed: `olo screen install` again once they are stopped, or `olo screen install --under-screens`" }),
        ),
        Held::Unchecked(why) => Err(format!("Olo was left as it is. The screens that run here could not be checked: {why}")),
    };
    if let Err(held) = look() {
        return left(held);
    }
    match put(&mut look) {
        Ok((changed, version)) => Ok(json!({ "installed": version, "changed": changed.len() })),
        Err(olo_release::NotInstalled::Refused(held)) => left(held),
        Err(olo_release::NotInstalled::Failed(why)) => Err(why),
    }
}

/// The repository whose releases `install` fetches, or None for the
/// official one. `--repo` wins where given: Armada, its host setup and the
/// host's daemon each pass the repository that publishes the release whose
/// tag they ask for, because the account's own Olo may come from another.
/// Without it (a person's own `olo screen install`, a release built without
/// the repository stamped), it is the repository that published the Olo
/// installed for this account, else the one that published the screens' Olo
/// already under `prefix`. A fork's tags exist only in the fork, and asking
/// the official repository for one failed with "GitHub has no such release".
fn releases_repo(given: Option<String>, prefix: &Path) -> Option<String> {
    let repo = match given {
        Some(given) => Some(olo_release::parse_repo(&given).unwrap_or_else(|e| fail(format_args!("--repo {given}: {e}")))),
        None => {
            let publisher = |dir: &Path| match olo_release::installed_release_in(dir) {
                Ok(record) => record.repo,
                Err(_) => fail("Cannot read the installed Olo release.json. Choose a repository with --repo OWNER/NAME."),
            };
            publisher(&home().join(".local")).or_else(|| publisher(prefix))
        }
    };
    repo.filter(|r| !olo_release::is_official_repo(r))
}

fn install(args: &[String]) -> ! {
    let prefix = install_target();
    // Explicit installs from the command line and Armada can still put
    // a separate bundle on a host that already has Olo Desktop.
    let rex_home = std::env::var_os("OLO_REX_SCREEN_INSTALL").is_some_and(|v| v == "1").then(home);
    if rex_home.as_deref().is_some_and(|root| desktop_tools(root, &prefix).is_some()) {
        say(desktop_refusal());
        std::process::exit(5);
    }
    if !olo_rex_link::screen_wire::has_screen_installer(olo_release::arch()) && option(args, "--from").is_none() {
        fail(format_args!("Olo's releases are for x86_64; this host is {}", olo_release::arch()));
    }
    let ask = olo_release::Install { from: option(args, "--from"), tag: option(args, "--tag"), retire: Vec::new(), without: vec!["olo-wallpapers-".into()] };
    // (A `--repo` with nothing after it is refused, not read as no `--repo`:
    // that would install from another repository than the one meant.)
    let given_repo = args.iter().position(|a| a == "--repo").map(|i| match args.get(i + 1) {
        Some(repo) if !repo.starts_with("--") => repo.clone(),
        _ => fail("--repo needs a repository after it (OWNER/NAME)"),
    });
    let repo = if ask.from.is_some() && given_repo.is_none() { None } else { releases_repo(given_repo, &prefix) };
    let mut told = Told { doing: "", last: None };
    if ask.from.is_none() && args.iter().any(|a| a == "--wait-for-network") {
        olo_release::wait_for_network();
    }
    // Skip the download only for the release already here. --again
    // and an archive given with --from always request an install.
    let wanted = match (&ask.from, &ask.tag, args.iter().any(|a| a == "--again")) {
        (None, Some(tag), false) => olo_release::by_tag_or_version_repo(repo.as_deref(), tag).ok(),
        (None, None, false) => olo_release::latest_repo(repo.as_deref()).ok(),
        _ => None,
    };
    // Running screens would reload as their programs change. Only
    // --under-screens permits that. Chrome and the font can go ahead.
    let result = install_olo(
        &prefix,
        rex_home.as_deref(),
        wanted.as_ref(),
        || if args.iter().any(|a| a == "--under-screens") { Ok(Vec::new()) } else { running_screens() },
        |before_placing| olo_release::install_repo_checking(&prefix, repo.as_deref(), &ask, &AtomicBool::new(false), &mut |doing, done, all| told.tell(doing, done, all), before_placing),
    );
    let reply = result.unwrap_or_else(|e| {
        say(json!({ "error": e }));
        std::process::exit(1);
    });
    if reply["desktop_managed"] == true {
        say(reply);
        std::process::exit(5);
    }
    let held = reply.get("held").is_some();
    say(reply);
    // Chrome, by Olo's own launcher: Google's package, unpacked in the
    // home folder. What it says is passed on as it comes.
    if !args.iter().any(|a| a == "--no-chrome") {
        let lacking = host_readiness(&prefix, read_installed_meta(&prefix).0.as_deref()).missing;
        if lacking.is_empty() {
            say(json!({ "doing": "chrome" }));
        }
        if let Some(error) = put_chrome(&prefix, &lacking) {
            say(json!({ "error": error }));
        }
    }
    // A font with emoji, where this host has none.
    if !args.iter().any(|a| a == "--no-emoji-font") && !emoji_font() {
        let put = (|| {
            let fetched = olo_release::fetch_file(EMOJI_FONT, EMOJI_FONT_URL, EMOJI_FONT_SHA256, &olo_release::cache_dir(), &AtomicBool::new(false), &mut |got, of| told.tell("emoji font", got, of))?;
            let dir = screens_fonts();
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            let (tmp, to) = (dir.join(format!(".{EMOJI_FONT}.new")), dir.join(EMOJI_FONT));
            std::fs::copy(&fetched, &tmp).and_then(|_| std::fs::rename(&tmp, &to)).map_err(|e| format!("{}: {e}", to.display()))?;
            let _ = std::fs::remove_file(&fetched);
            Ok::<_, String>(to)
        })();
        match put {
            Ok(to) => say(json!({ "emoji_font": to.to_string_lossy() })),
            Err(e) => say(json!({ "error": format!("a font with emoji wasn't put here ({e}); emoji are boxes until one is: `olo screen install` again tries again") })),
        }
    }
    let now = status();
    let ready = now["missing"].as_array().is_some_and(Vec::is_empty) && now["older"].as_object().is_some_and(|o| o.is_empty()) && now["software_drawing"] == true;
    say(now);
    // (3: this host lacks something its screens need. 4: Olo was left
    // as it is, for the screens that run.)
    std::process::exit(match (ready, held) {
        (false, _) => 3,
        (true, true) => 4,
        (true, false) => 0,
    });
}

fn default(args: &[String]) -> ! {
    match args.first().map(String::as_str) {
        None => println!("{}", default_now()),
        Some(to @ ("host" | "desktop")) => {
            let file = default_file();
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(e) = std::fs::write(&file, format!("{to}\n")) {
                fail(format_args!("{}: {e}", file.display()));
            }
            println!("{to}");
        }
        Some(other) => fail(format_args!("`{other}` is neither `host` nor `desktop`")),
    }
    std::process::exit(0);
}

/// A folder held open, and the path it was opened by, for what is said of
/// it. It is opened without following a link, and what is in it is listed
/// and opened through the descriptor: every read is of the folder that was
/// opened, whatever its path names a moment later.
struct Folder {
    fd: OwnedFd,
    path: PathBuf,
}

impl Folder {
    const AS_FOLDER: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    /// The folder at `path`, or None where there is none. A link there, or
    /// anything else that is no folder, is an error: only a folder that
    /// isn't there is known to hold no screens. (The folders `path` leads
    /// through may be links, as an account's runtime folder can be.)
    fn open(path: &Path) -> Result<Option<Folder>, String> {
        use std::os::unix::ffi::OsStrExt as _;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| format!("{} is no path", path.display()))?;
        // SAFETY: a NUL-terminated path, opened to read.
        let raw = unsafe { libc::open(name.as_ptr(), Self::AS_FOLDER) };
        Self::opened(raw, io::Error::last_os_error(), path.to_path_buf())
    }

    /// The folder `name` in this one, as [`Folder::open`] opens one.
    fn child(&self, name: &std::ffi::OsStr) -> Result<Option<Folder>, String> {
        use std::os::unix::ffi::OsStrExt as _;
        let path = self.path.join(name);
        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| format!("{} is no path", path.display()))?;
        // SAFETY: this folder's descriptor and a NUL-terminated name, opened to read.
        let raw = unsafe { libc::openat(self.fd.raw(), name.as_ptr(), Self::AS_FOLDER) };
        Self::opened(raw, io::Error::last_os_error(), path)
    }

    fn opened(raw: libc::c_int, failed: io::Error, path: PathBuf) -> Result<Option<Folder>, String> {
        if raw >= 0 {
            return Ok(Some(Folder { fd: OwnedFd::new(raw), path }));
        }
        match failed.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            // (`ENOTDIR` is Linux's answer for a link too, opened so.)
            Some(libc::ENOTDIR | libc::ELOOP) => Err(format!("{} is not a folder", path.display())),
            _ => Err(format!("{}: {failed}", path.display())),
        }
    }

    /// What is in it, listed through its descriptor.
    fn entries(&self) -> Result<Vec<std::fs::DirEntry>, String> {
        let said = |e: io::Error| format!("{}: {e}", self.path.display());
        std::fs::read_dir(format!("/proc/self/fd/{}", self.fd.raw())).map_err(said)?.collect::<Result<_, _>>().map_err(said)
    }

    /// The bytes of the screen's record `name` in it, or None where it went
    /// between the listing and the read (a screen that stopped). Opened as
    /// `read_bounded_regular` opens a file, so a link is never followed and
    /// a FIFO never waited on, and with the same limit of 64 KiB.
    fn record(&self, name: &std::ffi::OsStr) -> Result<Option<Vec<u8>>, String> {
        use std::os::fd::FromRawFd as _;
        use std::os::unix::ffi::OsStrExt as _;
        const MOST: u64 = 64 * 1024;
        let path = self.path.join(name);
        let said = |e: io::Error| format!("{}: {e}", path.display());
        let large = || format!("{} is larger than a screen's record", path.display());
        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| format!("{} is no path", path.display()))?;
        // SAFETY: this folder's descriptor and a NUL-terminated name, opened to read.
        let raw = unsafe { libc::openat(self.fd.raw(), name.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if raw < 0 {
            let failed = io::Error::last_os_error();
            return match failed.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err(format!("{} is a link, not a file", path.display())),
                _ => Err(said(failed)),
            };
        }
        // SAFETY: a descriptor opened just above, owned by nothing else.
        let file = unsafe { std::fs::File::from_raw_fd(raw) };
        let meta = file.metadata().map_err(said)?;
        if !meta.file_type().is_file() {
            return Err(format!("{} is not a file", path.display()));
        }
        if meta.len() > MOST {
            return Err(large());
        }
        let mut bytes = Vec::new();
        file.take(MOST + 1).read_to_end(&mut bytes).map_err(said)?;
        if bytes.len() as u64 > MOST { Err(large()) } else { Ok(Some(bytes)) }
    }
}

/// The two names a screens folder has had in a runtime folder.
const SCREENS_FOLDERS: [&str; 2] = ["olo-screens", "tabula-screens"];

/// The screens that run by the records in screens folder `folder`
/// (`NAME.json`, as `olo-screen start` writes them), by name. A record
/// whose process has ended is a screen that stopped. Anything that can't
/// be read, a record that is no record or names another screen than its
/// file does, and a process that can't be looked at are errors that name
/// the file: such a screen may run.
fn running_in(folder: &Folder) -> Result<Vec<String>, String> {
    // (All the look needs of a record. Builds differ in the rest.)
    #[derive(Deserialize)]
    struct Record {
        name: String,
        pid: i32,
    }
    let mut found = Vec::new();
    for entry in folder.entries()? {
        // (A record is `NAME.json`, and no name has a dot in it. So an
        // owner's record (`NAME.owner.json`), a screen's commands
        // (`NAME-settings.commands.json`) and a file being written
        // (`NAME.new.…`) are none. Screen NAME's settings
        // (`NAME-settings.json`) are looked at, since a screen's whole
        // name can end that way.)
        let file = entry.file_name();
        let Some(stem) = file.to_str().and_then(|f| f.strip_suffix(".json")) else { continue };
        let settings = stem.strip_suffix("-settings").is_some_and(valid_name);
        if !settings && !valid_name(stem) {
            continue;
        }
        let path = folder.path.join(&file);
        let Some(bytes) = folder.record(&file)? else { continue };
        let no_record = |why: &dyn std::fmt::Display| format!("{} is no screen's record: {why}", path.display());
        // (An object, as a record and settings both are. `serde` would
        // read a record from an array of its two values as well.)
        if bytes.iter().find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n')) != Some(&b'{') {
            return Err(no_record(&"it is no JSON object"));
        }
        // (Settings have neither a name nor a process. A file by that name
        // with either is a record, and held to a record's rules: one that
        // lost the other is not passed over as settings.)
        if settings {
            let said = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).map_err(|e| no_record(&e))?;
            if !said.contains_key("name") && !said.contains_key("pid") {
                continue;
            }
        }
        // (From the bytes themselves: a field given twice is refused.)
        let record = serde_json::from_slice::<Record>(&bytes).map_err(|e| no_record(&e))?;
        // (Before any look at the process: under a name that isn't its
        // screen's, a running session reads as another screen's and gone.)
        if record.name != stem {
            return Err(format!("{} names another screen ({:?})", path.display(), record.name));
        }
        if !valid_name(&record.name) {
            return Err(format!("{} names no screen", path.display()));
        }
        match screen_presence(&record.name, record.pid) {
            ScreenPresence::Running => found.push(record.name),
            ScreenPresence::Gone => {}
            ScreenPresence::Unknown(why) => return Err(format!("{}: {why}", path.display())),
        }
    }
    Ok(found)
}

/// The screens that run in Armada agents' runs under `agents_root`
/// (`agents_root/r/RUN`, each run's own runtime folder, with its screens
/// folder in it), as `NAME@RUN`, so `screen install` never replaces
/// `olo-app-server` under an agent's screen. Read as [`running_in`] reads a
/// folder. A run that is a link is an error: the daemon makes none.
fn running_agent_screens_in(agents_root: &Path) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    let Some(runs) = Folder::open(&agents_root.join("r"))? else { return Ok(found) };
    for entry in runs.entries()? {
        let name = entry.file_name();
        // (A plain file is no run. Anything else is opened as a folder,
        // which a link is not. A run that went with its agent has no
        // screens.)
        match entry.file_type() {
            Ok(kind) if kind.is_file() => continue,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", runs.path.join(&name).display())),
        }
        let Some(run) = runs.child(&name)? else { continue };
        let run_name = name.to_string_lossy();
        for screens in SCREENS_FOLDERS {
            if let Some(folder) = run.child(screens.as_ref())? {
                found.extend(running_in(&folder)?.into_iter().map(|screen| format!("{screen}@{run_name}")));
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

/// The screens that run on this host's Olo, by name: the account's own and
/// those in Armada agents' runs. The helper reads their records itself, as
/// `follow` does. It doesn't ask the installed `olo-screen list`, which
/// leaves out what it can't read, and which an install may be there to
/// mend. An error means the screens couldn't all be checked: whoever asks
/// must then leave Olo as it is.
fn running_screens() -> Result<Vec<String>, String> {
    let runtime = runtime_dir_checked().map_err(|e| format!("this account's runtime folder: {e}"))?;
    let mut names = Vec::new();
    for screens in SCREENS_FOLDERS {
        if let Some(folder) = Folder::open(&runtime.join(screens))? {
            names.extend(running_in(&folder)?);
        }
    }
    // (Where a daemon makes its runs, by `olo_armada_core::screens::agents_root`:
    // in its state folder (`run`), in a private runtime folder that is no
    // login's (`olo-armada`), or where its build before made them.)
    let mut agents_roots = vec![home().join(".local/state/olo-armada/run")];
    let absolute = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let more = [
        absolute("XDG_STATE_HOME").map(|state| state.join("olo-armada/run")),
        absolute("OLO_ARMADA_STATE_DIR").map(|state| state.join("run")),
        Some(runtime.join("olo-armada")),
        absolute("OLO_ARMADA_AGENTS_ROOT"),
    ];
    for root in more.into_iter().flatten() {
        if !agents_roots.contains(&root) {
            agents_roots.push(root);
        }
    }
    for root in agents_roots {
        names.extend(running_agent_screens_in(&root)?);
    }
    names.sort();
    names.dedup();
    Ok(names)
}

fn remove() -> ! {
    let prefix = install_target();
    if !prefix.join("bin/olo-screen").is_file() {
        if self::prefix() != prefix {
            println!("Agent Screens uses Olo Desktop. There is no separate host bundle to remove.");
        } else {
            println!("Olo isn't on this host: nothing to take off");
        }
        std::process::exit(0);
    }
    // (Never under a screen that runs: its programs are these files. Nor
    // under screens that couldn't be checked, which may run.)
    let running = running_screens().unwrap_or_else(|why| fail(format_args!("Olo was left here. The screens that run here could not be checked: {why}")));
    if !running.is_empty() {
        fail(format_args!("{} here ({}): `olo screen --on host stop NAME` first", if running.len() == 1 { "a screen still runs" } else { "screens still run" }, running.join(", ")));
    }
    if let Err(e) = std::fs::remove_dir_all(&prefix) {
        fail(format_args!("{}: {e}", prefix.display()));
    }
    // (And the font put here with it, in its folder of its own.)
    let _ = std::fs::remove_dir_all(screens_fonts());
    println!("Olo is off this host ({})", prefix.display());
    std::process::exit(0);
}

/// Shared host library / Mesa readiness check used by both `screen status` and
/// `screen follow`'s `HostScreenStatus::not_set_up_reason`.
pub(crate) struct HostReadiness {
    pub(crate) programs: usize,
    pub(crate) missing: Vec<String>,
    pub(crate) older: BTreeMap<String, BTreeSet<String>>,
    pub(crate) software_drawing: bool,
    pub(crate) not_set_up_reason: Option<String>,
}

pub(crate) const NOT_INSTALLED_REASON: &str = "Olo isn't installed on this host yet (`olo screen install`).";

#[cfg(test)]
thread_local! {
    pub(crate) static HOST_READINESS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Libraries Olo's session and its programs open as they start, which none of them is
/// linked to (so no program's headers name them): Wayland's own (wayland-backend's
/// `dlopen`), EGL's (the compositor's) and Vulkan's loader (what every window is drawn
/// with). A host without one passed every check here, and its screens ended as they
/// began, or ran with no window on them ("the screen started but its app_server doesn't
/// answer": `NoWaylandLib` in its log; then "a window couldn't be opened: libvulkan.so.1";
/// an Agent Armada host, a server with no desktop on it, 2026-12-04).
const OPENED_AS_IT_STARTS: [&str; 4] = ["libEGL.so.1", "libvulkan.so.1", "libwayland-client.so.0", "libwayland-server.so.0"];

pub(crate) fn host_readiness(prefix_dir: &Path, installed: Option<&str>) -> HostReadiness {
    #[cfg(test)]
    HOST_READINESS_CALLS.with(|c| c.set(c.get() + 1));
    host_readiness_in(prefix_dir, installed, &library_dirs())
}

/// [`host_readiness`], the host's libraries looked for in `dirs`.
fn host_readiness_in(prefix_dir: &Path, installed: Option<&str>, dirs: &[PathBuf]) -> HostReadiness {
    let has = |name: &str| dirs.iter().any(|d| d.join(name).exists());
    let mut missing: Vec<String> = Vec::new();
    // A library here but older than the programs were linked against:
    // the versions of its symbols they need that it hasn't.
    let mut older: BTreeMap<String, BTreeSet<String>> = Default::default();
    let mut defined: std::collections::HashMap<String, Option<Vec<String>>> = Default::default();
    let mut programs = 0;
    // A desktop bin folder can also contain unrelated programs.
    let bin = prefix_dir.join("bin");
    let binaries: Vec<_> = if desktop_prefix(prefix_dir) {
        olo_screen_runtime::PROGRAMS.iter().map(|name| bin.join(name)).collect()
    } else {
        std::fs::read_dir(bin).into_iter().flatten().flatten().map(|entry| entry.path()).collect()
    };
    for path in binaries {
        let Some(program) = Linked::open(&path) else { continue };
        programs += 1;
        for library in program.needed() {
            if !has(&library) && !missing.contains(&library) {
                missing.push(library);
            }
        }
        lacking(&program.versions_needed(), &mut older, &mut |library| {
            defined.entry(library.to_owned()).or_insert_with(|| dirs.iter().map(|d| d.join(library)).find(|p| p.exists()).and_then(|p| Linked::open(&p)).map(|l| l.versions_defined())).clone()
        });
    }
    if programs > 0 {
        for library in OPENED_AS_IT_STARTS {
            if !has(library) && !missing.iter().any(|m| m == library) {
                missing.push(library.to_owned());
            }
        }
    }
    missing.sort();
    // Drawn in software: Mesa's EGL, and its software renderer (one
    // library since Mesa 24.2, `libgallium`; a driver of its own before).
    let gallium = dirs.iter().any(|d| std::fs::read_dir(d).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().starts_with("libgallium")) || d.join("dri/swrast_dri.so").exists());
    // (And a Vulkan driver that draws in software, lavapipe: what the windows are drawn
    // with where there is no graphics card, as on a server.)
    let software_drawing = has("libEGL_mesa.so.0") && gallium && has("libvulkan_lvp.so");
    let not_set_up_reason = if installed.is_none() {
        Some(NOT_INSTALLED_REASON.to_owned())
    } else if !older.is_empty() {
        Some("this host's libraries are older than Olo's programs are linked against (Fedora 44's): its screens can't run here until the system is a newer one".to_owned())
    } else if !missing.is_empty() {
        Some(format!("this host is missing libraries Olo's programs need: {}", missing.join(", ")))
    } else if !software_drawing {
        Some(
            "Mesa's EGL and software renderers aren't here: on Fedora, `sudo dnf install mesa-libEGL mesa-dri-drivers mesa-vulkan-drivers`; on Debian or Ubuntu, `sudo apt install libegl-mesa0 libgl1-mesa-dri mesa-vulkan-drivers`".to_owned(),
        )
    } else {
        None
    };
    HostReadiness { programs, missing, older, software_drawing, not_set_up_reason }
}

fn read_installed_version(prefix_dir: &Path) -> Option<String> {
    if !prefix_dir.join("bin/olo-screen").is_file() {
        return None;
    }
    let bytes = read_bounded_regular(&prefix_dir.join("share/olo/version"), 1024)?;
    String::from_utf8(bytes).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Non-blocking, FIFO-safe read of installed Olo version (`share/olo/version`)
/// and commit timestamp (`share/olo/release.json`) under `prefix_dir` (Item 10 / Finding 23).
pub(crate) fn read_installed_meta(prefix_dir: &Path) -> (Option<String>, Option<u64>) {
    let share = prefix_dir.join("share/olo");
    let installed = read_installed_version(prefix_dir);
    let committed = installed.as_ref().and_then(|_| {
        let bytes = read_bounded_regular(&share.join("release.json"), 64 * 1024)?;
        let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        v["committed"].as_u64()
    });
    (installed, committed)
}

/// What is here.
/// Chrome put by Olo's own launcher, `PREFIX/bin/olo-chrome --olo-install`: what
/// went wrong, in words, or None. The launcher is one of Olo's programs: on a host
/// that lacks a library they need (`lacking`: a server with no desktop) it can't
/// start, and the loader's own status, 127, said nothing of why ("Chrome wasn't put
/// here (olo-chrome --olo-install: exit status: 127)" beside the line that already
/// named the libraries, 2026-12-04). There it isn't tried: the host's own line says
/// what is missing, and `screen install` again, once that is there, puts Chrome.
fn put_chrome(prefix: &Path, lacking: &[String]) -> Option<String> {
    if !lacking.is_empty() {
        return None;
    }
    match Command::new(prefix.join("bin/olo-chrome")).arg("--olo-install").stdin(std::process::Stdio::null()).status() {
        Ok(s) if s.success() => None,
        // (The loader's: a library it needs isn't here, one the look above knows nothing of.)
        Ok(s) if s.code() == Some(127) => {
            Some("Chrome wasn't put here: Olo's launcher for it couldn't start (a library it needs isn't on this host); Olo is, and `olo screen install` again tries Chrome again".to_owned())
        }
        Ok(s) => Some(format!("Chrome wasn't put here (olo-chrome --olo-install: {s}); Olo is, and `olo screen install` again tries Chrome again")),
        Err(e) => Some(format!("Chrome wasn't put here (olo-chrome: {e})")),
    }
}

pub(crate) fn read_installed_tag(prefix_dir: &Path) -> Option<String> {
    if !prefix_dir.join("bin/olo-screen").is_file() {
        return None;
    }
    let bytes = read_bounded_regular(&prefix_dir.join("share/olo/release.json"), 64 * 1024)?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v["tag"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn status() -> serde_json::Value {
    let prefix = prefix();
    let (installed, committed) = read_installed_meta(&prefix);
    let installed_tag = read_installed_tag(&prefix);
    let desktop_managed = desktop_prefix(&prefix);
    let readiness = host_readiness(&prefix, installed.as_deref());
    let chrome = std::fs::read_link(home().join(".local/share/olo/chrome/current")).ok().map(|p| p.to_string_lossy().into_owned());
    // (Looked for whatever is installed: a session outlasts the version
    // file, and an install asks the same.)
    let running = running_screens();
    let mut v = json!({
        "installed": installed,
        "installed_tag": installed_tag,
        // (To be shown. A folder's name need not be UTF-8, and JSON is: as
        // a path, such a name stopped the helper here.)
        "prefix": prefix.to_string_lossy(),
        "programs": readiness.programs,
        // (All of it: Olo, the Chrome it runs and the font put with it.
        // Olo's alone, 1.8 GB, stood beside "2.3 GB on the host" in the
        // window that had both.)
        "desktop_managed": desktop_managed,
        "bytes": if installed.is_some() && !desktop_managed { bytes_under(&prefix) + bytes_under(&home().join(".local/share/olo/chrome")) + bytes_under(&screens_fonts()) } else { 0 },
        "chrome": chrome,
        "missing": readiness.missing,
        "older": readiness.older,
        "software_drawing": readiness.software_drawing,
        "emoji_font": emoji_font(),
        "committed": committed,
        "running": running.as_deref().unwrap_or_default(),
        "default": default_now(),
    });
    // (Screens that couldn't be checked: `running` is then not known, and
    // an install or a remove would be refused for the same reason.)
    if let Err(why) = running {
        v["running_error"] = json!(why);
    }
    if installed.is_none() {
        v["how"] = json!("olo screen install");
    } else if let Some(reason) = readiness.not_set_up_reason {
        v["how"] = json!(reason);
    }
    v
}

/// Whether this host has a font with emoji, as far as a file's name
/// says (Noto Color Emoji, Twemoji, Apple Color Emoji…), among the
/// system's fonts and the account's. A server often has none, and then
/// every emoji is a box, in Olo's windows and on a page in Chrome alike.
fn emoji_font() -> bool {
    let mut todo: Vec<(PathBuf, u32)> = [PathBuf::from("/usr/share/fonts"), PathBuf::from("/usr/local/share/fonts"), account_fonts(), home().join(".fonts")].into_iter().map(|d| (d, 0)).collect();
    while let Some((dir, depth)) = todo.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if depth < 4 {
                    todo.push((entry.path(), depth + 1));
                }
            } else if name.contains("emoji") && [".ttf", ".otf", ".ttc"].iter().any(|x| name.ends_with(x)) {
                return true;
            }
        }
    }
    false
}

/// Of the versions a program `needs` of each library's symbols, those
/// the library here hasn't (`defined`: what it has; None where it isn't
/// here at all, which `missing` says), added to `older`.
fn lacking(needs: &[(String, Vec<String>)], older: &mut std::collections::BTreeMap<String, std::collections::BTreeSet<String>>, defined: &mut dyn FnMut(&str) -> Option<Vec<String>>) {
    for (library, versions) in needs {
        let Some(here) = defined(library) else { continue };
        for version in versions {
            if !here.contains(version) {
                older.entry(library.clone()).or_default().insert(version.clone());
            }
        }
    }
}

/// What `dir` holds on disk, in bytes (as it is stored, not its length).
fn bytes_under(dir: &Path) -> u64 {
    let mut total = 0;
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                todo.push(entry.path());
            } else {
                total += meta.blocks() * 512;
            }
        }
    }
    total
}

/// Where this host's loader looks for a library: its usual folders for
/// this machine, and those `conf_file` / `conf_d/*.conf` name (using
/// non-blocking regular-file reads so a FIFO `.conf` never hangs — Item 10 / Finding 23).
fn library_dirs_from(conf_file: &Path, conf_d: &Path) -> Vec<PathBuf> {
    let machine = std::env::consts::ARCH;
    let mut dirs: Vec<PathBuf> = ["/lib64", "/usr/lib64", "/usr/local/lib64", "/lib", "/usr/lib", "/usr/local/lib"].iter().map(PathBuf::from).collect();
    dirs.push(format!("/lib/{machine}-linux-gnu").into());
    dirs.push(format!("/usr/lib/{machine}-linux-gnu").into());
    let mut confs = vec![conf_file.to_path_buf()];
    confs.extend(std::fs::read_dir(conf_d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "conf")));
    for conf in confs {
        let Some(bytes) = read_bounded_regular_follow(&conf, 256 * 1024) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.starts_with('/') {
                dirs.push(line.into());
            }
        }
    }
    dirs.retain(|d| d.is_dir());
    dirs.dedup();
    dirs
}

fn library_dirs() -> Vec<PathBuf> {
    library_dirs_from(Path::new("/etc/ld.so.conf"), Path::new("/etc/ld.so.conf.d"))
}

/// A program or a library as its loader reads it: a 64-bit ELF of this
/// machine's byte order with a dynamic section, read from the file's own
/// headers (nothing of it is run). None for anything else (a script, a
/// static program).
pub struct Linked {
    file: std::fs::File,
    /// Its dynamic section: each entry's tag and value.
    dynamic: Vec<(u64, u64)>,
    /// Where its strings are, in the file.
    strings: u64,
    /// What is loaded where: (address, place in the file, length).
    loads: Vec<(u64, u64, u64)>,
}

fn u16_of(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u64)
}

fn u32_of(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64)
}

fn u64_of(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).and_then(|b| b.try_into().ok()).map_or(0, u64::from_le_bytes)
}

impl Linked {
    pub fn open(path: &Path) -> Option<Linked> {
        // Finding 23: non-blocking open + `is_file()` check (allowing standard
        // shared-library SONAME symlinks like `libgcc_s.so.1 -> ...`) so a FIFO
        // in `prefix/bin` can never hang `screen follow` or `screen status`.
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let read = |at: u64, len: usize| {
            let mut buf = vec![0u8; len];
            file.read_exact_at(&mut buf, at).ok().map(|()| buf)
        };
        let head = read(0, 64)?;
        // (0x7f "ELF", 64-bit, little-endian.)
        if head[..4] != *b"\x7fELF" || head[4] != 2 || head[5] != 1 {
            return None;
        }
        let (phoff, phentsize, phnum) = (u64_of(&head, 0x20), u16_of(&head, 0x36), u16_of(&head, 0x38));
        if phentsize < 56 || phnum > 512 {
            return None;
        }
        // Its segments: what is loaded where (to find a table by its
        // address), and the dynamic one.
        let (mut loads, mut dynamic) = (Vec::new(), None);
        for i in 0..phnum {
            let ph = read(phoff + i * phentsize, 56)?;
            let (kind, offset, vaddr, filesz) = (u32_of(&ph, 0), u64_of(&ph, 8), u64_of(&ph, 16), u64_of(&ph, 32));
            match kind {
                1 => loads.push((vaddr, offset, filesz)),
                2 => dynamic = Some((offset, filesz)),
                _ => {}
            }
        }
        let (at, len) = dynamic?;
        if len > 1 << 20 {
            return None;
        }
        let table = read(at, len as usize)?;
        let dynamic: Vec<(u64, u64)> = table.as_chunks::<16>().0.iter().map(|e| (u64_of(e, 0), u64_of(e, 8))).take_while(|(tag, _)| *tag != 0).collect();
        let mut linked = Linked { file, dynamic, strings: 0, loads };
        // (DT_STRTAB.)
        linked.strings = linked.at(linked.tag(5)?)?;
        Some(linked)
    }

    fn tag(&self, tag: u64) -> Option<u64> {
        self.dynamic.iter().find(|(t, _)| *t == tag).map(|(_, v)| *v)
    }

    /// Where an address is in the file.
    fn at(&self, address: u64) -> Option<u64> {
        self.loads.iter().find(|(vaddr, _, filesz)| address >= *vaddr && address < vaddr + filesz).map(|(vaddr, offset, _)| offset + (address - vaddr))
    }

    fn read(&self, at: u64, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        self.file.read_exact_at(&mut buf, at).ok().map(|()| buf)
    }

    /// The string at `name` in its strings. (A library's or a version's
    /// name is short; the file may end sooner than 256.)
    fn string(&self, name: u64) -> Option<String> {
        let mut buf = vec![0u8; 256];
        let got = self.file.read_at(&mut buf, self.strings + name).ok()?;
        let end = buf[..got].iter().position(|b| *b == 0)?;
        Some(String::from_utf8_lossy(&buf[..end]).into_owned())
    }

    /// The libraries it asks its loader for (`DT_NEEDED`).
    pub fn needed(&self) -> Vec<String> {
        self.dynamic.iter().filter(|(tag, _)| *tag == 1).filter_map(|(_, name)| self.string(*name)).collect()
    }

    /// The versions it needs of each library's symbols (`DT_VERNEED`:
    /// `libc.so.6` at `GLIBC_2.38`): a library older than the one it
    /// was linked against hasn't them, and the loader refuses the
    /// program ("version `GLIBC_2.43' not found").
    pub fn versions_needed(&self) -> Vec<(String, Vec<String>)> {
        let (Some(table), Some(count)) = (self.tag(0x6fff_fffe).and_then(|a| self.at(a)), self.tag(0x6fff_ffff)) else { return Vec::new() };
        let mut out = Vec::new();
        let mut at = table;
        for _ in 0..count.min(256) {
            // (vn_version, vn_cnt, vn_file, vn_aux, vn_next.)
            let Some(need) = self.read(at, 16) else { break };
            let (cnt, file, aux, next) = (u16_of(&need, 2), u32_of(&need, 4), u32_of(&need, 8), u32_of(&need, 12));
            let mut versions = Vec::new();
            let mut aux_at = at + aux;
            for _ in 0..cnt.min(256) {
                // (vna_hash, vna_flags, vna_other, vna_name, vna_next.)
                let Some(entry) = self.read(aux_at, 16) else { break };
                versions.extend(self.string(u32_of(&entry, 8)));
                match u32_of(&entry, 12) {
                    0 => break,
                    n => aux_at += n,
                }
            }
            if let Some(file) = self.string(file) {
                out.push((file, versions));
            }
            match next {
                0 => break,
                n => at += n,
            }
        }
        out
    }

    /// The versions of its symbols a library has (`DT_VERDEF`).
    pub fn versions_defined(&self) -> Vec<String> {
        let (Some(table), Some(count)) = (self.tag(0x6fff_fffc).and_then(|a| self.at(a)), self.tag(0x6fff_fffd)) else { return Vec::new() };
        let mut out = Vec::new();
        let mut at = table;
        for _ in 0..count.min(4096) {
            // (vd_version, vd_flags, vd_ndx, vd_cnt, vd_hash, vd_aux,
            // vd_next; its first aux entry is its own name.)
            let Some(def) = self.read(at, 20) else { break };
            let (aux, next) = (u32_of(&def, 12), u32_of(&def, 16));
            if let Some(entry) = self.read(at + aux, 8) {
                out.extend(self.string(u32_of(&entry, 0)));
            }
            match next {
                0 => break,
                n => at += n,
            }
        }
        out
    }
}

#[cfg(test)]
#[path = "../../../tools/dev/test_child.rs"]
mod test_child;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;
#[cfg(test)]
#[path = "../../../tools/dev/test_invocation.rs"]
mod test_invocation;

#[cfg(test)]
mod tests {
    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(75);

    struct HistoryFixtureChild {
        child: std::process::Child,
        cleaned: bool,
    }

    impl HistoryFixtureChild {
        fn spawn(command: &mut Command) -> Self {
            let child = command.process_group(0).spawn().unwrap();
            Self { child, cleaned: false }
        }

        fn finish(&mut self) -> io::Result<std::process::ExitStatus> {
            if !self.cleaned {
                // The fixture has its own process group. Keep the leader
                // unreaped until the group has been signalled.
                let _ = unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
                self.cleaned = true;
            }
            self.child.wait()
        }
    }

    impl Drop for HistoryFixtureChild {
        fn drop(&mut self) {
            let _ = self.finish();
        }
    }

    struct HistoryFixturePids(Vec<(i32, OwnedFd)>);

    impl Drop for HistoryFixturePids {
        fn drop(&mut self) {
            for (_, fd) in &self.0 {
                if !pidfd_exited(fd) {
                    let _ = signal_pidfd(fd, libc::SIGKILL);
                }
            }
            let refs: Vec<_> = self.0.iter().map(|(_, fd)| fd).collect();
            let _ = wait_all_pidfds(&refs, Instant::now() + Duration::from_secs(2));
        }
    }

    fn history_fixture_report(path: &Path, count: usize) -> Vec<i32> {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(line) = std::fs::read_to_string(path) {
                let pids: Vec<_> = line.split_whitespace().filter_map(|pid| pid.parse::<i32>().ok()).collect();
                if line.ends_with('\n') && pids.len() == count {
                    return pids;
                }
            }
            assert!(Instant::now() < until, "fixture didn't report its PIDs at {path:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pidfd_errors_preserve_invalid_ids_and_live_threads() {
        for pid in [-1, 0] {
            assert_eq!(pidfd_open_result(pid).err().unwrap().raw_os_error(), Some(libc::EINVAL));
        }
        std::thread::spawn(|| {
            let tid = std::fs::read_link("/proc/thread-self").unwrap();
            let tid = tid.file_name().unwrap().to_str().unwrap().parse().unwrap();
            assert_ne!(tid, std::process::id() as i32);
            assert_eq!(pidfd_error(tid, io::Error::from_raw_os_error(libc::EINVAL)).raw_os_error(), Some(libc::EINVAL));
            assert!(matches!(pin_live_pid(tid, |_| Ok(true)), PinResult::Failed(_)));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_process_that_left_its_group_behind_has_exited() {
        use std::process::Stdio;
        let folder = tempfile::tempdir().unwrap();
        let rt = folder.path().join("runtime");
        let root = folder.path().join("state");
        let trash = folder.path().join("trash");
        let paths = GuardedPaths { rt_dirs: std::slice::from_ref(&rt), state_root: &root, trash_root: &trash };
        let expected = ExpectedScreen { expected_pid: None, expected_started: Some(0), expected_last_used: None };
        let delete = || run_guarded_action_with_hook(&paths, GuardedVerb::Delete, "qa", expected, || {});
        let marker = root.join("qa/screen.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "{}").unwrap();

        // The parent holds each input pipe open until the guard reaps the child.
        let child = |program: &str, group| {
            let mut cmd = Command::new("/usr/bin/cat");
            cmd.arg0(program).env_clear().env("OLO_SCREEN", "qa").process_group(group);
            StandIn(cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
        };
        let mut leader = child("olo-session", 0);
        let pid = leader.pid();
        past_exec(&mut leader.0, "qa");
        record(&rt, "qa", pid);
        let mut member = child("olo-screen", pid);
        assert!(matches!(delete(), Err(GuardedError::Stale(_))));
        assert!(marker.exists());
        drop(leader);
        assert!(matches!(pin_live_pid(pid, |_| Ok(true)), PinResult::Exited));
        // New kernels already return ESRCH here. Exercise the older result too.
        assert_eq!(pidfd_error(pid, io::Error::from_raw_os_error(libc::EINVAL)).raw_os_error(), Some(libc::ESRCH));
        assert_eq!(delete(), Ok(None));
        assert!(!marker.exists());
        assert!(member.0.try_wait().unwrap().is_none());
    }

    #[test]
    #[ignore]
    fn history_fix2_non_utf8_comm_child() {
        let report = PathBuf::from(std::env::var_os("OLO_REX_FIX2_REPORT").unwrap());
        assert_eq!(report.file_name().unwrap(), "comm-pids");
        assert!(report.parent().unwrap().file_name().unwrap().as_encoded_bytes().starts_with(b"rex-stop-fix2-"));
        let comm = b"odd)\xffname\0";
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_NAME, comm.as_ptr(), 0, 0, 0) }, 0);
        let pid = std::process::id();
        // libtest can run this on a worker. Set the leader's comm as well,
        // so /proc/PID/stat (rather than only a task stat) has these bytes.
        std::fs::write(format!("/proc/self/task/{pid}/comm"), &comm[..comm.len() - 1]).unwrap();
        let stat = std::fs::read("/proc/self/stat").unwrap();
        assert!(stat.windows(comm.len() - 1).any(|bytes| bytes == &comm[..comm.len() - 1]));
        assert!(std::str::from_utf8(&stat).is_err());
        let mut child = Command::new("/usr/bin/sleep").arg("30").spawn().unwrap();
        std::fs::write(report, format!("{pid} {}\n", child.id())).unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn forced_stop_catches_a_helper_created_during_the_descendant_scan() {
        use std::io::Write as _;
        let folder = tempfile::tempdir().unwrap();
        let rt_fd = open_verified_owned_dir(folder.path(), false).unwrap();
        let ready = folder.path().join("ready");
        let report = folder.path().join("helper");
        let mut supervisor = HistoryFixtureChild::spawn(
            Command::new("/bin/bash")
                .args([
                    "-c",
                    r#"
                    exec 3<&0
                    (
                        echo "$BASHPID" > "$1"
                        IFS= read -r -u 3 -t 10 || exit 1
                        /usr/bin/sleep 30 &
                        echo "$!" > "$2"
                        wait
                    ) &
                    wait
                "#,
                    "fixture",
                ])
                .arg(&ready)
                .arg(&report)
                .env_clear()
                .env("OLO_SCREEN", "qa")
                .stdin(std::process::Stdio::piped()),
        );
        let pid = supervisor.child.id() as i32;
        let fd = pidfd_open_result(pid).unwrap();
        let ticks = proc_start_ticks(pid).unwrap();
        let worker = history_fixture_report(&ready, 1)[0];
        let mut trigger = supervisor.child.stdin.take();
        let mut helper = None;
        let stopped = force_stop_supervisor_and_descendants("qa", pid, Some(ticks), &fd, proc_state_ppid_start, |start| {
            let found = collect_verified_session_descendants(pid, start, "qa", &rt_fd, &fd)?;
            if let Some(mut pipe) = trigger.take() {
                assert!(found.iter().any(|(p, _)| *p == worker));
                writeln!(pipe, "start").unwrap();
                let child = history_fixture_report(&report, 1)[0];
                helper = Some(pidfd_open_result(child).unwrap());
                let deadline = Instant::now() + Duration::from_secs(2);
                while !std::fs::read(format!("/proc/{child}/cmdline")).is_ok_and(|cmd| cmd.starts_with(b"/usr/bin/sleep\0")) {
                    assert!(Instant::now() < deadline, "the fixture helper didn't start");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Ok(found)
        });
        assert!(stopped.is_ok(), "{stopped:?}");
        assert!(pidfd_exited(&helper.unwrap()), "a newly started helper survived Stop");
    }

    #[test]
    fn history_fix2_forced_stop_includes_a_non_utf8_comm_branch() {
        let folder = tempfile::Builder::new().prefix("rex-stop-fix2-").tempdir().unwrap();
        let root = folder.path();
        let runtime = root.join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let rt_fd = open_verified_owned_dir(&runtime, false).unwrap();
        let report = root.join("comm-pids");
        let supervisor = HistoryFixtureChild::spawn(
            Command::new("/bin/bash")
                .args(["-c", r#""$1" --ignored --exact screens::tests::history_fix2_non_utf8_comm_child --test-threads=1 & wait"#, "fixture"])
                .arg(std::env::current_exe().unwrap())
                .env("OLO_REX_FIX2_REPORT", &report)
                .env("OLO_SCREEN", "qa")
                .env_remove("OLO_APP_SERVER_SETTINGS")
                .env_remove("TABULA_SCREEN")
                .env_remove("TABULA_APP_SERVER_SETTINGS"),
        );
        let pid = supervisor.child.id() as i32;
        let supervisor_fd = pidfd_open_result(pid).unwrap();
        let ticks = proc_start_ticks(pid).unwrap();
        let pids = history_fixture_report(&report, 2);
        let pins: Vec<_> = pids.iter().map(|&pid| pidfd_open_result(pid).unwrap()).collect();
        assert!(std::str::from_utf8(&std::fs::read(format!("/proc/{}/stat", pids[0])).unwrap()).is_err());
        assert_eq!(parent_and_start(pids[0]).unwrap().0, pid);
        assert!(proc_start_ticks(pids[0]).is_some());
        let stopped = force_stop_supervisor_and_descendants("qa", pid, Some(ticks), &supervisor_fd, proc_state_ppid_start, |start| {
            collect_verified_session_descendants(pid, start, "qa", &rt_fd, &supervisor_fd)
        });
        assert!(stopped.is_ok(), "{stopped:?}");
        assert_eq!(pins.iter().map(pidfd_exited).collect::<Vec<_>>(), [true, true]);
    }

    #[test]
    fn history_fix2_fixture_drop_cleans_an_unreported_descendant() {
        let folder = tempfile::tempdir().unwrap();
        let report = folder.path().join("pid");
        let script = r#"(/usr/bin/sleep 30 & printf '%s %s\n' "$BASHPID" "$!" > "$1"; wait) & wait"#;
        let supervisor = HistoryFixtureChild::spawn(Command::new("/bin/bash").args(["-c", script, "fixture"]).arg(&report));
        let pids = history_fixture_report(&report, 2);
        // The supervisor guard has never seen either descendant's PID.
        let pins = HistoryFixturePids(pids.into_iter().map(|pid| (pid, pidfd_open_result(pid).unwrap())).collect());
        drop(supervisor);
        let refs: Vec<_> = pins.0.iter().map(|(_, fd)| fd).collect();
        assert!(wait_all_pidfds(&refs, Instant::now() + Duration::from_secs(1)), "dropping the supervisor leaked a descendant");
    }

    #[test]
    fn history_fix2_unreadable_stat_is_refused_for_a_live_branch() {
        let folder = tempfile::tempdir().unwrap();
        let report = folder.path().join("pid");
        let supervisor = HistoryFixtureChild::spawn(Command::new("/bin/bash").args(["-c", r#"/usr/bin/sleep 30 & printf '%s\n' "$!" > "$1"; wait"#, "fixture"]).arg(&report));
        let pid = supervisor.child.id() as i32;
        let supervisor_fd = pidfd_open_result(pid).unwrap();
        let ticks = proc_start_ticks(pid).unwrap();
        let child = history_fixture_report(&report, 1)[0];
        let child_fd = pidfd_open_result(child).unwrap();
        let runtime = open_verified_owned_dir(folder.path(), false).unwrap();
        let unreadable = |candidate| {
            if candidate == child { Err(io::ErrorKind::PermissionDenied.into()) } else { read_proc_stat(candidate) }
        };
        let snapshot = snapshot_process(child, &unreadable).unwrap().unwrap();
        assert_eq!(snapshot.parent, pid);
        assert!(snapshot.state_and_start.is_none());
        let stopped = force_stop_supervisor_and_descendants("qa", pid, Some(ticks), &supervisor_fd, proc_state_ppid_start, |start| {
            collect_verified_session_descendants_with_stat(pid, start, "qa", &runtime, &supervisor_fd, unreadable)
        });
        assert!(matches!(stopped, Err(GuardedError::Other(ref error)) if error.contains("stat")), "{stopped:?}");
        assert!(!pidfd_exited(&supervisor_fd));
        assert!(!pidfd_exited(&child_fd));

        let departed = HistoryFixtureChild::spawn(Command::new("/usr/bin/sleep").arg("30"));
        let departed_pid = departed.child.id() as i32;
        let departed_fd = pidfd_open_result(departed_pid).unwrap();
        signal_pidfd(&departed_fd, libc::SIGKILL).unwrap();
        assert!(wait_pidfd(&departed_fd, Duration::from_secs(2)));
        assert!(snapshot_process(departed_pid, &|_| Err(io::ErrorKind::PermissionDenied.into())).unwrap().is_none());
    }

    #[test]
    #[ignore]
    fn history_fix1_unreadable_env_child() {
        let marker = PathBuf::from(std::env::var_os("OLO_REX_FIX1_MARKER").unwrap());
        assert_eq!(marker.file_name().unwrap(), "unreadable-ready");
        assert!(marker.parent().unwrap().file_name().unwrap().as_encoded_bytes().starts_with(b"rex-stop-fix1-"));
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) }, 0);
        std::fs::write(marker, b"ready").unwrap();
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn history_fix1_forced_stop_resolves_child_cwd_and_respects_nested_session_boundaries() {
        let folder = tempfile::Builder::new().prefix("rex-stop-fix1-").tempdir().unwrap();
        let scratch = folder.path();
        let runtime = scratch.join("runtime");
        let other = scratch.join("other-runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::create_dir(&other).unwrap();
        let rt_fd = open_verified_owned_dir(&runtime, false).unwrap();
        let script = r#"
nested='
  /usr/bin/sleep 30 & ordinary=$!
  if [ "$2" = "unreadable" ]; then
    "$3" --ignored --exact screens::tests::history_fix1_unreadable_env_child & child=$!
    printf "%s %s %s\n" "$$" "$ordinary" "$child" > "$1"
  else
    printf "%s %s\n" "$$" "$ordinary" > "$1"
  fi
  wait
'
(cd "$1"; export TABULA_SCREEN=qa TABULA_APP_SERVER_SETTINGS=./qa-settings.json OLO_SCREEN=other OLO_APP_SERVER_SETTINGS="$2/other.json"; exec -a tabula-session /bin/bash -c "$nested" branch "$3/matching" readable "$4") &
(cd "$2"; export TABULA_SCREEN=qa TABULA_APP_SERVER_SETTINGS=qa-settings.json OLO_SCREEN=qa OLO_APP_SERVER_SETTINGS="$1/qa-settings.json"; exec -a tabula-session /bin/bash -c "$nested" branch "$3/unrelated" unreadable "$4") &
(cd "$1"; export TABULA_SCREEN=other TABULA_APP_SERVER_SETTINGS="$2/other.json" OLO_SCREEN=qa OLO_APP_SERVER_SETTINGS=qa-settings.json; exec -a olo-session /bin/bash -c "$nested" branch "$3/current" readable "$4") &
wait
"#;
        let mut supervisor = HistoryFixtureChild::spawn(
            Command::new("/bin/bash")
                .args(["-c", script, "fixture"])
                .arg(&runtime)
                .arg(&other)
                .arg(scratch)
                .arg(std::env::current_exe().unwrap())
                .env("OLO_REX_FIX1_MARKER", scratch.join("unreadable-ready")),
        );
        let supervisor_pid = supervisor.child.id() as i32;
        let supervisor_fd = pidfd_open_result(supervisor_pid).unwrap();
        let ticks = proc_start_ticks(supervisor_pid).unwrap();
        let mut pins = HistoryFixturePids(Vec::new());
        for (report, count) in [("matching", 2), ("unrelated", 3), ("current", 2)] {
            for pid in history_fixture_report(&scratch.join(report), count) {
                pins.0.push((pid, pidfd_open_result(pid).unwrap()));
            }
        }
        let until = Instant::now() + Duration::from_secs(3);
        while !scratch.join("unreadable-ready").is_file()
            || pins.0.iter().enumerate().any(|(index, (pid, _))| {
                let expected = match index {
                    0 | 2 => b"tabula-session".as_slice(),
                    5 => b"olo-session".as_slice(),
                    1 | 3 | 6 => b"/usr/bin/sleep".as_slice(),
                    _ => return false,
                };
                std::fs::read(format!("/proc/{pid}/cmdline")).ok().and_then(|cmd| cmd.split(|&byte| byte == 0).next().map(<[u8]>::to_vec)).as_deref() != Some(expected)
            })
        {
            assert!(Instant::now() < until, "nested fixtures didn't exec");
            std::thread::sleep(Duration::from_millis(10));
        }
        let stopped = force_stop_supervisor_and_descendants("qa", supervisor_pid, Some(ticks), &supervisor_fd, proc_state_ppid_start, |start| {
            collect_verified_session_descendants(supervisor_pid, start, "qa", &rt_fd, &supervisor_fd)
        });
        let exited: Vec<_> = pins.0.iter().map(|(_, fd)| pidfd_exited(fd)).collect();
        assert!(stopped.is_ok(), "{stopped:?}");
        assert_eq!(exited, [true, true, false, false, false, true, true]);
        supervisor.finish().unwrap();
    }

    #[test]
    fn history_fix1_forced_stop_refuses_an_unverifiable_live_branch() {
        for unreadable in [true, false] {
            let folder = tempfile::Builder::new().prefix("rex-stop-fix1-").tempdir().unwrap();
            let scratch = folder.path();
            let runtime = scratch.join("runtime");
            std::fs::create_dir(&runtime).unwrap();
            let rt_fd = open_verified_owned_dir(&runtime, false).unwrap();
            let script = if unreadable {
                r#""$1" --ignored --exact screens::tests::history_fix1_unreadable_env_child & child=$!; printf '%s\n' "$child" > "$2/pid"; wait"#
            } else {
                r#"(export OLO_SCREEN=qa OLO_APP_SERVER_SETTINGS="$2/missing/qa-settings.json"; exec -a olo-session /usr/bin/sleep 30) & child=$!; printf '%s\n' "$child" > "$2/pid"; wait"#
            };
            let supervisor = HistoryFixtureChild::spawn(
                Command::new("/bin/bash").args(["-c", script, "fixture"]).arg(std::env::current_exe().unwrap()).arg(scratch).env("OLO_REX_FIX1_MARKER", scratch.join("unreadable-ready")),
            );
            let supervisor_pid = supervisor.child.id() as i32;
            let supervisor_fd = pidfd_open_result(supervisor_pid).unwrap();
            let ticks = proc_start_ticks(supervisor_pid).unwrap();
            let pid = history_fixture_report(&scratch.join("pid"), 1)[0];
            let pins = HistoryFixturePids(vec![(pid, pidfd_open_result(pid).unwrap())]);
            let until = Instant::now() + Duration::from_secs(3);
            if unreadable {
                while !scratch.join("unreadable-ready").is_file() {
                    assert!(Instant::now() < until, "non-dumpable fixture didn't start");
                    std::thread::sleep(Duration::from_millis(10));
                }
                if std::fs::read(format!("/proc/{pid}/environ")).is_ok() {
                    // A test runner with ptrace privileges can inspect this child.
                    continue;
                }
            } else {
                while !std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmd| cmd.starts_with(b"olo-session\0")) {
                    assert!(Instant::now() < until, "settings fixture didn't exec");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let stopped = force_stop_supervisor_and_descendants("qa", supervisor_pid, Some(ticks), &supervisor_fd, proc_state_ppid_start, |start| {
                collect_verified_session_descendants(supervisor_pid, start, "qa", &rt_fd, &supervisor_fd)
            });
            assert!(stopped.is_err(), "unverifiable child must prevent forced Stop");
            assert!(!pidfd_exited(&supervisor_fd));
            assert!(!pidfd_exited(&pins.0[0].1));
        }
    }

    #[test]
    fn history_followup_rex_stop_append_respects_the_action_lock() {
        use std::sync::mpsc;
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("qa");
        std::fs::create_dir_all(&path).unwrap();
        let dir_fd = open_verified_owned_dir(&path, false).unwrap();
        let lock = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path.join("actions.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let (done, received) = mpsc::channel();
        let state = folder.path().to_owned();
        let worker = std::thread::spawn(move || {
            let dir = open_verified_owned_dir(&state.join("qa"), false).unwrap();
            done.send(record_stop_action_locked(Some(&dir), None, &state, "qa", 100, 1)).unwrap();
        });
        let while_locked = received.recv_timeout(Duration::from_secs(1));
        drop(lock);
        if while_locked.is_err() {
            received.recv_timeout(Duration::from_secs(3)).unwrap().ok();
        }
        worker.join().unwrap();
        record_stop_action_locked(Some(&dir_fd), None, folder.path(), "qa", 200, 1).unwrap();
        let contents = std::fs::read_to_string(path.join("actions.jsonl")).unwrap();
        assert_eq!((while_locked.is_ok_and(|result| result.is_err()), contents.lines().count()), (true, 1));
        assert_eq!(serde_json::from_str::<serde_json::Value>(contents.trim()).unwrap()["at"], 200);
        record_stop_action_locked(Some(&dir_fd), None, folder.path(), "qa", 100, 2).unwrap();
        let after = std::fs::read_to_string(path.join("actions.jsonl")).unwrap();
        assert!(after.starts_with(&contents));
        let last: serde_json::Value = serde_json::from_str(after.lines().last().unwrap()).unwrap();
        assert_eq!(last, serde_json::json!({"at":200,"ms":2,"kind":"stop","args":[]}));
    }

    #[test]
    fn history_followup_rex_home_reserves_time_for_kit_after_silent_proxies() {
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, mpsc};

        fn serve(path: &Path, until: Instant, mut reply: impl FnMut(&str) -> serde_json::Value + Send + 'static) -> std::thread::JoinHandle<()> {
            let listener = UnixListener::bind(path).unwrap();
            listener.set_nonblocking(true).unwrap();
            std::thread::spawn(move || {
                while Instant::now() < until {
                    let (mut peer, _) = match listener.accept() {
                        Ok(accepted) => accepted,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    };
                    peer.set_nonblocking(true).unwrap();
                    let mut line = Vec::new();
                    let mut chunk = [0; 1024];
                    while Instant::now() < until && line.len() < 16 * 1024 && !line.contains(&b'\n') {
                        match peer.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => line.extend_from_slice(&chunk[..n]),
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                            Err(_) => break,
                        }
                    }
                    let Some(end) = line.iter().position(|&byte| byte == b'\n') else {
                        break;
                    };
                    if writeln!(peer, "{}", reply(std::str::from_utf8(&line[..end]).unwrap())).is_err() {
                        break;
                    }
                }
            })
        }
        let folder = tempfile::tempdir().unwrap();
        let parent = std::fs::File::open(folder.path()).unwrap();
        let runtime = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
        let home = json!({"set": [], "unset": []});
        let mut app = HistoryFixtureChild::spawn(Command::new("/usr/bin/sleep").arg("25").env("OLO_HOME", home.to_string()));
        let pid = app.child.id();
        let silent: Vec<_> = [std::process::id(), pid].into_iter().map(|id| UnixListener::bind(runtime.join(format!("olo-wlproxy-{id}.sock"))).unwrap()).collect();
        let (stop_silent, silence) = mpsc::channel::<()>();
        let silent_worker = std::thread::spawn(move || {
            let _ = silence.recv_timeout(Duration::from_secs(4));
            drop(silent);
        });
        let moved = Arc::new(AtomicBool::new(false));
        let listed = Arc::new(AtomicBool::new(false));
        let (observed_move, observed_list) = (moved.clone(), listed.clone());
        let compositor_path = runtime.join("compositor.sock");
        let fixture_until = Instant::now() + Duration::from_secs(5);
        let compositor = serve(&compositor_path, fixture_until, move |line| {
            assert_eq!(serde_json::from_str::<serde_json::Value>(line).unwrap(), json!({"type": "list_windows"}));
            observed_list.store(true, Ordering::Release);
            json!({"type": "windows", "windows": if observed_move.load(Ordering::Acquire) { Vec::new() } else { vec![json!({"pid": pid})] }})
        });
        let kit_path = runtime.join(format!("olo-menus-{pid}.sock"));
        let received = moved.clone();
        let kit = serve(&kit_path, fixture_until, move |line| {
            assert_eq!(serde_json::from_str::<serde_json::Value>(line).unwrap(), json!({"move": home}));
            received.store(true, Ordering::Release);
            json!({"ok": true, "pid": pid})
        });
        let screen = RuntimeScreen {
            name: "qa".into(),
            wayland_display: "qa".into(),
            olo_socket: compositor_path.clone(),
            pid: 0,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: Some(1),
            start_ticks: None,
            launch_token: None,
        };
        let began = Instant::now();
        let (done, result) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            send_home_best_effort_until(&runtime, &screen, began + Duration::from_secs(3));
            let _ = done.send(began.elapsed());
        });
        let elapsed = result.recv_timeout(Duration::from_secs(6));
        let _ = stop_silent.send(());
        silent_worker.join().unwrap();
        let until = Instant::now() + Duration::from_millis(200);
        drop(connect_unix_nonblocking_deadline(&compositor_path, until, None));
        drop(connect_unix_nonblocking_deadline(&kit_path, until, None));
        compositor.join().unwrap();
        kit.join().unwrap();
        if elapsed.is_err() {
            assert!(result.recv_timeout(Duration::from_secs(2)).is_ok(), "Home worker still blocked after fixture closed");
        }
        worker.join().unwrap();
        app.finish().unwrap();
        assert_eq!((listed.load(Ordering::Acquire), moved.load(Ordering::Acquire)), (true, true));
        let elapsed = elapsed.expect("Home worker did not complete within the fixture deadline");
        assert!(elapsed < Duration::from_millis(3800), "Rex send_home took {elapsed:?}");
    }

    #[test]
    fn history_followup_forced_stop_prefers_each_session_executables_environment() {
        let folder = tempfile::tempdir().unwrap();
        let runtime = folder.path().join("runtime");
        let other = folder.path().join("other-runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let rt_fd = open_verified_owned_dir(&runtime, false).unwrap();
        let script = r#"
(export TABULA_SCREEN=qa TABULA_APP_SERVER_SETTINGS="$1/qa-settings.json" OLO_SCREEN=other OLO_APP_SERVER_SETTINGS="$2/other-settings.json"; exec -a tabula-session /usr/bin/sleep 30) &
legacy=$!
(export TABULA_SCREEN=other TABULA_APP_SERVER_SETTINGS="$2/other-settings.json" OLO_SCREEN=qa OLO_APP_SERVER_SETTINGS="$1/qa-settings.json"; exec -a tabula-session /usr/bin/sleep 30) &
unrelated=$!
(export TABULA_SCREEN=other TABULA_APP_SERVER_SETTINGS="$2/other-settings.json" OLO_SCREEN=qa OLO_APP_SERVER_SETTINGS="$1/qa-settings.json"; exec -a olo-session /usr/bin/sleep 30) &
current=$!
(export OLO_SCREEN=other TABULA_SCREEN=qa; exec /usr/bin/sleep 30) &
ordinary=$!
printf '%s %s %s %s\n' "$legacy" "$unrelated" "$current" "$ordinary" > "$3"
wait
"#;
        let report = folder.path().join("pids");
        let mut supervisor = HistoryFixtureChild::spawn(Command::new("/bin/bash").args(["-c", script, "fixture"]).arg(&runtime).arg(&other).arg(&report));
        let supervisor_pid = supervisor.child.id() as i32;
        let supervisor_fd = pidfd_open_result(supervisor_pid).unwrap();
        let ticks = proc_start_ticks(supervisor_pid).unwrap();
        let pids = history_fixture_report(&report, 4);
        let pins: Vec<_> = pids.iter().map(|&pid| pidfd_open_result(pid).unwrap()).collect();
        let expected: [&[u8]; 4] = [b"tabula-session", b"tabula-session", b"olo-session", b"/usr/bin/sleep"];
        let ready = Instant::now() + Duration::from_secs(2);
        while !pids.iter().zip(expected).all(|(pid, wanted)| std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmd| cmd.split(|&byte| byte == 0).next() == Some(wanted))) {
            assert!(Instant::now() < ready, "fixture children did not exec");
            std::thread::sleep(Duration::from_millis(5));
        }
        let stopped = force_stop_supervisor_and_descendants("qa", supervisor_pid, Some(ticks), &supervisor_fd, proc_state_ppid_start, |start| {
            collect_verified_session_descendants(supervisor_pid, start, "qa", &rt_fd, &supervisor_fd)
        });
        let exited = pins.iter().map(pidfd_exited).collect::<Vec<_>>();
        supervisor.finish().unwrap();
        let pin_refs: Vec<_> = pins.iter().collect();
        assert!(wait_all_pidfds(&pin_refs, Instant::now() + Duration::from_secs(2)));
        assert!(stopped.is_ok(), "{stopped:?}");
        assert_eq!(exited, [true, false, true, false]);
    }

    #[test]
    fn recorder_cluster_rex_lists_the_pre_rename_session() {
        use std::os::unix::process::CommandExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new("/usr/bin/sleep")
            .arg0("tabula-session")
            .arg("30")
            .env("OLO_SCREEN", "other")
            .env("OLO_APP_SERVER_SETTINGS", "/wrong-runtime/qa-settings.json")
            .env("TABULA_SCREEN", "qa")
            .env("TABULA_APP_SERVER_SETTINGS", dir.path().join("qa-settings.json"))
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let descriptor = json!({
            "name": "qa", "wayland_display": "test", "olo_socket": "test.sock",
            "pid": pid, "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 1000,
        });
        std::fs::write(dir.path().join("qa.json"), serde_json::to_vec(&descriptor).unwrap()).unwrap();
        let listed = find_running_screen_pinned_in(&[dir.path().to_owned()], "qa").unwrap().is_some();
        let wrong_name = screen_pid_running("elsewhere", pid, None).unwrap();
        let dir_fd = open_verified_owned_dir(dir.path(), false).unwrap();
        let verified = matches!(verify_session_process("qa", &dir_fd, dir.path(), pid, None), PidVerify::Alive);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((listed, wrong_name, verified), (true, false, true));
    }

    #[test]
    fn screen_install_keeps_the_desktop_that_arrived_during_a_rex_download() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path();
        let prefix = olo_screen_runtime::managed_prefix(home);
        let local = home.join(".local");
        let payload = home.join("unpacked");
        fs::create_dir_all(payload.join("bin")).unwrap();
        fs::write(payload.join("bin/olo-screen"), b"bundle").unwrap();
        fs::write(payload.join("VERSION"), "9-test").unwrap();
        let place = |before: &mut dyn FnMut() -> Result<(), Held>| -> Result<_, olo_release::NotInstalled<Held>> {
            before().map_err(olo_release::NotInstalled::Refused)?;
            let changed = olo_release::place_prefix(&payload, &prefix, &[], None, &mut |_, _| {})?;
            Ok((changed, "9-test".to_owned()))
        };

        let reply = install_olo(
            &prefix,
            Some(home),
            None,
            || Ok(Vec::new()),
            |before| {
                fs::create_dir_all(local.join("share/olo")).unwrap();
                fs::write(local.join("share/olo/version"), "9-test").unwrap();
                fs::create_dir_all(local.join("bin")).unwrap();
                for name in olo_screen_runtime::PROGRAMS {
                    let path = local.join("bin").join(name);
                    fs::write(&path, "OLO_TEST_SCREEN_CAPS=screens-state\n").unwrap();
                    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
                }
                place(before)
            },
        )
        .unwrap();
        assert_eq!(reply["desktop_managed"], true);
        assert!(!prefix.exists(), "a partial bundle would hide the desktop");
        let again = install_olo(&prefix, Some(home), None, || Ok(Vec::new()), |_| panic!("started another download")).unwrap();
        assert_eq!(again["desktop_managed"], true);

        // The same host can still accept an explicit separate bundle.
        install_olo(&prefix, None, None, || Ok(Vec::new()), place).unwrap();
        assert_eq!(fs::read(prefix.join("bin/olo-screen")).unwrap(), b"bundle");
        assert_eq!(fs::read_to_string(local.join("bin/olo-screen")).unwrap(), "OLO_TEST_SCREEN_CAPS=screens-state\n");
    }

    #[test]
    fn screen_install_repairs_a_stale_or_missing_tag_once() {
        use olo_release::{Origin, Release, Source, place_prefix};
        use std::fs;

        let scratch = tempfile::tempdir().unwrap();
        let prefix = scratch.path().join("desktop");
        let payload = scratch.path().join("unpacked");
        let release = Release {
            version: "2026.12.10-12345678".into(),
            tag: "v2026.12.10.2".into(),
            title: String::new(),
            summary: None,
            repo: "sam/desktop".into(),
            published: 1,
            committed: None,
            source: Source { name: String::new(), archive: Origin::File(payload.clone()), sums: Origin::File(payload.join("sums")) },
            sums: String::new(),
            sizes: Vec::new(),
        };
        fs::create_dir_all(payload.join("bin")).unwrap();
        fs::write(payload.join("bin/olo-screen"), b"screen").unwrap();
        fs::write(payload.join("VERSION"), &release.version).unwrap();
        // (As `olo_release::install_repo_checking` does once it has fetched
        // and unpacked: the screens asked again, then Olo put.)
        let put = |before_placing: &mut dyn FnMut() -> Result<(), Held>| -> Result<(Vec<String>, String), olo_release::NotInstalled<Held>> {
            before_placing().map_err(olo_release::NotInstalled::Refused)?;
            Ok(place_prefix(&payload, &prefix, &[], Some(&release), &mut |_, _| {}).map(|changed| (changed, release.version.clone()))?)
        };
        put(&mut || Ok(())).unwrap();

        let share = prefix.join("share/olo");
        let record = share.join("release.json");
        // An interrupted install wrote the new version but left the previous tag.
        fs::write(&record, br#"{"tag":"v2026.12.10"}"#).unwrap();
        let held = install_olo(&prefix, None, Some(&release), || Ok(vec!["work".into()]), put).unwrap();
        assert_eq!(held["held"], json!(["work"]), "{held}");
        assert_eq!(read_installed_tag(&prefix).as_deref(), Some("v2026.12.10"));
        // Screens that couldn't be checked may run: nothing is put under them.
        let unchecked = || install_olo(&prefix, None, Some(&release), || Err("work.json is no screen's record".into()), |_| panic!("installed under screens that were not checked"));
        assert_eq!(unchecked().unwrap_err(), "Olo was left as it is. The screens that run here could not be checked: work.json is no screen's record");
        assert_eq!(read_installed_tag(&prefix).as_deref(), Some("v2026.12.10"));
        // A session outlasts the version file: with none, the screens are
        // asked for all the same, and a repair is not put under them.
        let version = share.join("version");
        let was = fs::read(&version).unwrap();
        fs::remove_file(&version).unwrap();
        assert!(unchecked().is_err());
        let held = install_olo(&prefix, None, Some(&release), || Ok(vec!["work".into()]), |_| panic!("installed under a running screen")).unwrap();
        assert_eq!((&held["held"], &held["installed"]), (&json!(["work"]), &json!(null)), "{held}");
        fs::write(&version, was).unwrap();
        // A screen that starts while Olo is fetched is seen by the second
        // look, right before Olo is put: nothing is put under it either.
        // And a second look that fails is said as the first is.
        let looks = std::cell::Cell::new(0);
        let second = |then: Result<Vec<String>, String>| {
            looks.set(0);
            install_olo(
                &prefix,
                None,
                Some(&release),
                || {
                    looks.set(looks.get() + 1);
                    if looks.get() == 1 { Ok(Vec::new()) } else { then.clone() }
                },
                put,
            )
        };
        let held = second(Ok(vec!["work".into()])).unwrap();
        assert_eq!((&held["held"], held["installed"].as_str(), looks.get()), (&json!(["work"]), Some(release.version.as_str()), 2), "{held}");
        assert_eq!(read_installed_tag(&prefix).as_deref(), Some("v2026.12.10"));
        assert_eq!(second(Err("work.json is no screen's record".into())).unwrap_err(), "Olo was left as it is. The screens that run here could not be checked: work.json is no screen's record");
        assert_eq!(read_installed_tag(&prefix).as_deref(), Some("v2026.12.10"));
        // Another install put another Olo here while this one fetched, and
        // a screen runs on it: the held reply names the Olo that is here
        // now, as the status after it does.
        let before = fs::read(&version).unwrap();
        looks.set(0);
        let held = install_olo(
            &prefix,
            None,
            Some(&release),
            || {
                looks.set(looks.get() + 1);
                Ok(if looks.get() == 1 { Vec::new() } else { vec!["work".into()] })
            },
            |before_placing| {
                fs::write(&version, "2026.12.11-abcdef01\n").unwrap();
                before_placing().map_err(olo_release::NotInstalled::Refused)?;
                panic!("installed under a running screen")
            },
        )
        .unwrap();
        assert_eq!((&held["held"], held["installed"].as_str()), (&json!(["work"]), Some("2026.12.11-abcdef01")), "{held}");
        fs::write(&version, before).unwrap();

        let repair = || {
            let first = install_olo(&prefix, None, Some(&release), || Ok(Vec::new()), put).unwrap();
            assert!(first.get("was").is_none(), "{first}");
            assert_eq!(read_installed_meta(&prefix).0.as_ref(), Some(&release.version));
            assert_eq!(read_installed_tag(&prefix).as_ref(), Some(&release.tag));
            let again = install_olo(&prefix, None, Some(&release), || Ok(Vec::new()), |_| panic!("installed twice")).unwrap();
            assert_eq!(again["was"], true);
        };
        repair();
        fs::remove_file(&record).unwrap();
        repair();
        fs::write(share.join("version"), "older").unwrap();
        repair();
    }

    const IN_SANDBOX: &str = "OLO_REX_LINK_TEST_IN_SANDBOX";

    /// In a user namespace that maps only the account's own user, as an Armada agent's
    /// sandbox is (root's folders owned there by the overflow user), a stream's scratch
    /// folder is made under `/var/tmp`, as under the sandbox's `/run`: every stream of an
    /// agent's screen ended "capture scratch unavailable: unsafe ancestor directory /run".
    /// One under a folder anyone may write is still refused there. (Run again in such a
    /// namespace; where one can't be made, it says so and passes.)
    #[test]
    fn scratch_is_made_in_a_sandbox_whose_namespace_maps_only_its_user() {
        let test = "screens::tests::scratch_is_made_in_a_sandbox_whose_namespace_maps_only_its_user";
        let invocation = test_invocation::Invocation { marker: IN_SANDBOX, test, args: &["--exact", test, "--nocapture", "--test-threads", "1"] };
        if invocation.is_child() {
            let base = std::env::current_dir().unwrap();
            // stay-home builds /var as the test user. Use the kernel's
            // unmapped ID for both paths, regardless of who made /var.
            let overflow = std::fs::read_to_string("/proc/sys/kernel/overflowuid").unwrap();
            let owner = overflow.trim().parse().unwrap();
            assert!(root_unmapped_owner(Path::new("/var"), owner), "an unmapped system folder was refused");
            assert!(!root_unmapped_owner(Path::new("/var/lib/someone"), owner), "any folder of the overflow user was trusted");
            let made = TrustedTempDir::create(&base.join("views"), "stream-shot", "stream-");
            assert!(made.is_ok(), "no scratch folder in the sandbox: {:?}", made.err());
            let shared = base.join("shared");
            std::fs::create_dir_all(&shared).unwrap();
            std::fs::set_permissions(&shared, <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o777)).unwrap();
            assert!(TrustedTempDir::create(&shared.join("views"), "stream-shot", "stream-").is_err(), "a folder anyone may write was taken");
            return;
        }
        // SAFETY: a plain getter.
        let uid = unsafe { libc::getuid() };
        let uid_map = format!("{uid} {uid} 1");
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        let (_scratch, base) = crate::scratch::new("userns");
        invocation.prepare(cmd.env_clear().current_dir(&base));
        // SAFETY: only system calls on memory made before the fork.
        unsafe {
            cmd.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let fd = libc::open(c"/proc/self/uid_map".as_ptr(), libc::O_WRONLY);
                if fd < 0 || libc::write(fd, uid_map.as_ptr().cast(), uid_map.len()) < 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(fd);
                Ok(())
            });
        }
        let out = cmd.output();
        match out {
            Ok(out) => {
                let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                assert!(out.status.success() && said.contains("1 passed"), "in the namespace:\n{said}");
            }
            Err(e) => eprintln!("no user namespace of its own here ({e}): not tried"),
        }
    }

    /// A C library older than a program was linked against is said by
    /// the versions it lacks; one that isn't here at all is `missing`'s
    /// to say, not this.
    #[test]
    fn an_older_library_is_said_by_the_versions_it_lacks() {
        let needs = vec![
            ("libc.so.6".to_owned(), vec!["GLIBC_2.34".to_owned(), "GLIBC_2.43".to_owned(), "GLIBC_2.42".to_owned()]),
            ("libm.so.6".to_owned(), vec!["GLIBC_2.29".to_owned()]),
            ("libabsent.so.1".to_owned(), vec!["ABSENT_1".to_owned()]),
        ];
        let mut older = Default::default();
        lacking(&needs, &mut older, &mut |library| match library {
            "libc.so.6" => Some(vec!["GLIBC_2.2.5".into(), "GLIBC_2.34".into(), "GLIBC_2.39".into()]),
            "libm.so.6" => Some(vec!["GLIBC_2.29".into()]),
            _ => None,
        });
        assert_eq!(serde_json::to_string(&older).unwrap(), r#"{"libc.so.6":["GLIBC_2.42","GLIBC_2.43"]}"#);
    }

    /// Chrome's installer isn't run on a host where Olo's programs can't start (it
    /// is one of them): a server lacking their libraries was told "Chrome wasn't put
    /// here (… exit status: 127)", the loader's status, beside the line that named
    /// the libraries. And where it is run and the loader stops it, that is said.
    #[test]
    fn chromes_installer_isnt_run_where_olos_programs_cant_start() {
        use std::os::unix::fs::PermissionsExt;
        let (_scratch, prefix) = crate::scratch::new("chrome");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let (launcher, ran) = (prefix.join("bin/olo-chrome"), prefix.join("ran"));
        std::fs::write(&launcher, format!("#!/bin/sh\ntouch {}\nexit 127\n", ran.display())).unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(put_chrome(&prefix, &["libseat.so.1".to_owned()]), None);
        assert!(!ran.exists(), "the installer was run on a host that lacks a library");

        let said = put_chrome(&prefix, &[]).expect("a launcher the loader stopped is said");
        assert!(ran.exists());
        assert!(said.contains("couldn't start") && !said.contains("127"), "{said}");
    }

    /// A host that has every library Olo's programs are linked to, and not the ones its
    /// session opens as it starts, is not ready, and says which it lacks: such a host
    /// passed, and every screen started on it ended at once. (Here: an Olo of one program,
    /// this test's own, and a folder of libraries holding only what it is linked to.)
    #[test]
    fn a_host_without_what_the_session_opens_as_it_starts_is_not_ready() {
        let (_scratch, dir) = crate::scratch::new("opened");
        let (bin, libs) = (dir.join("olo/bin"), dir.join("lib"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&libs).unwrap();
        let me = std::env::current_exe().unwrap();
        std::os::unix::fs::symlink(&me, bin.join("olo-screen")).unwrap();
        let real = library_dirs();
        for library in Linked::open(&me).unwrap().needed() {
            let here = real.iter().map(|d| d.join(&library)).find(|p| p.exists()).unwrap_or_else(|| panic!("{library} is on no path of this host's"));
            std::os::unix::fs::symlink(here, libs.join(&library)).unwrap();
        }
        let lacking = host_readiness_in(&dir.join("olo"), Some("1.0"), std::slice::from_ref(&libs));
        assert_eq!(lacking.missing, ["libEGL.so.1", "libvulkan.so.1", "libwayland-client.so.0", "libwayland-server.so.0"]);
        assert!(lacking.not_set_up_reason.as_deref().is_some_and(|why| why.contains("libwayland-server.so.0")), "{:?}", lacking.not_set_up_reason);
        for library in OPENED_AS_IT_STARTS {
            std::fs::write(libs.join(library), b"").unwrap();
        }
        assert!(host_readiness_in(&dir.join("olo"), Some("1.0"), std::slice::from_ref(&libs)).missing.is_empty());
    }

    /// This test's own program asks for the C library, at versions of
    /// its symbols this host's has (it runs); a script asks for nothing.
    #[test]
    fn a_programs_libraries_are_read_from_its_headers() {
        let me = Linked::open(&std::env::current_exe().unwrap()).expect("a test is a dynamic program");
        let libraries = me.needed();
        assert!(libraries.iter().any(|l| l.starts_with("libc.so")), "{libraries:?}");
        let scratch = test_dir::new("olo-screens-needed-");
        let script = scratch.path().join("script");
        std::fs::write(&script, "#!/bin/sh\necho hello\n").unwrap();
        assert!(Linked::open(&script).is_none());
        // And this host has what it asks for, each at the versions it needs.
        let dirs = library_dirs();
        for library in &libraries {
            assert!(dirs.iter().any(|d| d.join(library).exists()), "{library} in none of {dirs:?}");
        }
        let versions = me.versions_needed();
        let (_, of_c) = versions.iter().find(|(library, _)| library.starts_with("libc.so")).expect("versions of the C library's symbols");
        assert!(of_c.iter().any(|v| v.starts_with("GLIBC_2.")), "{of_c:?}");
        for (library, needs) in &versions {
            let here = dirs.iter().map(|d| d.join(library)).find(|p| p.exists()).and_then(|p| Linked::open(&p)).map(|l| l.versions_defined()).unwrap_or_default();
            assert!(here.len() >= needs.len(), "{library} defines {here:?}");
            for version in needs {
                assert!(here.contains(version), "{library} has no {version}: {here:?}");
            }
        }
    }

    #[test]
    fn review_2_25_33_controller_exe_session_cmdline_and_timeout_ceil() {
        // Findings 2 & 25: `olo-screenshot` is NOT a controller; `olo-rex` and `olo-rex-link*` ARE.
        assert!(!is_controller_exe(Path::new("/usr/bin/olo-screenshot")));
        assert!(!is_controller_exe(Path::new("/usr/bin/sleep")));
        assert!(is_controller_exe(Path::new("/usr/bin/olo-screen")));
        assert!(is_controller_exe(Path::new("/usr/bin/tabula-screen")));
        assert!(is_controller_exe(Path::new("/usr/bin/olo-rex")));
        assert!(is_controller_exe(Path::new("/tmp/olo-rex-link-abc123-x86_64 (deleted)")));

        // Finding 25: only `olo-session` / `tabula-session` basenames pass session identity.
        assert!(is_session_cmdline(b"/usr/bin/olo-session\0--headless\0"));
        assert!(is_session_cmdline(b"olo-session\0"));
        assert!(is_session_cmdline(b"/opt/bin/tabula-session\0"));
        assert!(!is_session_cmdline(b"/bin/sleep\x0060\0"));
        assert!(!is_session_cmdline(b"/usr/bin/not-olo-session\0"));

        // Finding 33: positive sub-ms remainders round UP to 1 ms so poll never spins.
        assert_eq!(timeout_ms_ceil(Duration::ZERO), 0);
        assert_eq!(timeout_ms_ceil(Duration::from_nanos(1)), 1);
        assert_eq!(timeout_ms_ceil(Duration::from_micros(999)), 1);
        assert_eq!(timeout_ms_ceil(Duration::from_millis(1)), 1);
        assert_eq!(timeout_ms_ceil(Duration::from_micros(1_001)), 2);
    }

    fn thread_cpu_ns() -> u64 {
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        (ts.tv_sec.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec.max(0) as u64)
    }

    /// Finding 27: `write_all_cancellable` MUST NOT spin at 100% CPU when
    /// stdout is full and unread request bytes sit on stdin (both pipe and
    /// Unix stream socket), and MUST still cancel immediately when stdin closes.
    #[test]
    fn review2_w2_write_all_cancellable_no_cpu_spin_with_unread_stdin() {
        use std::os::unix::net::UnixStream;

        // (A) Pipe stdin with unread data + full stdout pipe.
        let mut out_pipe = [-1i32; 2];
        let mut in_pipe = [-1i32; 2];
        assert_eq!(unsafe { libc::pipe2(out_pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        assert_eq!(unsafe { libc::pipe2(in_pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        let out_rd = OwnedFd::new(out_pipe[0]);
        let out_wr = OwnedFd::new(out_pipe[1]);
        let in_rd = OwnedFd::new(in_pipe[0]);
        let in_wr = OwnedFd::new(in_pipe[1]);
        let unread = b"{\"op\":\"frame_at\",\"req\":1,\"at\":100}\n";
        assert!(unsafe { libc::write(in_wr.raw(), unread.as_ptr().cast(), unread.len()) } > 0);

        let wr_fd = out_wr.raw();
        let cancel_fd = in_rd.raw();
        let t = std::thread::spawn(move || {
            let big = vec![b'x'; 512 * 1024];
            let cpu0 = thread_cpu_ns();
            let res = write_all_cancellable(wr_fd, &big, &[CancelFd::StdinEof(cancel_fd)]);
            let cpu1 = thread_cpu_ns();
            (res, cpu1.saturating_sub(cpu0))
        });
        std::thread::sleep(Duration::from_millis(120));
        drop(in_wr);
        let (res, cpu_ns) = t.join().unwrap();
        assert!(res.is_err(), "closing stdin must cancel blocked write_all_cancellable");
        assert!(cpu_ns < 25_000_000, "Finding 27: pipe write_all_cancellable spun CPU ({:.1} ms CPU in 120 ms wall) with unread stdin!", cpu_ns as f64 / 1e6);
        drop(out_rd);
        drop(out_wr);
        drop(in_rd);

        // (B) Unix socket stdin with unread data + full stdout pipe.
        let mut out_pipe2 = [-1i32; 2];
        assert_eq!(unsafe { libc::pipe2(out_pipe2.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        let out_rd2 = OwnedFd::new(out_pipe2[0]);
        let out_wr2 = OwnedFd::new(out_pipe2[1]);
        let (sock_rd, mut sock_wr) = UnixStream::pair().unwrap();
        sock_rd.set_nonblocking(true).unwrap();
        sock_wr.write_all(unread).unwrap();
        let wr_fd2 = out_wr2.raw();
        let cancel_fd2 = sock_rd.as_raw_fd();
        let t2 = std::thread::spawn(move || {
            let big = vec![b'y'; 512 * 1024];
            let cpu0 = thread_cpu_ns();
            let res = write_all_cancellable(wr_fd2, &big, &[CancelFd::StdinEof(cancel_fd2)]);
            let cpu1 = thread_cpu_ns();
            (res, cpu1.saturating_sub(cpu0))
        });
        std::thread::sleep(Duration::from_millis(120));
        drop(sock_wr);
        let (res2, cpu_ns2) = t2.join().unwrap();
        assert!(res2.is_err(), "closing Unix socket stdin must cancel blocked write_all_cancellable");
        assert!(cpu_ns2 < 25_000_000, "Finding 27: socket write_all_cancellable spun CPU ({:.1} ms CPU in 120 ms wall) with unread stdin!", cpu_ns2 as f64 / 1e6);
        drop(out_rd2);
        drop(out_wr2);
        drop(sock_rd);
    }

    /// Finding 43: `fallback_runtime_dir_in` prefers a private owned `/run/user/<uid>`,
    /// rejects world-readable or symlinked dirs, and falls back to `0700` under
    /// `/var/tmp` (never `/tmp`).
    #[test]
    fn review2_w3_runtime_dir_fallback_prefers_private_run_user_and_never_uses_tmp() {
        use std::os::unix::fs::PermissionsExt as _;

        let uid = unsafe { libc::geteuid() };
        let (_scratch, base) = crate::scratch::new("runtime");
        let good_run = base.join("good-run");
        let wide_run = base.join("wide-run");
        let missing_run = base.join("missing-run");
        let var_tmp = base.join("vartmp");
        std::fs::create_dir_all(&good_run).unwrap();
        std::fs::set_permissions(&good_run, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(&wide_run).unwrap();
        std::fs::set_permissions(&wide_run, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(&var_tmp).unwrap();

        assert_eq!(fallback_runtime_dir_in(uid, &good_run, &var_tmp).unwrap(), good_run);
        let fb1 = fallback_runtime_dir_in(uid, &wide_run, &var_tmp).unwrap();
        assert_eq!(fb1, var_tmp.join(format!("olo-runtime-{uid}")));
        assert_eq!(std::fs::symlink_metadata(&fb1).unwrap().mode() & 0o777, 0o700);
        let fb2 = fallback_runtime_dir_in(uid, &missing_run, &var_tmp).unwrap();
        assert_eq!(fb2, fb1);

        std::os::unix::fs::symlink(&good_run, &missing_run).unwrap();
        assert_eq!(fallback_runtime_dir_in(uid, &missing_run, &var_tmp).unwrap(), fb1);
    }

    #[test]
    fn a_guarded_stop_refuses_a_reused_pid_even_for_the_same_screen_name() {
        let (_scratch, base) = crate::scratch::new("stale-screen");
        let rt = base.join("run/olo-screens");
        let state = base.join("state");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::create_dir_all(state.join("qa")).unwrap();
        let paths = GuardedPaths { rt_dirs: std::slice::from_ref(&rt), state_root: &state, trash_root: &base.join("trash") };
        let mut session = StandIn::start(Path::new("/bin/sleep"), "qa");
        let pid = session.pid();
        let ticks = proc_start_ticks(pid).unwrap();
        let descriptor = rt.join("qa.json");
        let mut screen = json!({"name":"qa", "olo_socket":rt.join("qa.sock"), "pid":pid, "width":800, "height":600, "started":42});
        for recorded in [None, Some(ticks)] {
            if let Some(start) = recorded {
                screen["start_ticks"] = json!(start);
            }
            std::fs::write(&descriptor, screen.to_string()).unwrap();
            assert!(find_running_screen_pinned_in(paths.rt_dirs, "qa").unwrap().is_some());
        }
        screen["start_ticks"] = json!(ticks + 1);
        std::fs::write(&descriptor, screen.to_string()).unwrap();
        let selected = matches!(find_running_screen_pinned_in(paths.rt_dirs, "qa"), Ok(Some(_)));
        let expected = ExpectedScreen { expected_pid: None, expected_started: Some(42), expected_last_used: None };
        let stopped = run_guarded_action_with_hook(&paths, GuardedVerb::Stop, "qa", expected, || {});
        assert_eq!((selected, stopped.is_ok(), session.0.try_wait().unwrap().is_some()), (false, false, false));
        assert_eq!(std::fs::read_to_string(&descriptor).unwrap(), screen.to_string());
        assert!(!state.join("qa/actions.jsonl").exists());
    }

    /// Round 3 Req 1 (hardened in Round 3b): deterministic zero-window proof
    /// using bounded channel rendezvous (zero sleeps, parent sender dropped so a
    /// panicking contender never hangs).
    #[test]
    fn round3_req1_zero_window_lifecycle_lock_hook() {
        use std::sync::mpsc;

        let (_scratch, base) = crate::scratch::new("hook");
        let rt_dir = base.join("run/olo-screens");
        let state_root = base.join("state/olo/screens");
        let trash_root = base.join("data/Trash");
        std::fs::create_dir_all(&rt_dir).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&trash_root).unwrap();

        let write_rt = |rt: &Path, name: &str, pid: i32, started: u64| {
            std::fs::write(
                rt.join(format!("{name}.json")),
                serde_json::to_vec(&json!({
                    "name": name,
                    "wayland_display": format!("w-{name}"),
                    "olo_socket": rt.join(format!("{name}.sock")),
                    "pid": pid,
                    "width": 800,
                    "height": 600,
                    "scale": 1.0,
                    "sound": false,
                    "started": started
                }))
                .unwrap(),
            )
            .unwrap();
        };

        let paths = GuardedPaths { rt_dirs: std::slice::from_ref(&rt_dir), state_root: &state_root, trash_root: &trash_root };

        // --- 1. Guarded STOP holds NAME.lifecycle.lock across look -> act ---
        let mut s_old = StandIn::start(Path::new("/bin/sleep"), "s1");
        write_rt(&rt_dir, "s1", s_old.pid(), 1000);
        let rt_for_thread = rt_dir.clone();
        let (nb_tx, nb_rx) = mpsc::channel::<bool>();
        let mut nb_tx = Some(nb_tx);
        let mut contender: Option<std::thread::JoinHandle<StandIn>> = None;

        let res = run_guarded_action_with_hook(&paths, GuardedVerb::Stop, "s1", ExpectedScreen { expected_pid: None, expected_started: Some(1000), expected_last_used: None }, || {
            let rt_c = rt_for_thread.clone();
            let tx = nb_tx.take().unwrap();
            contender = Some(std::thread::spawn(move || {
                let f = std::fs::OpenOptions::new().read(true).write(true).open(rt_c.join("s1.lifecycle.lock")).unwrap();
                let nb_rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                let blocked = nb_rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK);
                drop(f);
                tx.send(blocked).unwrap();
                let _guard = acquire_runtime_locks(std::slice::from_ref(&rt_c), "s1", HANG_GUARD, true).unwrap();
                let s_new = StandIn::start(Path::new("/bin/sleep"), "s1");
                std::fs::write(
                    rt_c.join("s1.json"),
                    serde_json::to_vec(&json!({
                        "name": "s1",
                        "wayland_display": "w-s1",
                        "olo_socket": rt_c.join("s1.sock"),
                        "pid": s_new.pid(),
                        "width": 800,
                        "height": 600,
                        "scale": 1.0,
                        "sound": false,
                        "started": 2000
                    }))
                    .unwrap(),
                )
                .unwrap();
                s_new
            }));
            assert!(nb_rx.recv_timeout(HANG_GUARD).unwrap(), "NAME.lifecycle.lock must be held between look and act");
        });
        assert_eq!(res, Ok(None));
        let _ = test_child::wait(&mut s_old.0, Instant::now() + HANG_GUARD);
        let s_new = contender.unwrap().join().unwrap();
        let cur = read_runtime_screen(&rt_dir.join("s1.json")).expect("replacement s1.json must survive");
        assert_eq!(cur.started, Some(2000));
        assert!(screen_pid_running("s1", s_new.pid(), None).unwrap());
        let stale = run_guarded_action_with_hook(&paths, GuardedVerb::Stop, "s1", ExpectedScreen { expected_pid: None, expected_started: Some(1000), expected_last_used: None }, || {
            panic!("hook must not run when check fails")
        });
        assert_eq!(stale, Err(GuardedError::Stale("s1 was started again since you asked".into())));
        drop(s_new);
        let _ = std::fs::remove_file(rt_dir.join("s1.json"));

        // --- 2. Guarded CLEAR HISTORY holds NAME.lifecycle.lock across look -> act ---
        let s2_dir = state_root.join("s2");
        std::fs::create_dir_all(&s2_dir).unwrap();
        std::fs::write(s2_dir.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        std::fs::write(s2_dir.join("actions.jsonl"), "{\"at\":5000,\"ms\":10,\"kind\":\"click\"}\n").unwrap();
        let (nb_tx2, nb_rx2) = mpsc::channel::<bool>();
        let mut nb_tx2 = Some(nb_tx2);
        let mut contender2: Option<std::thread::JoinHandle<()>> = None;
        let rt_c2 = rt_dir.clone();
        let st_c2 = s2_dir.clone();
        let res2 = run_guarded_action_with_hook(&paths, GuardedVerb::ClearHistory, "s2", ExpectedScreen { expected_pid: None, expected_started: Some(0), expected_last_used: Some(5010) }, || {
            let tx = nb_tx2.take().unwrap();
            contender2 = Some(std::thread::spawn(move || {
                let f = std::fs::OpenOptions::new().read(true).write(true).open(rt_c2.join("s2.lifecycle.lock")).unwrap();
                let blocked = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK);
                drop(f);
                tx.send(blocked).unwrap();
                let _guard = acquire_runtime_locks(std::slice::from_ref(&rt_c2), "s2", HANG_GUARD, true).unwrap();
                std::fs::write(st_c2.join("actions.jsonl"), "{\"at\":9999,\"ms\":1,\"kind\":\"start\"}\n").unwrap();
            }));
            assert!(nb_rx2.recv_timeout(HANG_GUARD).unwrap(), "clear must hold NAME.lifecycle.lock across look -> act");
        });
        assert_eq!(res2, Ok(None));
        contender2.unwrap().join().unwrap();
        let dfd2 = open_verified_subdir(&state_root, "s2").unwrap();
        assert!(matches!(probe_last_used_at(&dfd2), LastUsedProbe::Value { last_used: 10_000, .. }));

        // --- 3. Guarded DELETE holds NAME.lifecycle.lock across look -> act ---
        std::fs::create_dir(s2_dir.join("pictures")).unwrap();
        std::fs::write(s2_dir.join("pictures/10000-after.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(s2_dir.join("frames-10000.olof"), b"OLOFRM1\n").unwrap();
        std::fs::create_dir(s2_dir.join("google-chrome")).unwrap();
        std::fs::write(s2_dir.join("google-chrome/Preferences"), b"{}\n").unwrap();
        let (nb_tx3, nb_rx3) = mpsc::channel::<bool>();
        let mut nb_tx3 = Some(nb_tx3);
        let mut contender3: Option<std::thread::JoinHandle<()>> = None;
        let rt_c3 = rt_dir.clone();
        let st_c3 = s2_dir.clone();
        let res3 = run_guarded_action_with_hook(&paths, GuardedVerb::Delete, "s2", ExpectedScreen { expected_pid: None, expected_started: Some(0), expected_last_used: Some(10_000) }, || {
            let tx = nb_tx3.take().unwrap();
            contender3 = Some(std::thread::spawn(move || {
                let f = std::fs::OpenOptions::new().read(true).write(true).open(rt_c3.join("s2.lifecycle.lock")).unwrap();
                let blocked = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK);
                drop(f);
                tx.send(blocked).unwrap();
                let _guard = acquire_runtime_locks(std::slice::from_ref(&rt_c3), "s2", HANG_GUARD, true).unwrap();
                std::fs::create_dir_all(&st_c3).unwrap();
                std::fs::write(st_c3.join("title"), "Reborn\n").unwrap();
            }));
            assert!(nb_rx3.recv_timeout(HANG_GUARD).unwrap(), "delete must hold NAME.lifecycle.lock across look -> act");
        });
        assert_eq!(res3, Ok(None));
        contender3.unwrap().join().unwrap();
        let trashed = trash_root.join("files/s2");
        assert!(trashed.join("google-chrome/Preferences").is_file());
        for path in ["pictures", "frames-10000.olof", "actions.jsonl"] {
            assert!(!trashed.join(path).exists(), "{path} reached Trash");
        }
        assert_eq!(std::fs::read_to_string(s2_dir.join("title")).unwrap().trim(), "Reborn");
    }

    /// Round 3b Findings 2, 3, 9, 11, 14 (hardened for Final Items 1, 8, T1):
    /// - F2: Cross-device (`EXDEV`) Trash move fails with source 100% intact and removes ONLY our `.trashinfo`.
    /// - F3: Concurrent Tracker placement at `Trash/files/<stem>` hits `EEXIST` on `renameat2(RENAME_NOREPLACE)`,
    ///   never deletes Tracker's folder, unlinks only our unmodified `.trashinfo`, and retries at `<stem>.2`.
    /// - F9: Dual runtime dirs (`olo-screens` + `tabula-screens`) lock BOTH in canonical order under ONE shared
    ///   total deadline and remove ONLY the target runtime's `owner.json`.
    /// - F11 / Item 1: Session with `OLO_APP_SERVER_SETTINGS` in `rt_old` referenced from `rt_new/mig.json`
    ///   returns `RunningProbe::Unverifiable` (fail closed, NEVER aliases `s_mig` and NEVER classifies as stopped!).
    /// - F14 / Item 8 / T1: Swapping `state/NAME` at the EXACT rename boundary (`before_stage`) detects the
    ///   staged inode mismatch and restores the replacement via `RENAME_NOREPLACE` (retaining both if occupied!).
    #[test]
    fn round3b_f2_f3_f9_f11_f14_trash_exdev_tracker_race_dual_rt_and_dir_swap() {
        let (_scratch, base) = crate::scratch::new("dual");
        let rt_new = base.join("run/olo-screens");
        let rt_old = base.join("run/tabula-screens");
        let state_root = base.join("state/olo/screens");
        let trash_root = base.join("data/Trash");
        std::fs::create_dir_all(&rt_new).unwrap();
        std::fs::create_dir_all(&rt_old).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&trash_root).unwrap();

        // --- F2: EXDEV preserves source 100% and leaves no orphan .trashinfo ---
        let exdev_dir = state_root.join("exdev_s");
        std::fs::create_dir_all(&exdev_dir).unwrap();
        std::fs::write(exdev_dir.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        std::fs::write(exdev_dir.join("important.dat"), b"keep-me").unwrap();
        let rfd = open_verified_owned_dir(&state_root, false).unwrap();
        let dev_ino = stat_at_nofollow(&rfd, "exdev_s").unwrap();
        let err = trash_screen_pinned_with_hooks(&state_root, &rfd, dev_ino, &trash_root, "exdev_s", || {}, |_| Some(io::Error::from_raw_os_error(libc::EXDEV)));
        assert!(err.is_err(), "F2: EXDEV must return error");
        assert_eq!(std::fs::read(exdev_dir.join("important.dat")).unwrap(), b"keep-me", "F2: source must remain intact");
        assert!(!trash_root.join("info/exdev_s.trashinfo").exists(), "F2: our .trashinfo must be cleaned up");

        // --- F3: Tracker places a non-empty folder at `Trash/files/race_s` right before `renameat2`! ---
        let race_dir = state_root.join("race_s");
        std::fs::create_dir_all(&race_dir).unwrap();
        std::fs::write(race_dir.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        std::fs::write(race_dir.join("ours.txt"), b"screen-data").unwrap();
        let race_id = stat_at_nofollow(&rfd, "race_s").unwrap();
        let tracker_dir = trash_root.join("files/race_s");
        let mut injected = false;
        trash_screen_pinned_with_hooks(
            &state_root,
            &rfd,
            race_id,
            &trash_root,
            "race_s",
            || {},
            |stem| {
                if stem == "race_s" && !injected {
                    injected = true;
                    std::fs::create_dir_all(&tracker_dir).unwrap();
                    std::fs::write(tracker_dir.join("tracker_precious.txt"), b"do-not-delete").unwrap();
                }
                None
            },
        )
        .expect("F3: renameat2(RENAME_NOREPLACE) must retry at race_s.2");
        assert_eq!(std::fs::read(tracker_dir.join("tracker_precious.txt")).unwrap(), b"do-not-delete", "F3: Tracker's folder must NEVER be deleted!");
        assert!(!trash_root.join("info/race_s.trashinfo").exists(), "F3: orphaned slot-1 trashinfo must be unlinked");
        assert_eq!(std::fs::read(trash_root.join("files/race_s.2/ours.txt")).unwrap(), b"screen-data", "F3: our screen must land in race_s.2");
        assert!(trash_root.join("info/race_s.2.trashinfo").is_file());

        // --- F9 & F11 / Item 1: Dual runtime lock ordering + runtime-bound session identity ---
        let mut s_mig = StandIn(Command::new("/bin/sleep")
            .arg0("olo-session")
            .arg("300")
            .env_clear()
            .env("OLO_SCREEN", "mig")
            .env("OLO_APP_SERVER_SETTINGS", rt_old.join("mig-settings.json"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap());
        past_exec(&mut s_mig.0, "mig");
        // Item 1 / F11: Putting `s_mig`'s PID into `rt_new/mig.json` (WRONG runtime dir!) MUST fail closed
        // with `RunningProbe::Unverifiable` (NEVER aliasing `s_mig` as `Running` AND NEVER classifying as `Stopped`!).
        let desc = json!({
            "name": "mig", "wayland_display": "w-mig", "olo_socket": rt_old.join("mig.sock"),
            "pid": s_mig.pid(), "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 7000
        });
        std::fs::write(rt_new.join("mig.json"), serde_json::to_vec(&desc).unwrap()).unwrap();
        let locked_new_only = acquire_runtime_locks(std::slice::from_ref(&rt_new), "mig", Duration::from_secs(2), false).unwrap();
        assert!(
            matches!(probe_running_in_locked_rts(&locked_new_only, "mig"), RunningProbe::Unverifiable(_)),
            "Item 1 / F11: wrong-runtime descriptor for live session must fail closed as Unverifiable"
        );
        drop(locked_new_only);
        std::fs::remove_file(rt_new.join("mig.json")).unwrap();

        // F9: Put descriptor in `rt_old` while BOTH `rt_new` and `rt_old` exist + owner markers in both.
        std::fs::write(rt_old.join("mig.json"), serde_json::to_vec(&desc).unwrap()).unwrap();
        std::fs::write(rt_old.join("mig.owner.json"), b"{}").unwrap();
        std::fs::write(rt_new.join("mig.owner.json"), b"{}").unwrap();
        // Hold `rt_old/mig.lifecycle.lock` -> dual-runtime guarded stop MUST time out busy within ONE shared deadline.
        let old_lock_f = std::fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(rt_old.join("mig.lifecycle.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(old_lock_f.as_raw_fd(), libc::LOCK_EX) }, 0);
        let dual_rts = vec![rt_new.clone(), rt_old.clone()];
        let t_lock = Instant::now();
        let busy = acquire_runtime_locks(&dual_rts, "mig", Duration::from_millis(80), true);
        assert!(matches!(busy, Err(GuardedError::Other(ref m)) if m.contains("busy")), "F9: must contend on tabula-screens lock too");
        assert!(t_lock.elapsed() < Duration::from_millis(500), "Item 6: dual runtime lock must share one deadline");
        drop(old_lock_f);
        // Now stop `mig`: removes `rt_old/mig.owner.json`, leaves `rt_new/mig.owner.json` untouched!
        let paths_dual = GuardedPaths { rt_dirs: &dual_rts, state_root: &state_root, trash_root: &trash_root };
        run_guarded_action_with_hook(&paths_dual, GuardedVerb::Stop, "mig", ExpectedScreen { expected_pid: None, expected_started: Some(7000), expected_last_used: None }, || {}).unwrap();
        let _ = test_child::wait(&mut s_mig.0, Instant::now() + HANG_GUARD);
        assert!(!rt_old.join("mig.owner.json").exists(), "F9: target runtime owner must be removed");
        assert!(rt_new.join("mig.owner.json").exists(), "F9: other runtime's owner.json must NOT be touched");

        // --- F14 / Item 8 / T1: Swapped screen directory at the EXACT rename boundary ---
        // (A) Clear operates ONLY on originally pinned `dir_fd`, leaving swapped replacement untouched!
        let swap_a = state_root.join("swap_clr");
        let swap_aside = base.join("swap_clr_old");
        std::fs::create_dir_all(&swap_a).unwrap();
        std::fs::write(swap_a.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        std::fs::write(swap_a.join("actions.jsonl"), "{\"at\":4000,\"ms\":10,\"kind\":\"click\"}\n").unwrap();
        let paths_single = GuardedPaths { rt_dirs: std::slice::from_ref(&rt_new), state_root: &state_root, trash_root: &trash_root };
        run_guarded_action_with_hook(&paths_single, GuardedVerb::ClearHistory, "swap_clr", ExpectedScreen { expected_pid: None, expected_started: Some(0), expected_last_used: Some(4010) }, || {
            std::fs::rename(&swap_a, &swap_aside).unwrap();
            std::fs::create_dir_all(&swap_a).unwrap();
            std::fs::write(swap_a.join("actions.jsonl"), "{\"at\":99999,\"ms\":1,\"kind\":\"click\"}\n").unwrap();
        })
        .unwrap();
        assert!(!swap_aside.join("actions.jsonl").exists(), "F14: originally pinned dir should be cleared");
        assert!(swap_a.join("actions.jsonl").exists(), "F14: swapped replacement dir's actions.jsonl must NOT be cleared!");

        // (B) Delete staging rename: swap `state/swap_del` RIGHT AT `before_stage` (the rename boundary!),
        // verifying staged inode mismatch restores replacement B intact without trashing B!
        let swap_d = state_root.join("swap_del");
        let swap_d_old = base.join("swap_del_old");
        std::fs::create_dir_all(&swap_d).unwrap();
        std::fs::write(swap_d.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        let orig_id = stat_at_nofollow(&rfd, "swap_del").unwrap();
        let del_res = trash_screen_pinned_with_hooks(
            &state_root,
            &rfd,
            orig_id,
            &trash_root,
            "swap_del",
            || {
                std::fs::rename(&swap_d, &swap_d_old).unwrap();
                std::fs::create_dir_all(&swap_d).unwrap();
                std::fs::write(swap_d.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
                std::fs::write(swap_d.join("precious.txt"), b"replacement").unwrap();
            },
            |_| None,
        );
        assert!(matches!(del_res, Err(GuardedError::Stale(_))), "Item 8 / T1: rename-boundary swap must fail Delete with Stale, got {del_res:?}");
        assert_eq!(std::fs::read(swap_d.join("precious.txt")).unwrap(), b"replacement", "Item 8 / T1: replacement directory must be restored intact!");
        assert!(!trash_root.join("files/swap_del").exists(), "Item 8 / T1: replacement directory must NOT appear in Trash!");

        // (C) Delete EXDEV rollback when `name` is ALREADY occupied by a new dir C:
        //     `RENAME_NOREPLACE` restore MUST retain BOTH C at `name` AND our original dir at `.delete-stage-*`!
        let occ_d = state_root.join("occ_del");
        std::fs::create_dir_all(&occ_d).unwrap();
        std::fs::write(occ_d.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        std::fs::write(occ_d.join("orig.txt"), b"original-data").unwrap();
        let occ_id = stat_at_nofollow(&rfd, "occ_del").unwrap();
        let occ_res = trash_screen_pinned_with_hooks(
            &state_root,
            &rfd,
            occ_id,
            &trash_root,
            "occ_del",
            || {},
            |_| {
                std::fs::create_dir_all(&occ_d).unwrap();
                std::fs::write(occ_d.join("new_c.txt"), b"occupant-c").unwrap();
                Some(io::Error::from_raw_os_error(libc::EXDEV))
            },
        );
        assert!(occ_res.is_err(), "Item 8 / T1: EXDEV must return error");
        assert_eq!(std::fs::read(occ_d.join("new_c.txt")).unwrap(), b"occupant-c", "Item 8 / T1: occupant C must remain intact!");
        let kept_stage = std::fs::read_dir(&state_root)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with(".delete-stage-occ_del-"))
            .expect("Item 8 / T1: original staged dir must be retained when name is occupied!");
        assert_eq!(std::fs::read(kept_stage.path().join("orig.txt")).unwrap(), b"original-data");
    }

    #[test]
    fn safety_remote_home_sends_exact_bytes_to_v4_proxies() {
        use std::os::unix::{ffi::OsStrExt as _, net::UnixListener};

        let scratch = tempfile::tempdir().unwrap();
        let parent = std::fs::File::open(scratch.path()).unwrap();
        // The directory fd keeps the socket address short under a long TMPDIR.
        let runtime = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(std::ffi::OsStr::from_bytes(b"runtime \r\n\xff"));
        std::fs::create_dir(&runtime).unwrap();
        let socket = runtime.join(format!("olo-wlproxy-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let screen = RuntimeScreen {
            name: "qa".into(),
            wayland_display: "test".into(),
            olo_socket: runtime.join("unused"),
            pid: 1,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: Some(1),
            start_ticks: None,
            launch_token: None,
        };
        std::thread::scope(|scope| {
            let deadline = Instant::now() + Duration::from_secs(4);
            scope.spawn({
                let runtime = &runtime;
                let screen = &screen;
                move || send_home_best_effort_until(runtime, screen, deadline)
            });
            let accept = || loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                    Err(error) => panic!("proxy request did not arrive: {error}"),
                }
            };
            let probe = accept();
            assert_eq!(read_line_unix_deadline(&probe, 1024, deadline).unwrap(), "version\n");
            write_all_unix_deadline(&probe, b"ok 4\n", deadline).unwrap();
            let command = accept();
            let reply = read_line_unix_deadline(&command, 1024, deadline).unwrap();
            let field = reply.strip_prefix("home-v4 p").and_then(|line| line.strip_suffix('\n')).unwrap();
            let decoded: Vec<_> = (0..field.len()).step_by(2).map(|i| u8::from_str_radix(&field[i..i + 2], 16).unwrap()).collect();
            assert_eq!(decoded, runtime.join("olo-test-proxied").as_os_str().as_bytes());
            write_all_unix_deadline(&command, b"ok\n", deadline).unwrap();
        });
    }

    /// Final Items 5, 6, 7, 8 & 10 unit suite:
    /// - Item 5: control lock retained across mutation; Clear staging rolls back ALL frames and exits Stale (75)
    ///   when an external writer appends to `actions.jsonl` before Clear commits.
    /// - Item 6: `send_home_best_effort_until` respects ONE absolute deadline on a slow/unterminated socket;
    ///   `library_dirs_from` ignores a FIFO `.conf` file without hanging.
    /// - Item 7: `stop_screen_in_process` writes `"stop"` into the originally pinned state dir fd even if
    ///   `state_root/NAME` was swapped aside during shutdown.
    /// - Item 8: `open_or_create_private_dir_fd` enforces `(mode & 0o077) == 0` (tightens `0755` to `0700`)
    ///   and rejects a group-writable ancestor (`0775`).
    /// - Item 10: shared action decoder accepts legacy headers and rejects invalid JSON.
    #[test]
    fn final_item8_item10_private_mode_077_and_schema_scanner() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixListener;

        let (_scratch, base) = crate::scratch::new("private");
        std::fs::create_dir_all(&base).unwrap();

        // 1. Item 8 + agy-r1 F1: pre-existing 0755 fallback dir tightened to 0700;
        //    world-writable `0777` ancestor and non-UPG shared-group `0775` rejected.
        let fb = base.join("preexisting-0755");
        std::fs::create_dir_all(&fb).unwrap();
        std::fs::set_permissions(&fb, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _fd = open_or_create_private_dir_fd(&fb).unwrap();
        let mode = std::fs::symlink_metadata(&fb).unwrap().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "Item 8: pre-existing 0755 fallback dir was not tightened to 0700 (mode={mode:#o})!");

        let ww_anc = base.join("ww-anc");
        let ww_child = ww_anc.join("rt");
        std::fs::create_dir_all(&ww_anc).unwrap();
        std::fs::set_permissions(&ww_anc, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(open_or_create_private_dir_fd(&ww_child).is_err(), "Item 8: world-writable ancestor must be rejected");
        std::fs::set_permissions(&ww_anc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let uid = unsafe { libc::geteuid() };
        if uid != 0 {
            assert!(!uid_owned_dir_mode_safe(uid, uid, 0, 0o775, false), "agy-r1 F1: shared root-group 0775 outside 0700 ancestor must be rejected");
        }

        // 2. The shared decoder accepts escaped keys, JSON whitespace, and legacy records.
        use olo_screen_codec::history_files::{ActionTimestamp, action_timestamp_end};
        assert_eq!(action_timestamp_end(br#"{"\u0061t":200,"\u006ds":5,"\u006bind":"click"}"#), ActionTimestamp::ActionEnd(205));
        assert_eq!(action_timestamp_end(br#"{"at":100,"ms":10,"kind":"type","args":["hi \uD83D\uDE00"],"result":{"ok":true},"error":null}"#), ActionTimestamp::ActionEnd(110));
        assert_eq!(action_timestamp_end(br#"{"at":0,"ms":0,"kind":"oversized","args":[]}"#), ActionTimestamp::Placeholder);
        assert_eq!(action_timestamp_end(b"   \t\r\n"), ActionTimestamp::Empty);
        assert_eq!(action_timestamp_end(br#"{"at":100,"kind":"click"}"#), ActionTimestamp::ActionEnd(100));
        for header_only in [&br#"{"at":100,"ms":0}"#[..], &br#"{"at":100,"ms":0,"kind":"click","args":[123]}"#[..], &br#"{"at":100,"ms":0,"kind":"click","error":42}"#[..]] {
            assert_eq!(action_timestamp_end(header_only), ActionTimestamp::HeaderEnd(100));
        }
        for invalid in [
            &br#"{"at":100,"ms":0,"kind":}"#[..],
            &br#"{"at":100,"ms":0,"kind":"click",}"#[..],
            &br#"{"at":-1,"ms":0,"kind":"click"}"#[..],
            &br#"{"at":100.5,"ms":0,"kind":"click"}"#[..],
            &br#"{"at":100,"at":200,"ms":0,"kind":"click"}"#[..],
            &br#"{"at":100,"ms":0,"kind":"click"} junk"#[..],
            &br#"{"at":100,"ms":0,"kind":"\uD800"}"#[..],
        ] {
            assert_eq!(action_timestamp_end(invalid), ActionTimestamp::Invalid, "invalid row {:?}", String::from_utf8_lossy(invalid));
        }

        // 3. Item 5: Clear staging rolls back ALL frames and returns Stale (75) if actions.jsonl changes before commit!
        let state_root = base.join("state/olo/screens");
        let cdir = state_root.join("clr_race");
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::write(cdir.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        std::fs::write(cdir.join("actions.jsonl"), "{\"at\":5000,\"ms\":10,\"kind\":\"click\"}\n").unwrap();
        std::fs::write(cdir.join("frames-0000000000000001.olof"), b"FRAME1").unwrap();
        std::fs::write(cdir.join("frames-0000000000000002.olof"), b"FRAME2").unwrap();
        std::fs::create_dir(cdir.join("pictures")).unwrap();
        std::fs::write(cdir.join("pictures/12-after.png"), b"PICTURE").unwrap();
        let dfd = open_verified_subdir(&state_root, "clr_race").unwrap();
        let LastUsedProbe::Value { meta: snap, .. } = probe_last_used_at(&dfd) else { panic!("expected Value") };
        let cdir_hook = cdir.clone();
        let res_clr = clear_history_pinned_with_hook(
            &dfd,
            "clr_race",
            Some(Some(snap)),
            || {
                let mut f = std::fs::OpenOptions::new().append(true).open(cdir_hook.join("actions.jsonl")).unwrap();
                writeln!(f, "{{\"at\":6000,\"ms\":10,\"kind\":\"click\"}}").unwrap();
            },
            || Ok(()),
        );
        assert!(matches!(res_clr, Err(GuardedError::Stale(_))), "Item 5: concurrent append during Clear must return Stale, got {res_clr:?}");
        assert_eq!(std::fs::read(cdir.join("frames-0000000000000001.olof")).unwrap(), b"FRAME1", "Item 5: frame 1 must be rolled back!");
        assert_eq!(std::fs::read(cdir.join("frames-0000000000000002.olof")).unwrap(), b"FRAME2", "Item 5: frame 2 must be rolled back!");
        assert_eq!(std::fs::read(cdir.join("pictures/12-after.png")).unwrap(), b"PICTURE", "Clear must restore pictures when the activity stamp changes");
        assert!(cdir.join("actions.jsonl").exists(), "Item 5: actions.jsonl must survive rollback!");

        // 4. Item 5 & 7: Control lock is RETAINED across Stop (`after_check` proves EWOULDBLOCK on control.lock!),
        //    and swapping `state/pin_stop` aside during `after_check` still writes `"stop"` into the pinned original dir!
        let rt_dir = base.join("run/olo-screens");
        let trash_root = base.join("data/Trash");
        std::fs::create_dir_all(&rt_dir).unwrap();
        std::fs::create_dir_all(&trash_root).unwrap();
        let pdir = state_root.join("pin_stop");
        let pdir_aside = base.join("pin_stop_aside");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("screen.json"), r#"{"width":800,"height":600,"scale":1.0,"sound":false}"#).unwrap();
        std::fs::write(pdir.join("actions.jsonl"), r#"{"at":3000,"ms":5,"kind":"click"}"#).unwrap();
        let mut s_pin = StandIn::start(Path::new("/bin/sleep"), "pin_stop");
        std::fs::write(
            rt_dir.join("pin_stop.json"),
            serde_json::to_vec(&json!({
                "name": "pin_stop", "wayland_display": "w-pin", "olo_socket": base.join("run/pin.sock"),
                "pid": s_pin.pid(), "width": 800, "height": 600, "scale": 1.0, "sound": false, "started": 7777
            }))
            .unwrap(),
        )
        .unwrap();
        let paths_p = GuardedPaths { rt_dirs: std::slice::from_ref(&rt_dir), state_root: &state_root, trash_root: &trash_root };
        let rt_chk = rt_dir.clone();
        let pdir_c = pdir.clone();
        let pdir_aside_c = pdir_aside.clone();
        let mut ctl_was_locked = false;
        let stop_res =
            run_guarded_action_with_hook(&paths_p, GuardedVerb::Stop, "pin_stop", ExpectedScreen { expected_pid: None, expected_started: Some(7777), expected_last_used: Some(3005) }, || {
                // Item 5: control lock MUST STILL be held here (before send_home & Stop)!
                let cf = std::fs::OpenOptions::new().read(true).write(true).open(rt_chk.join("pin_stop.control.lock")).unwrap();
                let rc = unsafe { libc::flock(cf.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                ctl_was_locked = rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK);
                // Item 7: move original folder aside and put a replacement directory at `state/pin_stop`!
                std::fs::rename(&pdir_c, &pdir_aside_c).unwrap();
                std::fs::create_dir_all(&pdir_c).unwrap();
                std::fs::write(pdir_c.join("actions.jsonl"), "{\"at\":99999,\"ms\":1,\"kind\":\"start\"}\n").unwrap();
            });
        let _ = test_child::wait(&mut s_pin.0, Instant::now() + HANG_GUARD);
        assert_eq!(stop_res, Ok(None));
        assert!(ctl_was_locked, "Item 5: control.lock must remain held through mutation!");
        let orig_log = std::fs::read_to_string(pdir_aside.join("actions.jsonl")).unwrap();
        assert_eq!(orig_log.lines().count(), 2, "Item 7: stop row must land in originally pinned dir with leading newline: {orig_log:?}");
        assert_eq!(std::fs::read_to_string(pdir.join("actions.jsonl")).unwrap().lines().count(), 1, "Item 7: replacement dir must NOT receive stop row!");

        // 5. Item 6: `send_home_best_effort_until` bounds an unterminated trickling reply to ONE absolute deadline.
        let trickle_sock = base.join("run/trickle.sock");
        let trickle_listener = UnixListener::bind(&trickle_sock).unwrap();
        let trickle_stop = std::sync::Arc::new(AtomicBool::new(false));
        let trickle_stop_c = trickle_stop.clone();
        let t_trickle = std::thread::spawn(move || {
            if let Ok((mut s, _)) = trickle_listener.accept() {
                let mut req = [0u8; 64];
                let _ = s.read(&mut req);
                while !trickle_stop_c.load(Ordering::Relaxed) {
                    if s.write_all(b"x").is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });
        let fake_screen = RuntimeScreen {
            name: "trickle".into(),
            wayland_display: "w-trickle".into(),
            olo_socket: trickle_sock,
            pid: 1,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: Some(1),
            start_ticks: None,
            launch_token: None,
        };
        let t0 = Instant::now();
        send_home_best_effort_until(&base.join("run"), &fake_screen, Instant::now() + Duration::from_millis(200));
        assert!(t0.elapsed() < Duration::from_secs(1), "Item 6: send_home overran its single deadline on trickle socket: {:?}", t0.elapsed());
        trickle_stop.store(true, Ordering::Relaxed);
        let _ = t_trickle.join();

        // 6. Item 10 (F23): `library_dirs_from` must NOT block on a FIFO `.conf` inside `ld.so.conf.d`!
        let conf_d = base.join("ld.so.conf.d");
        std::fs::create_dir_all(&conf_d).unwrap();
        let fifo_conf = conf_d.join("evil.conf");
        let cfifo = std::ffi::CString::new(fifo_conf.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
        let t_ld = Instant::now();
        let _dirs = library_dirs_from(&base.join("ld.so.conf"), &conf_d);
        assert!(t_ld.elapsed() < Duration::from_secs(1), "Item 10: library_dirs_from blocked on FIFO .conf!");
    }

    /// Round 1 agy-review Finding 1 + Round 2 confirming Finding 3: UPG `0775`
    /// user-owned directories outside a `0700` ancestor are accepted iff the
    /// directory's actual group is a single-user UPG for `uid`, `0775` inside a
    /// `0700` uid-owned ancestor is accepted unconditionally on all accounts
    /// (with private leaves still tightened to `0700`), and `0777` world-writable
    /// or non-UPG shared-group-writable dirs outside `0700` are rejected.
    #[test]
    fn agy_r1_f1_upg_0775_allowed_world_and_shared_group_rejected() {
        use std::os::unix::fs::PermissionsExt as _;

        let scratch = tempfile::Builder::new().prefix("olo-screens-group-").tempdir_in("/var/tmp").unwrap();
        let base = scratch.path();
        std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o755)).unwrap();

        let uid = unsafe { libc::geteuid() };

        // Standard Linux UPG (`umask 0002`): `0775` user-owned dir outside any
        // `0700` ancestor is accepted iff its actual group is a single-user UPG.
        let upg = base.join("upg-0775");
        std::fs::create_dir_all(&upg).unwrap();
        std::fs::set_permissions(&upg, std::fs::Permissions::from_mode(0o775)).unwrap();
        let upg_gid = std::fs::symlink_metadata(&upg).unwrap().gid();
        let is_upg = is_private_user_group(uid, upg_gid);

        assert_eq!(open_verified_owned_dir(&upg, false).is_ok(), is_upg, "agy-r1 F1: 0775 dir outside 0700 ancestor acceptance must match is_private_user_group(uid={uid}, gid={upg_gid})={is_upg}");
        let leaf = upg.join("private-leaf");
        assert_eq!(open_or_create_private_dir_fd(&leaf).is_ok(), is_upg, "agy-r1 F1: 0775 ancestor acceptance in open_or_create_private_dir_fd must match is_upg={is_upg}");
        if is_upg {
            let leaf_mode = std::fs::symlink_metadata(&leaf).unwrap().mode() & 0o777;
            assert_eq!(leaf_mode & 0o077, 0, "agy-r1 F1: private leaf must still be tightened to 0700 (got {leaf_mode:#o})");
        }

        // Unconditionally test `0700` private-ancestor enclosure (e.g. `$XDG_RUNTIME_DIR`):
        // a `0775` child inside a `0700` uid-owned ancestor MUST be accepted on both
        // UPG and non-UPG accounts, while private leaves inside it are tightened to `0700`.
        let priv_parent = base.join("priv-0700");
        let enclosed_default = priv_parent.join("inner-0775");
        std::fs::create_dir_all(&enclosed_default).unwrap();
        std::fs::set_permissions(&priv_parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&enclosed_default, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(open_verified_owned_dir(&enclosed_default, false).is_ok(), "agy-r1 F1: 0775 inside 0700 uid-owned ancestor must be accepted unconditionally");
        let enclosed_leaf = enclosed_default.join("views");
        assert!(open_or_create_private_dir_fd(&enclosed_leaf).is_ok(), "agy-r1 F1: leaf inside 0700 -> 0775 must be accepted unconditionally");
        let enclosed_leaf_mode = std::fs::symlink_metadata(&enclosed_leaf).unwrap().mode() & 0o777;
        assert_eq!(enclosed_leaf_mode & 0o077, 0, "agy-r1 F1: private leaf inside 0700 -> 0775 must still be tightened to 0700 (got {enclosed_leaf_mode:#o})");

        // World-writable (`0777`) directory and ancestor MUST be rejected!
        let world = base.join("world-0777");
        std::fs::create_dir_all(&world).unwrap();
        std::fs::set_permissions(&world, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(open_verified_owned_dir(&world, false).is_err(), "agy-r1 F1: 0777 dir must be rejected");
        assert!(open_or_create_private_dir_fd(&world.join("child")).is_err(), "agy-r1 F1: 0777 ancestor must be rejected");

        // A user namespace can report supplementary groups whose IDs are
        // unmapped there. Check the shared group policy without chown.
        let shared_gid = libc::gid_t::MAX;
        assert!(!uid_owned_dir_mode_safe(uid, uid, shared_gid, 0o775, false));
        assert!(uid_owned_dir_mode_safe(uid, uid, shared_gid, 0o775, true));
    }

    /// Round 1 agy-review Finding 2 + Round 2 confirming Finding 1:
    /// The shared action decoder must scan strings with a trailing UTF-8
    /// character OR repeated multi-byte UTF-8 characters in strictly linear O(N) time.
    #[test]
    fn agy_r1_f2_non_ascii_string_scan_is_linear() {
        let cases: [(&str, Vec<u8>); 3] = [
            ("192 KiB ASCII + trailing UTF-8", {
                let mut v = Vec::with_capacity(200 * 1024);
                v.extend_from_slice(b"{\"args\":[\"");
                v.resize(v.len() + 192 * 1024, b'a');
                v.extend_from_slice("→end\"],\"at\":12345,\"ms\":5,\"kind\":\"type\"}\n".as_bytes());
                v
            }),
            ("repeated ASCII+UTF-8 (a→ * 48 Ki)", {
                let body = "a→".repeat(48 * 1024);
                format!("{{\"args\":[\"{body}\"],\"at\":12345,\"ms\":5,\"kind\":\"type\"}}\n").into_bytes()
            }),
            ("repeated multi-byte UTF-8 (→ * 64 Ki)", {
                let body = "→".repeat(64 * 1024);
                format!("{{\"args\":[\"{body}\"],\"at\":12345,\"ms\":5,\"kind\":\"type\"}}\n").into_bytes()
            }),
        ];

        for (label, line) in cases {
            let t0 = Instant::now();
            let got = olo_screen_codec::history_files::action_timestamp_end(&line);
            let elapsed = t0.elapsed();
            assert_eq!(got, olo_screen_codec::history_files::ActionTimestamp::ActionEnd(12350), "agy-r1/r2 F1: UTF-8 record ({label}) must parse validly");
            assert!(elapsed < Duration::from_millis(200), "agy-r1/r2 F1: quadratic non-ASCII string scan ({label}) took {elapsed:?} for {} bytes!", line.len());
        }
    }

    /// Round 1 agy-review Finding 3: `probe_last_used_from_file_budgeted` must
    /// reach an 80 KiB final record inside a 512 KiB budget without wasting the
    /// remaining budget after the 8 KiB & 64 KiB windows.
    #[test]
    fn agy_r1_f3_budgeted_tail_probe_reaches_large_record_within_512k_budget() {
        let (_scratch, base) = crate::scratch::new("probe");
        std::fs::create_dir_all(&base).unwrap();
        let act = base.join("actions.jsonl");
        {
            let mut f = std::fs::File::create(&act).unwrap();
            let filler = "{\"at\":1000,\"ms\":1,\"kind\":\"click\",\"args\":[\"padding-0123456789abcdef\"]}\n".repeat(16 * 1024);
            f.write_all(filler.as_bytes()).unwrap(); // > 1 MiB
            let big_arg = "x".repeat(80 * 1024);
            writeln!(f, "{{\"at\":88888,\"ms\":12,\"kind\":\"type\",\"args\":[\"{big_arg}\"]}}").unwrap();
        }
        let f = std::fs::File::open(&act).unwrap();
        let len = f.metadata().unwrap().len();
        let mut budget = 512 * 1024u64;
        let mut read_bytes = 0u64;
        let res = probe_last_used_from_file_budgeted(&f, len, &mut budget, &mut read_bytes);
        assert_eq!(res, BudgetedTailProbe::Value(88900), "agy-r1 F3: 80 KiB tail record must succeed within 512 KiB budget");
        assert!(read_bytes <= 512 * 1024, "agy-r1 F3: exceeded 512 KiB budget (read {read_bytes})");
    }

    #[test]
    fn action_log_rex_probes_and_clear_reject_malformed_placeholders() {
        use olo_screen_codec::history_files;
        use std::os::fd::AsFd as _;
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("state");
        let rt = folder.path().join("rt");
        let trash = folder.path().join("trash");
        std::fs::create_dir_all(&rt).unwrap();
        let paths = GuardedPaths { rt_dirs: std::slice::from_ref(&rt), state_root: &root, trash_root: &trash };
        let mut results = Vec::new();
        for (name, tail) in [
            ("high", "{\"at\":150,\"ms\":0,\"kind\":\"oversized\",\"actor\":false}\n"),
            ("zero", "{\"at\":0,\"ms\":0,\"kind\":\"oversized\",\"actor\":false}\n"),
            ("masked", "not-json\n{\"at\":0,\"ms\":0,\"kind\":\"oversized\",\"args\":[]}\n"),
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            let path = root.join(name).join("actions.jsonl");
            std::fs::write(&path, format!("{{\"at\":148,\"ms\":0,\"kind\":\"click\"}}\n{tail}")).unwrap();
            let dir = open_verified_subdir(&root, name).unwrap();
            let probe = probe_last_used_at(&dir);
            let unreadable = matches!(probe, LastUsedProbe::Unreadable(_));
            let confirmed = match probe {
                LastUsedProbe::Value { last_used, .. } => last_used,
                _ => 148,
            };
            let file = std::fs::File::open(&path).unwrap();
            let len = file.metadata().unwrap().len();
            let mut budget = 64 * 1024;
            let mut read = 0;
            let budgeted = matches!(probe_last_used_from_file_budgeted(&file, len, &mut budget, &mut read), BudgetedTailProbe::Unreadable(_));
            {
                let _lock = history_files::lock_actions(dir.as_fd(), true).unwrap();
                history_files::append_action_locked(dir.as_fd(), r#"{"at":147,"ms":1,"kind":"click"}"#).unwrap();
            }
            let receipt = history_files::queue_action(root.clone(), name.into(), r#"{"at":149,"ms":0,"kind":"passkey"}"#.into()).unwrap();
            receipt.recv_timeout(Duration::from_secs(6)).unwrap().unwrap();
            let before = std::fs::read(&path).unwrap();
            let refused = matches!(
                run_guarded_action_with_hook(&paths, GuardedVerb::ClearHistory, name, ExpectedScreen { expected_pid: None, expected_started: Some(0), expected_last_used: Some(confirmed) }, || {}),
                Err(GuardedError::Stale(_))
            );
            results.push((name, unreadable, budgeted, refused, std::fs::read(&path).ok() == Some(before)));
        }
        assert_eq!(results, [("high", true, true, true, true), ("zero", true, true, true, true), ("masked", true, true, true, true)]);
    }

    #[test]
    fn action_log_rex_probes_accept_the_shared_legacy_shapes() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("qa")).unwrap();
        let dir = open_verified_subdir(folder.path(), "qa").unwrap();
        let path = folder.path().join("qa/actions.jsonl");
        let mut results = Vec::new();
        for row in [r#"{"at":150,"kind":"fill","actor":"dana","outcome":"dispatched"}"#, r#"{"at":148,"ms":2}"#] {
            std::fs::write(&path, row).unwrap();
            let direct = matches!(probe_last_used_at(&dir), LastUsedProbe::Value { last_used: 150, .. });
            let file = std::fs::File::open(&path).unwrap();
            let len = file.metadata().unwrap().len();
            let mut budget = 65536;
            let mut read = 0;
            let budgeted = probe_last_used_from_file_budgeted(&file, len, &mut budget, &mut read) == BudgetedTailProbe::Value(150);
            results.push((direct, budgeted));
        }
        assert_eq!(results, [(true, true); 2]);
    }

    #[test]
    fn a_confirmation_of_empty_history_cannot_erase_a_legacy_action_at_zero() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("state");
        let rt = folder.path().join("rt");
        let trash = folder.path().join("trash");
        std::fs::create_dir(&rt).unwrap();
        let paths = GuardedPaths { rt_dirs: std::slice::from_ref(&rt), state_root: &root, trash_root: &trash };
        std::fs::create_dir_all(root.join("qa")).unwrap();
        let path = root.join("qa/actions.jsonl");
        let row = b"{\"at\":0,\"kind\":\"click\"}\n";
        std::fs::write(&path, row).unwrap();
        let clear = |at| run_guarded_action_with_hook(&paths, GuardedVerb::ClearHistory, "qa", ExpectedScreen { expected_pid: None, expected_started: Some(0), expected_last_used: Some(at) }, || {});
        assert!(matches!(clear(0), Err(GuardedError::Stale(_))));
        assert_eq!(std::fs::read(&path).unwrap(), row);
        let dir = open_verified_subdir(&root, "qa").unwrap();
        let LastUsedProbe::Value { last_used, .. } = probe_last_used_at(&dir) else { panic!("expected checked activity") };
        assert!(clear(last_used).is_ok());
        assert!(!path.exists());
    }

    #[test]
    fn action_log_rex_clear_accepts_the_unchanged_unterminated_tail() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("state");
        let rt = folder.path().join("rt");
        let trash = folder.path().join("trash");
        std::fs::create_dir_all(&rt).unwrap();
        let paths = GuardedPaths { rt_dirs: std::slice::from_ref(&rt), state_root: &root, trash_root: &trash };
        std::fs::create_dir_all(root.join("qa")).unwrap();
        let path = root.join("qa/actions.jsonl");
        std::fs::write(&path, b"{\"at\":148,\"kind\":\"click\"}\n{\"at\":150,\"kind\":\"click\"}").unwrap();
        let dir = open_verified_subdir(&root, "qa").unwrap();
        let LastUsedProbe::Value { last_used, .. } = probe_last_used_at(&dir) else { panic!("expected checked activity") };
        assert_eq!(last_used, 150);
        assert!(
            run_guarded_action_with_hook(&paths, GuardedVerb::ClearHistory, "qa", ExpectedScreen { expected_pid: None, expected_started: Some(0), expected_last_used: Some(last_used) }, || {}).is_ok()
        );
        assert!(!path.exists());
    }

    /// Round 1 agy-review Finding 4: A valid oversized placeholder must NOT
    /// be misclassified as `Unreadable` or abort window expansion in either
    /// `probe_last_used_at` or `probe_last_used_from_file_budgeted`.
    #[test]
    fn agy_r1_f4_oversized_placeholder_absent_and_expands_window() {
        let (_scratch, base) = crate::scratch::new("oversize");
        let sdir = base.join("s_over");
        std::fs::create_dir_all(&sdir).unwrap();
        let act = sdir.join("actions.jsonl");

        // Case 1: Only `OversizedPlaceholder` -> Absent (NOT Unreadable!).
        std::fs::write(&act, "{\"at\":0,\"ms\":0,\"kind\":\"oversized\",\"args\":[]}\n").unwrap();
        let dfd = open_verified_subdir(&base, "s_over").unwrap();
        assert!(matches!(probe_last_used_at(&dfd), LastUsedProbe::Absent { meta: Some(_) }), "agy-r1 F4: placeholder-only file must be Absent, got {:?}", probe_last_used_at(&dfd));
        {
            let f = std::fs::File::open(&act).unwrap();
            let len = f.metadata().unwrap().len();
            let mut budget = 64 * 1024;
            let mut read_b = 0;
            assert_eq!(probe_last_used_from_file_budgeted(&f, len, &mut budget, &mut read_b), BudgetedTailProbe::Absent, "agy-r1 F4: budgeted placeholder-only file must be Absent");
        }

        // Case 2: Valid row (1005), then >64 KiB of placeholders -> MUST expand past 64 KiB window and return 1005!
        {
            let mut f = std::fs::File::create(&act).unwrap();
            writeln!(f, "{{\"at\":1000,\"ms\":5,\"kind\":\"click\"}}").unwrap();
            let ph = "{\"at\":0,\"ms\":0,\"kind\":\"oversized\",\"args\":[]}\n";
            for _ in 0..1600 {
                f.write_all(ph.as_bytes()).unwrap(); // ~75 KiB of placeholders
            }
        }
        assert!(
            matches!(probe_last_used_at(&dfd), LastUsedProbe::Value { last_used: 1005, .. }),
            "agy-r1 F4: trailing placeholders >64 KiB must expand window to find 1005, got {:?}",
            probe_last_used_at(&dfd)
        );
        {
            let f = std::fs::File::open(&act).unwrap();
            let len = f.metadata().unwrap().len();
            let mut budget = 512 * 1024;
            let mut read_b = 0;
            assert_eq!(
                probe_last_used_from_file_budgeted(&f, len, &mut budget, &mut read_b),
                BudgetedTailProbe::Value(1005),
                "agy-r1 F4: budgeted trailing placeholders >64 KiB must expand window to find 1005"
            );
        }

        // Case 3: Truly invalid trailing line still fails closed (`Unreadable`).
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&act).unwrap();
            f.write_all(b"{\"at\":2000,\"ms\":0,\"kind\":}\n").unwrap();
        }
        assert!(matches!(probe_last_used_at(&dfd), LastUsedProbe::Unreadable(_)));
    }

    /// Round 1 agy-review Finding 5: forced stop MUST resume (`SIGCONT`) a
    /// previously-running supervisor if descendant inspection fails, AND MUST
    /// fail closed (never skipping descendant cleanup) if `session_start_ticks`
    /// is unavailable while the supervisor is still alive.
    #[test]
    fn agy_r1_f5_forced_stop_resumes_sigstop_on_error_and_fails_closed_without_start_ticks() {
        // Part A: Running child -> descendant scan error -> MUST NOT stay SIGSTOP'd (`T`)!
        let mut child_a = Command::new("/bin/sleep").arg("60").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let pid_a = child_a.id() as i32;
        let pidfd_a = pidfd_open_result(pid_a).unwrap();
        let ticks_a = proc_start_ticks(pid_a).unwrap();

        let err_a = force_stop_supervisor_and_descendants("f5a", pid_a, Some(ticks_a), &pidfd_a, proc_state_ppid_start, |_| Err("injected EMFILE".into()));
        assert!(err_a.is_err());

        // Poll briefly for state to settle away from `T`/`t` after SIGCONT.
        let until = Instant::now() + Duration::from_millis(500);
        let mut final_state = b'T';
        while Instant::now() < until {
            if let Some((st, _, _)) = proc_state_ppid_start(pid_a) {
                final_state = st;
                if !matches!(st, b'T' | b't') {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Clean up child_a before asserting.
        let _ = signal_pidfd(&pidfd_a, libc::SIGKILL);
        let _ = child_a.wait();
        assert!(!matches!(final_state, b'T' | b't'), "agy-r1 F5: supervisor was left permanently SIGSTOP'd (state={}) after descendant-scan error!", final_state as char);

        // Part B: Already-`SIGSTOP`'d supervisor -> descendant-scan error MUST preserve `T` state!
        let mut child_s = Command::new("/bin/sleep").arg("60").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let pid_s = child_s.id() as i32;
        let pidfd_s = pidfd_open_result(pid_s).unwrap();
        let ticks_s = proc_start_ticks(pid_s).unwrap();
        signal_pidfd(&pidfd_s, libc::SIGSTOP).unwrap();
        let wait_t = Instant::now() + Duration::from_millis(500);
        while Instant::now() < wait_t {
            if proc_state_ppid_start(pid_s).is_some_and(|(st, _, _)| matches!(st, b'T' | b't')) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let err_s = force_stop_supervisor_and_descendants("f5s", pid_s, Some(ticks_s), &pidfd_s, proc_state_ppid_start, |_| Err("injected EMFILE".into()));
        assert!(err_s.is_err());
        let stayed_stopped = proc_state_ppid_start(pid_s).is_some_and(|(st, _, _)| matches!(st, b'T' | b't'));
        let _ = signal_pidfd(&pidfd_s, libc::SIGKILL);
        let _ = child_s.wait();
        assert!(stayed_stopped, "agy-r1 F5: already-stopped supervisor must remain stopped on error");

        // Part C: Missing `session_start_ticks` (and unavailable `/proc` stat) -> MUST fail closed
        // and MUST NOT `SIGKILL` the supervisor without scanning its descendants!
        let mut child_b = Command::new("/bin/sleep").arg("60").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let pid_b = child_b.id() as i32;
        let pidfd_b = pidfd_open_result(pid_b).unwrap();

        let err_b = force_stop_supervisor_and_descendants("f5b", pid_b, None, &pidfd_b, |_| None, |_| Ok(Vec::new()));
        let still_alive = !pidfd_exited(&pidfd_b);
        let _ = signal_pidfd(&pidfd_b, libc::SIGKILL);
        let _ = child_b.wait();
        assert!(err_b.is_err(), "agy-r1 F5: missing session_start_ticks must fail closed, got {err_b:?}");
        assert!(still_alive, "agy-r1 F5: missing session_start_ticks silently SIGKILL'd supervisor without scanning descendants!");
    }

    /// Waits until `child`, a stand-in for the session of `screen`, is past
    /// its `exec`: its command line names a session and ends whole, and its
    /// environment says `OLO_SCREEN` is `screen`. `spawn` returns before
    /// the kernel has filled in the new program's arguments and
    /// environment, and until then both read empty, which a guarded action
    /// refuses as a session that is starting or ending. A stand-in that
    /// ended, or can't be read, fails the test at once. The hang guard is
    /// for one that runs and never shows it.
    fn past_exec(child: &mut std::process::Child, screen: &str) {
        /// Ends and reaps the stand-in unless it showed itself: a panic
        /// below leaves no process behind.
        struct Unready<'a>(&'a mut std::process::Child, bool);
        impl Drop for Unready<'_> {
            fn drop(&mut self) {
                if self.1 {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
        let mut unready = Unready(child, true);
        let (wanted, pid) = (format!("OLO_SCREEN={screen}"), unready.0.id());
        let said = |file: &str| match std::fs::read(format!("/proc/{pid}/{file}")) {
            Ok(said) => said,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => Vec::new(),
            Err(e) => panic!("/proc/{pid}/{file}: {e}"),
        };
        let hang_guard = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(ended) = unready.0.try_wait().expect("the stand-in's state") {
                panic!("the stand-in for screen {screen} ended ({ended})");
            }
            let (cmdline, environ) = (said("cmdline"), said("environ"));
            if cmdline.ends_with(&[0]) && is_session_cmdline(&cmdline) && environ.ends_with(&[0]) && environ.split(|b| *b == 0).any(|v| v == wanted.as_bytes()) {
                unready.1 = false;
                return;
            }
            assert!(Instant::now() < hang_guard, "the stand-in for screen {screen} never showed its command line and environment");
            std::thread::yield_now();
        }
    }

    /// A process a test starts to stand for a screen's session: `/bin/sleep`
    /// run as `program`, named `olo-session` on its command line, with
    /// `OLO_SCREEN` set to `screen`. Ended and reaped when dropped.
    struct StandIn(std::process::Child);

    impl StandIn {
        fn start(program: &Path, screen: &str) -> StandIn {
            let quiet = std::process::Stdio::null;
            let mut session = StandIn(Command::new(program).arg0("olo-session").arg("300").env_clear().env("OLO_SCREEN", screen).stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn().unwrap());
            past_exec(&mut session.0, screen);
            session
        }

        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn record(folder: &Path, name: &str, pid: i32) {
        std::fs::create_dir_all(folder).unwrap();
        let said = json!({ "name": name, "wayland_display": "wayland-0", "olo_socket": "/nowhere/screen.sock", "pid": pid, "width": 1280, "height": 800, "scale": 1.0 });
        std::fs::write(folder.join(format!("{name}.json")), said.to_string()).unwrap();
    }

    /// A screen in an Armada agent's run (`ROOT/r/RUN/olo-screens`) is found,
    /// one whose session has ended is not, and a record that can't be read
    /// as one is an error that names it: `screen install` must hold for the
    /// first and refuse for the last, never go ahead as if no screen ran.
    #[test]
    fn running_agent_screens_detects_live_session_in_run_dir() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("run");
        let run_screens = root.join("r/run42/olo-screens");
        let live = StandIn::start(Path::new("/bin/sleep"), "shot");
        record(&run_screens, "shot", live.pid());
        // A stale entry with a dead PID must not be reported as running.
        record(&run_screens, "dead", 99999999);
        // (What else is in a screens folder: settings, an owner's record.)
        std::fs::write(run_screens.join("shot-settings.json"), r#"{"scale":1.0}"#).unwrap();
        std::fs::write(run_screens.join("shot.owner.json"), "{").unwrap();
        assert_eq!(running_agent_screens_in(&root), Ok(vec!["shot@run42".to_owned()]));
        // No runs at all, and a run with no screens folder.
        std::fs::create_dir_all(root.join("r/run43")).unwrap();
        assert_eq!(running_agent_screens_in(&scratch.path().join("none")), Ok(Vec::new()));
        assert_eq!(running_agent_screens_in(&root), Ok(vec!["shot@run42".to_owned()]));

        let other = root.join("r/run43/olo-screens");
        let torn = other.join("torn.json");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(&torn, r#"{"name":"torn","pid":"#).unwrap();
        let why = running_agent_screens_in(&root).unwrap_err();
        assert!(why.contains(&torn.display().to_string()) && why.contains("is no screen's record"), "{why}");
        // A link where a record should be is never followed to another file.
        std::fs::remove_file(&torn).unwrap();
        std::os::unix::fs::symlink(run_screens.join("dead.json"), &torn).unwrap();
        assert_eq!(running_agent_screens_in(&root).unwrap_err(), format!("{} is a link, not a file", torn.display()));
        // Settings that are no JSON are not known to be settings.
        std::fs::remove_file(&torn).unwrap();
        std::fs::write(other.join("qa-settings.json"), "\0\0").unwrap();
        let why = running_agent_screens_in(&root).unwrap_err();
        assert!(why.contains("qa-settings.json is no screen's record"), "{why}");
        // A screen whose whole name ends that way is a screen.
        let named = StandIn::start(Path::new("/bin/sleep"), "qa-settings");
        record(&other, "qa-settings", named.pid());
        assert_eq!(running_agent_screens_in(&root), Ok(vec!["qa-settings@run43".to_owned(), "shot@run42".to_owned()]));
        // Its record with its name lost, or its process, is no settings.
        let lost = other.join("qa-settings.json");
        let whole = std::fs::read(&lost).unwrap();
        for (field, missing) in [("name", "missing field `name`"), ("pid", "missing field `pid`")] {
            let mut said: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&whole).unwrap();
            said.remove(field).unwrap();
            std::fs::write(&lost, serde_json::Value::from(said).to_string()).unwrap();
            let why = running_agent_screens_in(&root).unwrap_err();
            assert!(why.starts_with(&format!("{} is no screen's record: {missing}", lost.display())), "{why}");
        }
        std::fs::write(&lost, whole).unwrap();
        // The settings of a screen with the longest name a screen can have.
        let long = other.join(format!("{}-settings.json", "n".repeat(40)));
        std::fs::write(&long, "{").unwrap();
        let why = running_agent_screens_in(&root).unwrap_err();
        assert!(why.starts_with(&format!("{} is no screen's record", long.display())), "{why}");
        std::fs::remove_file(&long).unwrap();
        // A run's screens under the name the folder had before.
        let old = StandIn::start(Path::new("/bin/sleep"), "old");
        record(&root.join("r/run44/tabula-screens"), "old", old.pid());
        let all = vec!["old@run44".to_owned(), "qa-settings@run43".to_owned(), "shot@run42".to_owned()];
        assert_eq!(running_agent_screens_in(&root), Ok(all.clone()));

        // A run that is a link is not a run of the daemon's, wherever it
        // leads: to nowhere (it read as a run with no screens), or to a
        // folder with a live screen in it.
        let linked = root.join("r/run45");
        for to in [scratch.path().join("nowhere"), root.join("r/run42")] {
            std::os::unix::fs::symlink(&to, &linked).unwrap();
            assert_eq!(running_agent_screens_in(&root).unwrap_err(), format!("{} is not a folder", linked.display()));
            std::fs::remove_file(&linked).unwrap();
        }
        // (A plain file there is no run.)
        std::fs::write(&linked, "").unwrap();
        assert_eq!(running_agent_screens_in(&root), Ok(all));
        // A screens folder that is a link, or no folder, is not read as empty.
        std::fs::remove_dir_all(&other).unwrap();
        let puts: [fn(&Path); 2] = [|at| std::fs::write(at, "").unwrap(), |at| std::os::unix::fs::symlink("../run42/olo-screens", at).unwrap()];
        for put in puts {
            put(&other);
            assert_eq!(running_agent_screens_in(&root).unwrap_err(), format!("{} is not a folder", other.display()));
            std::fs::remove_file(&other).unwrap();
        }
        // The same of the folder of the runs itself.
        std::fs::rename(root.join("r"), root.join("runs")).unwrap();
        std::os::unix::fs::symlink("runs", root.join("r")).unwrap();
        assert_eq!(running_agent_screens_in(&root).unwrap_err(), format!("{} is not a folder", root.join("r").display()));
    }

    /// A session is told from a process that has ended and from one that
    /// can't be read. One whose program's name is no UTF-8 runs all the
    /// same: read as text, its `stat` failed and its screen looked stopped.
    #[test]
    fn a_screens_session_is_running_gone_or_unknown() {
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let odd = scratch.path().join(std::ffi::OsStr::from_bytes(b"se\xff) R"));
        std::os::unix::fs::symlink("/bin/sleep", &odd).unwrap();
        let session = StandIn::start(&odd, "work");
        let pid = session.pid();
        assert!(std::fs::read(format!("/proc/{pid}/stat")).is_ok_and(|stat| std::str::from_utf8(&stat).is_err()), "the stand-in's name is no UTF-8");
        assert_eq!(screen_presence("work", pid), ScreenPresence::Running);
        assert!(screen_pid_running("work", pid, None).unwrap());
        assert_eq!(screen_presence("other", pid), ScreenPresence::Gone, "another screen's session");
        assert_eq!(screen_presence("work", std::process::id() as i32), ScreenPresence::Gone, "no session at all");
        drop(session);
        assert_eq!(screen_presence("work", pid), ScreenPresence::Gone, "ended and reaped");
        assert!(matches!(screen_presence("work", 0), ScreenPresence::Unknown(_)));
    }

    /// A session in the middle of `exec` (it replaces itself in place after
    /// an upgrade) has no command line and then no environment for a
    /// moment. It runs, so it must not read as a screen that stopped: Olo
    /// was changed under it. A kernel thread never has a command line, and
    /// one given a stopped screen's number must not refuse every install.
    #[test]
    fn a_session_in_mid_exec_is_not_gone_and_a_kernel_thread_is() {
        use ScreenPresence::{Gone, Running, Unknown};
        // What is read of process 7: its state and flags in `stat`, its
        // command line, and its environment (None: it must not be asked),
        // which may be cut short or not.
        let seen_of = |state: &str, flags: &str, cmdline: Option<&[u8]>, environ: Option<Option<&[u8]>>, may_be_cut: bool| {
            screen_presence_from("work", 7, |file| match file {
                "stat" => Ok(Some((format!("7 (se) R) {state} 1 7 7 0 -1 {flags} {}100", "0 ".repeat(12)).into_bytes(), false))),
                "cmdline" => Ok(cmdline.map(|said| (said.to_vec(), false))),
                "environ" => Ok(environ.expect("the environment was read").map(|said| (said.to_vec(), may_be_cut))),
                other => panic!("{other} was read"),
            })
        };
        let seen = |state: &str, flags: &str, cmdline: Option<&[u8]>, environ: Option<Option<&[u8]>>| seen_of(state, flags, cmdline, environ, false);
        let between = Unknown("process 7 is starting or ending".into());
        let (session, user, kernel) = (&b"/opt/olo/bin/olo-session\0"[..], "4194560", "69238880");
        assert_eq!(seen("S", user, Some(session), Some(Some(b"A=1\0OLO_SCREEN=work\0"))), Running);
        assert_eq!(seen("S", user, Some(b"olo-session\0--tty-udev\0"), Some(Some(b"HOME=/home/me\0"))), Gone, "the desktop reused the screen's PID");
        assert_eq!(seen("S", user, Some(b"olo-session\0--tty-udev\0--headless\0"), Some(Some(b"OLO_SCREEN=work\0"))), Running);
        assert_eq!(seen("R", user, Some(b""), None), between, "no command line yet");
        assert_eq!(seen("R", user, Some(session), Some(Some(b""))), between, "no environment yet");
        assert_eq!(seen("I", kernel, Some(b""), None), Gone, "a kernel thread");
        assert_eq!(seen("S", "?", Some(b""), None), Unknown("/proc/7/stat has no flags in it".into()));
        assert_eq!(seen("Z", user, Some(b""), None), Gone, "a zombie, whose command line is never read");
        assert_eq!(seen("S", user, Some(b"/usr/bin/sleep\x00300\x00"), None), Gone, "another program, whose environment is never read");
        assert_eq!(seen("S", user, None, None), Gone, "it went before its command line was read");
        assert_eq!(seen("S", user, Some(session), Some(None)), Gone, "it went before its environment was read");
        assert_eq!(seen("S", user, Some(session), Some(Some(b"OLO_SCREEN=other\0"))), Gone, "another screen's session");
        // A session that replaced itself between two reads of one file
        // leaves the first read's bytes: a path cut before its NUL, an
        // environment cut before the screen's name or within it. None of
        // them says the screen stopped.
        assert_eq!(seen("S", user, Some(b"/home/user/.local/share/olo/desk"), None), between, "a command line cut short");
        let cut = Unknown("process 7's environment was not read whole".into());
        // Another screen's name says the session is not this screen's only
        // in an environment read whole: this screen's name can follow it
        // in what a cut one lost, within an entry or between two `read`s.
        assert_eq!(seen("S", user, Some(session), Some(Some(b"OLO_SCREEN=other\0OLO_SCREEN=wor"))), cut, "another's name, then cut within an entry");
        assert_eq!(seen_of("S", user, Some(session), Some(Some(b"OLO_SCREEN=other\0")), true), cut, "another's name, then cut between two entries for all that is known");
        assert_eq!(seen_of("S", user, Some(session), Some(Some(b"OLO_SCREEN=work\0")), true), Running, "this screen's name, whatever followed");
        let nameless = Unknown("process 7 is a session whose environment names no screen".into());
        assert_eq!(seen("S", user, Some(session), Some(Some(b"PATH=/usr/local/bin:/usr/bin\0"))), nameless, "cut before the name, or with none");
        assert_eq!(seen("S", user, Some(session), Some(Some(b"A=1\0OLO_SCREEN=wor"))), cut, "cut within the name");
        assert_eq!(seen("S", user, Some(session), Some(Some(b"A=1\0OLO_SCREEN=work"))), cut, "cut after `work`, of `workspace` for all that is known");
        let of_workspace = screen_presence_from("workspace", 7, |file| {
            Ok(Some(if file == "stat" {
                (format!("7 (se) S 1 7 7 0 -1 {user} 0 0").into_bytes(), false)
            } else if file == "cmdline" {
                (session.to_vec(), false)
            } else {
                (b"A=1\0OLO_SCREEN=work".to_vec(), false)
            }))
        });
        assert_eq!(of_workspace, cut, "and no other screen's session to `workspace`");
        assert_eq!(seen("S", user, Some(session), Some(Some(b"A=1"))), cut, "cut within its first entry");
        assert_eq!(seen("S", user, Some(session), Some(Some(b"OLO_SCREEN=other\0OLO_SCREEN=work\0"))), Running, "this screen's name beside another's");
        assert_eq!(screen_presence_from("work", 7, |_| Ok(None)), Gone, "no such process");
        assert_eq!(screen_presence_from("work", 7, |file| Err(format!("{file}: Permission denied"))), Unknown("stat: Permission denied".into()));
    }

    /// A guarded stop, delete or clear reads a session as an install's look
    /// does. A session in the middle of `exec` has no command line, or an
    /// environment that is empty or cut short, for a moment. Read as
    /// stopped then, a guarded delete took the history and state of a
    /// screen that ran. And a session whose program name is no UTF-8 could
    /// not be read at all.
    #[test]
    fn a_guarded_action_does_not_take_a_session_in_mid_exec_for_stopped() {
        use PidVerify::{Alive, DeadOrUnrelated, Unverifiable};
        use std::os::unix::ffi::OsStrExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let rt = Folder::open(scratch.path()).unwrap().unwrap();
        // A hidden procfs entry and a missing field both return ENOENT.
        // Keep the process live while making that observation.
        let pid = std::process::id() as i32;
        let hidden = verify_session_process_from("work", &rt.fd, &rt.path, pid, None, |_| read_of_process(pid, "missing-test-field"));
        assert!(matches!(hidden, Unverifiable(_)));
        // What is read of process 7: its name, state and flags in `stat`,
        // its command line, and its environment, which may be cut short.
        let seen = |comm: &[u8], state: &str, flags: &str, cmdline: &[u8], environ: &[u8], may_be_cut: bool| {
            verify_session_process_from("work", &rt.fd, &rt.path, 7, None, |file| match file {
                "stat" => Ok(Some(([b"7 (".as_slice(), comm, format!(") {state} 1 7 7 0 -1 {flags} 0 0").as_bytes()].concat(), false))),
                "cmdline" => Ok(Some((cmdline.to_vec(), false))),
                "environ" => Ok(Some((environ.to_vec(), may_be_cut))),
                other => panic!("{other} was read"),
            })
        };
        let unknown = |why: &str| Unverifiable(format!("couldn't inspect session pid 7: {why}"));
        let (between, cut) = (unknown("process 7 is starting or ending"), unknown("process 7's environment was not read whole"));
        let (session, user, kernel) = (&b"/opt/olo/bin/olo-session\0"[..], "4194560", "69238880");
        // (Its settings are in this runtime folder, as a session's are.)
        let settings = [b"OLO_APP_SERVER_SETTINGS=".as_slice(), scratch.path().join("work-settings.json").as_os_str().as_bytes(), b"\0"].concat();
        let whole = [b"A=1\0OLO_SCREEN=work\0".as_slice(), &settings].concat();
        assert_eq!(seen(b"olo-session", "S", user, session, &whole, false), Alive);
        assert_eq!(seen(b"olo-session", "S", user, session, b"OLO_SCREEN=work\0", false), Alive, "a session that names no settings");
        // In the middle of `exec`: none of these says the screen stopped.
        assert_eq!(seen(b"olo-session", "R", user, b"", &whole, false), between, "no command line yet");
        assert_eq!(seen(b"olo-session", "R", user, b"/home/user/.local/share/olo/desk", &whole, false), between, "a command line cut short");
        assert_eq!(seen(b"olo-session", "R", user, session, b"", false), between, "no environment yet");
        assert_eq!(seen(b"olo-session", "S", user, session, b"A=1\0OLO_SCR", false), cut, "cut before the screen's name");
        assert_eq!(seen(b"olo-session", "S", user, session, b"PATH=/usr/bin\0", true), cut, "cut between two entries, for all that is known");
        // Its settings say which runtime folder the session belongs to.
        // Cut before them, that isn't known either.
        assert_eq!(seen(b"olo-session", "S", user, session, b"OLO_SCREEN=work\0OLO_APP_SERVER_SET", false), cut, "cut within its settings");
        assert_eq!(seen(b"olo-session", "S", user, session, b"OLO_SCREEN=work\0", true), cut, "cut before its settings, for all that is known");
        assert_eq!(seen(b"olo-session", "S", user, session, &[whole.as_slice(), b"B="].concat(), false), Alive, "cut after both");
        // And what is known to be no session of this screen still is.
        assert_eq!(seen(b"sleep", "S", user, b"/usr/bin/sleep\x00300\x00", &whole, false), DeadOrUnrelated, "another program");
        assert_eq!(seen(b"olo-session", "Z", user, b"", b"", false), DeadOrUnrelated, "a zombie");
        assert_eq!(seen(b"kworker/0:1", "I", kernel, b"", b"", false), DeadOrUnrelated, "a kernel thread");
        assert_eq!(seen(b"olo-session", "S", user, session, b"OLO_SCREEN=other\0", false), DeadOrUnrelated, "another screen's session");
        // `stat` is read as bytes: a program's name can hold any.
        assert_eq!(seen(b"olo-\xffsession)", "S", user, session, &whole, false), Alive, "a program name that is no UTF-8");
    }

    /// What is read of a file says whether it may be cut short: only when
    /// the last `read` that gave bytes filled all the room it had. On that
    /// alone another screen's name in a long environment is believed or not.
    #[test]
    fn a_file_read_to_the_end_of_its_room_may_be_cut() {
        let scratch = tempfile::tempdir().unwrap();
        let first = 128 * 1024;
        for (length, may_be_cut) in [(0, false), (100, false), (first, true), (first + 5, false), (2 * first, true)] {
            let (path, said) = (scratch.path().join(length.to_string()), vec![b'e'; length]);
            std::fs::write(&path, &said).unwrap();
            let read = read_proc_file(&path).unwrap();
            assert_eq!((read.0.len(), read.0 == said, read.1), (length, true, may_be_cut), "a file of {length} bytes");
        }
    }
}
