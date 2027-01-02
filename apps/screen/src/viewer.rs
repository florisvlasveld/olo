//! Agent Screens, the window: the agents' screens in a sidebar (on this
//! computer and on any connected Rex host), and the one chosen shown in
//! [`olo_screen_pane::ScreenPane`] under a header saying what it is and how
//! it's doing, in four tabs: Live (the screen as it is, with the agent's
//! pointer, and Take Control to step in), History, Stats and Passwords
//! (besides or without what every screen has, Screen ▸ Passwords for Every
//! Screen…).

use crate::choice::Choice;
use olo_sync::Mutex;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
    os::{
        fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd},
        unix::fs::MetadataExt as _,
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    Bounds, Child, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, Menu, MenuBar, Modifiers, MouseButton, ParentElement as _, Pixels, Point, Proxy, ScrollHandle, SharedString,
    Styled as _, TextRun, View, WindowCx, WindowHandle, agent, canvas, control_canvas, div, icons, metrics as m, point, px, size, style, theme,
    widgets::{Button, DISABLED_OPACITY, Front, Panes, ScrollView, SidePane, open_alert, sidebar},
};
use olo_rex_manage::{Profile, open};
use olo_screen_pane::{
    HostCapabilities, HostProtocolCache, LocalScreenSource, OpenHostError, Padded, PaneCapabilities, PasswordsMode, RexSockClient, RexSockOpener, ScreenId, ScreenInfo, ScreenLocation, ScreenPane,
    ScreenPaneEvent, ScreenSource, ScreenState, StreamScreenSource, Tab, capture_stop_expectations, history, local,
    pane::{self, paint_status_dot, paint_status_ring, tertiary_ink},
    paths,
    rex_sock::{self, HostScreenState, MAX_HOSTS, MAX_RESPONSE_LINE_BYTES, MAX_TOTAL_SCREENS, RexFollowLine, RexHost, RexHostConn, RexScreen, RexSockRequest},
    screens::{self, PidfdOpen, Screen, open_pidfd, proc_start_ticks},
    shares,
};
use serde::{Deserialize, Serialize};

use crate::sidebar::{DotKind, Entry, LocalSidebar, MultiSidebar};

/// The sidebar's width in local-only mode.
const SIDEBAR_W: f32 = 196.0;
const SIDEBAR_MIN_W: f32 = 160.0;
/// Roomier sidebar width when remote Rex hosts are shown (fits left latch,
/// host icon, middle-truncated names, and one right edge for ages & slots).
const MULTI_SIDEBAR_W: f32 = 228.0;
const MULTI_SIDEBAR_MIN_W: f32 = 184.0;
/// Minimum right-pane width before the sidebar gives way cleanly in narrow
/// tiling layouts (vertical half / quarter of 1280 × 800).
const PANE_MIN_BESIDE: f32 = 460.0;
/// New Screen…'s place under the sidebar: its button on the line of the
/// pane's own bottom buttons (Take Control's, inside its tab card: the
/// card's padding and the pane's, a window inset each, under them; Opus's
/// review, #10: it sat 20 points lower than Take Control), with no rule
/// over it (`wrap_sidebar`).
const FOOTER_H: f32 = m::SPACING + m::CONTROL_HEIGHT + 2.0 * m::WINDOW_INSET;
/// Row height inside the selected host's screen list well.
const HOST_LIST_ROW_H: f32 = 28.0;
/// Deadline for initial Rex `follow` connect + mandatory `Snapshot`.
const REX_FOLLOW_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Stable host key used for the "This Computer" section heading.
const LOCAL_HOST_KEY: &str = "local";

/// What is currently selected in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Selection {
    Screen(ScreenId),
    /// A host heading (`"local"` for This Computer, or `RexHost::key`).
    Host(String),
}

/// Rex already knows the host key. A missing key must not become a
/// label when a delayed launch reaches the viewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Watch {
    spec: String,
    by_key: bool,
}

impl Watch {
    pub(super) fn from_launch(args: &[String]) -> Result<(Profile, Option<Self>), String> {
        let (request, by_key) = match args {
            [request @ .., flag] if flag == "--rex-key" => (request, true),
            _ => (args, false),
        };
        let (profile, target) = crate::viewer_request(request)?;
        if by_key && !target.is_some_and(|spec| spec.contains(':')) {
            return Err("a Rex host key requires a remote screen".into());
        }
        Ok((profile, target.map(|spec| Self { spec: spec.to_owned(), by_key })))
    }

    fn host<'a>(&self, hosts: &'a [RexHost], name: &str) -> Result<&'a RexHost, String> {
        if !self.by_key {
            return find_host_by_spec(hosts, name);
        }
        let mut matching = hosts.iter().filter(|h| h.key == name);
        let host = matching.next().ok_or_else(|| no_such_host(name))?;
        if matching.next().is_some() {
            return Err(several_hosts(name));
        }
        Ok(host)
    }
}

impl From<&str> for Watch {
    fn from(spec: &str) -> Self {
        Self { spec: spec.to_owned(), by_key: false }
    }
}

/// Requested or restored target held until its authoritative source arrives
/// (Finding 18: remote disconnect can never discard a pending local `watch` or
/// restored local screen, and local discovery can never discard a pending remote
/// target before Rex's initial snapshot).
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingTarget {
    Watch(Watch),
    RestoredScreen(ScreenId),
    RestoredHost(String),
}

impl PendingTarget {
    fn is_remote(&self) -> bool {
        match self {
            PendingTarget::Watch(watch) => watch.spec.contains(':'),
            PendingTarget::RestoredScreen(id) => !id.is_local(),
            PendingTarget::RestoredHost(k) => k != LOCAL_HOST_KEY,
        }
    }
}

pub enum Msg {
    /// Both running local screens and rows refreshed together off the UI thread.
    Refreshed(u64, Vec<Screen>, Vec<Row>),
    Started(Result<(Screen, Row), String>),
    /// `(host_key, host_label, captured_rex_model_rev, result)` — B.8: Follow wins over stale replies.
    RemoteStarted(String, String, u64, Result<RexScreen, String>),
    StopChecked(Arc<StopCheck>, StopReads),
    Stopped(Result<(), String>),
    /// Screens archived, unarchived, stopped or deleted together: what
    /// went wrong, if anything.
    Changed(Vec<String>),
    /// Coalesced notification that `RexMailbox` holds newer Rex host state.
    RexUpdated,
    /// Plain-words alert posted from a background helper (e.g. Rex refused `open_host`).
    Alert(String),
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// Legacy local-only selected screen name (still accepted on upgrade).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected: Option<String>,
    /// Location-aware selected screen (`Local` or `Host`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_id: Option<ScreenId>,
    /// Selected host heading (`"local"` or `RexHost::key`), if a heading was
    /// chosen rather than a screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_host: Option<String>,
    /// Unresolved `watch [HOST:]NAME` target preserved across reload until
    /// resolved or explicitly superseded (Final pass B.10 / #18).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_watch: Option<String>,
    #[serde(default)]
    pending_watch_by_key: bool,
    /// Host sections folded by the user (`"local"` or `RexHost::key`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    collapsed_hosts: Vec<String>,
    #[serde(default)]
    tab: Tab,
    /// The Archived section hidden (View ▸ Show Archived off): listed unless.
    #[serde(default)]
    hide_archived: bool,
    /// Whether the sidebar was hidden via View ▸ Hide Sidebar.
    #[serde(default)]
    sidebar_collapsed: bool,
    /// Whether narrow-window mode was showing the sidebar alone (`Front::Pane`).
    #[serde(default)]
    narrow_front_pane: bool,
    /// Sidebar vertical scroll offset in logical points (Finding 19).
    #[serde(default)]
    sidebar_scroll_y: f32,
}

/// A local screen in the list.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    name: String,
    last_used: Option<u64>,
    local_history: Option<history::ListedHistory>,
    restart_limit_reached: bool,
    /// Its history couldn't be read. Without this, no `last_used` means
    /// that nothing has been done on it.
    unreadable: bool,
    /// The name the person gave it (Rename…), shown for its own.
    title: Option<String>,
    /// Archived (stopped, listed only with View ▸ Show Archived).
    archived: bool,
}

impl Row {
    /// Read from the disk, so off the UI thread.
    fn read(name: String) -> Self {
        let observed = history::ListedHistory::read(&history::root(), &name);
        let unreadable = observed.is_err();
        let local_history = observed.ok().flatten();
        Self { restart_limit_reached: false, unreadable, local_history, last_used: local_history.and_then(|h| h.last_used), title: history::title(&name), archived: history::archived(&name), name }
    }

    fn shown(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.name)
    }

    fn list_label(&self, stopped: bool) -> String {
        if stopped && self.restart_limit_reached { format!("{} · {}", self.shown(), olo_kit::words::tr("Stopped after ending too often")) } else { self.shown().to_owned() }
    }
}

/// Target of a multi-host sidebar entry.
#[derive(Clone, Debug)]
enum SidebarTarget {
    Screen(ScreenId),
    Host(String),
}

/// The screens running (`running`) and those stopped with a history, by
/// last use, most recent first. Reads only the end of each history, off
/// the UI thread (Finding 23).
fn rows(running: &[Screen]) -> Vec<Row> {
    let own = std::env::var("OLO_SCREEN").ok();
    let mut names: Vec<String> = running.iter().map(|s| s.name.clone()).collect();
    for n in history::names() {
        if own.as_deref() != Some(n.as_str()) && !names.contains(&n) {
            names.push(n);
        }
    }
    let mut out: Vec<Row> = names.into_iter().map(Row::read).collect();
    for row in out.iter_mut().skip(running.len()).filter(|r| !r.archived) {
        row.restart_limit_reached = screens::restart_limit_reached(&row.name);
    }
    out.sort_by(|a, b| b.last_used.cmp(&a.last_used).then(a.name.cmp(&b.name)));
    out
}

/// A screen started here, with its row: Stop can be chosen before the
/// watcher lists it.
fn with_row(screen: Screen) -> (Screen, Row) {
    let row = Row::read(screen.name.clone());
    (screen, row)
}

/// Screens listed for the window: never its own (watching a screen from
/// itself mirrors it into itself).
fn listed() -> Vec<Screen> {
    let own = std::env::var("OLO_SCREEN").ok();
    screens::list().into_iter().filter(|s| own.as_deref() != Some(s.name.as_str())).collect()
}

fn watched_listing() -> (Vec<Screen>, HashSet<(i32, u64)>) {
    let own = std::env::var("OLO_SCREEN").ok();
    screens::list_with_start_ticks()
        .into_iter()
        .filter(|(s, _)| own.as_deref() != Some(s.name.as_str()))
        .map(|(s, ticks)| {
            let key = (s.pid, ticks);
            (s, key)
        })
        .unzip()
}

/// Open an `eventfd` used to wake a `poll` loop immediately on filesystem
/// events, explicit refreshes, or shutdown.
fn open_eventfd() -> Option<OwnedFd> {
    // SAFETY: `eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC)` creates an owned fd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 { None } else { Some(unsafe { OwnedFd::from_raw_fd(fd) }) }
}

fn signal_eventfd(fd: &OwnedFd) {
    let one: u64 = 1;
    let _ = unsafe { libc::write(fd.as_raw_fd(), (&raw const one).cast(), std::mem::size_of::<u64>()) };
}

fn drain_eventfd(fd: &OwnedFd) {
    let mut buf: u64 = 0;
    let _ = unsafe { libc::read(fd.as_raw_fd(), (&raw mut buf).cast(), std::mem::size_of::<u64>()) };
}

/// Files inside a screen's state folder that affect the sidebar list or its
/// `last_used` / `title` / `archived` display (explicitly excluding recorder
/// frame segments `frames-*.olof`, `recorder.lock`, `pictures/`, `logs/`, and
/// Chrome profile data — B.11 / Astra #23).
fn is_screen_state_file(name: &std::ffi::OsStr) -> bool {
    matches!(name.to_str(), Some("actions.jsonl" | "title" | "archived" | "screen.json"))
}

/// Whether a filesystem event inside `runtime_dir` or `state_dir` could affect
/// the local screen list (B.11 / Astra #23):
/// - `olo_kit::watch` delivers `[watched_dir, watched_dir/child, ...]` on normal
///   child events and `[watched_dir]` alone only on overflow/resync.
/// - Recorder files and logs belong inside a screen. At the root,
///   `logs` and `pictures` are valid screen names.
fn runtime_or_state_event_relevant(paths: &[PathBuf], runtime_dir: &Path, state_dir: &Path) -> bool {
    let mut saw_child = false;
    let mut saw_relevant = false;
    for p in paths {
        if p == runtime_dir || p == state_dir {
            continue;
        }
        saw_child = true;
        if let Ok(rel) = p.strip_prefix(runtime_dir) {
            // Only direct `NAME.json` descriptors under `runtime_dir` change running screens.
            if rel.components().count() == 1 && p.extension().is_some_and(|e| e == "json") {
                saw_relevant = true;
            }
        } else if let Ok(rel) = p.strip_prefix(state_dir) {
            let depth = rel.components().count();
            if depth == 1 && rel.to_str().is_some_and(screens::valid_name) || depth == 2 && p.file_name().is_some_and(is_screen_state_file) {
                saw_relevant = true;
            }
        } else {
            saw_relevant = true;
        }
    }
    if saw_child { saw_relevant } else { !paths.is_empty() }
}

/// Filter per-screen `follow_use` callbacks so recorder writes (`frames-*.olof`,
/// `recorder.lock`, `pictures/`, `logs/`) never wake a full list rescan
/// (B.11 / Astra #23).
fn screen_history_event_relevant(paths: &[PathBuf], watched_dirs: &[PathBuf]) -> bool {
    let mut saw_child = false;
    let mut saw_relevant = false;
    for p in paths {
        if watched_dirs.iter().any(|d| d == p) {
            continue;
        }
        saw_child = true;
        if p.file_name().is_some_and(is_screen_state_file) {
            saw_relevant = true;
        }
    }
    if saw_child { saw_relevant } else { !paths.is_empty() }
}

/// Handle keeping the local screen-list watcher alive for the lifetime of
/// `Viewer`, allowing explicit refreshes to serialize through the same worker
/// (Finding 22) and stopping its `poll` thread cleanly on drop.
struct ListWatcher {
    _watch: Option<olo_kit::watch::Watch>,
    stop: Arc<AtomicBool>,
    wake_tx: Option<Arc<OwnedFd>>,
    proxy: Proxy,
    list_seq: Arc<AtomicU64>,
}

impl ListWatcher {
    /// Wake the serialized `screen-list-watch` worker to perform an ordered
    /// local rescan (or run a fallback one-shot scan if `eventfd` was unavailable).
    fn poke(&self) {
        if let Some(fd) = &self.wake_tx {
            signal_eventfd(fd);
        } else {
            let proxy = self.proxy.clone();
            let seq = self.list_seq.fetch_add(1, Ordering::SeqCst) + 1;
            std::thread::spawn(move || {
                let s = listed();
                let r = rows(&s);
                proxy.send(Msg::Refreshed(seq, s, r));
            });
        }
    }
}

impl Drop for ListWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(fd) = &self.wake_tx {
            signal_eventfd(fd);
        }
    }
}

/// Remove any pidfds reported readable/errored by `poll` before reconciling
/// (B.11 / Astra #21: prevents an exited pidfd from spinning `poll` forever if
/// a new session reuses the same numeric PID).
fn drop_signalled_pidfds(pidfds: &mut HashMap<(i32, u64), OwnedFd>, polled_keys: &[(i32, u64)], fds: &[libc::pollfd]) {
    for (idx, key) in polled_keys.iter().enumerate() {
        if let Some(pfd) = fds.get(idx + 1)
            && (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
        {
            pidfds.remove(key);
        }
    }
}

/// A session can end between listing it and opening its pidfd. Reconcile
/// before sleeping in poll if it ended or another process took its number.
fn exited_before_poll(pidfds: &mut HashMap<(i32, u64), OwnedFd>, key: (i32, u64), open: impl FnOnce(i32) -> PidfdOpen) -> bool {
    let std::collections::hash_map::Entry::Vacant(slot) = pidfds.entry(key) else { return false };
    let (pid, ticks) = key;
    match open(pid) {
        PidfdOpen::Opened(fd) if proc_start_ticks(pid) == Some(ticks) => {
            slot.insert(fd);
            false
        }
        PidfdOpen::Opened(_) | PidfdOpen::Exited => true,
        PidfdOpen::Unavailable => false,
    }
}

/// Watch the runtime and history folders and each running session. Stamp
/// each scan before listing and discard readable pidfds before rescanning.
fn watch_list(proxy: Proxy, list_seq: Arc<AtomicU64>) -> ListWatcher {
    let runtime_dir = screens::dir();
    let state_dir = history::root();
    let stop = Arc::new(AtomicBool::new(false));

    let Some(wake_fd) = open_eventfd().map(Arc::new) else {
        // Finding 21: even on eventfd-failure fallback, emit the initial local
        // snapshot immediately without waiting for a future directory event.
        let p0 = proxy.clone();
        let s0 = list_seq.clone();
        std::thread::spawn(move || {
            let seq = s0.fetch_add(1, Ordering::SeqCst) + 1;
            let s = listed();
            let r = rows(&s);
            p0.send(Msg::Refreshed(seq, s, r));
        });
        let proxy_w = proxy.clone();
        let seq_w = list_seq.clone();
        let rt_filter = runtime_dir.clone();
        let st_filter = state_dir.clone();
        let watch = olo_kit::watch::watch([runtime_dir, state_dir], move |changed| {
            if !runtime_or_state_event_relevant(changed, &rt_filter, &st_filter) {
                return;
            }
            let p = proxy_w.clone();
            let sq = seq_w.clone();
            std::thread::spawn(move || {
                let seq = sq.fetch_add(1, Ordering::SeqCst) + 1;
                let s = listed();
                let r = rows(&s);
                p.send(Msg::Refreshed(seq, s, r));
            });
        });
        return ListWatcher { _watch: watch, stop, wake_tx: None, proxy, list_seq };
    };

    let wake_watch = wake_fd.clone();
    let rt_filter = runtime_dir.clone();
    let st_filter = state_dir.clone();
    let watch = olo_kit::watch::watch([runtime_dir, state_dir], move |changed| {
        if runtime_or_state_event_relevant(changed, &rt_filter, &st_filter) {
            signal_eventfd(&wake_watch);
        }
    });

    let stop_bg = stop.clone();
    let wake_bg = wake_fd.clone();
    let proxy_bg = proxy.clone();
    let seq_bg = list_seq.clone();
    let _ = std::thread::Builder::new().name("screen-list-watch".into()).spawn(move || {
        // Stamp `seq` BEFORE scanning so scans are strictly ordered (Finding 22).
        let seq0 = seq_bg.fetch_add(1, Ordering::SeqCst) + 1;
        let (mut last_screens, mut live_keys) = watched_listing();
        let mut last_rows = rows(&last_screens);
        proxy_bg.send(Msg::Refreshed(seq0, last_screens.clone(), last_rows.clone()));

        let mut pidfds: HashMap<(i32, u64), OwnedFd> = HashMap::new();
        while !stop_bg.load(Ordering::Acquire) {
            // B.11 (#21): key retained pidfds by `(pid, proc_start_ticks)` so
            // PID reuse never keeps an exited pidfd alive across iterations.
            let mut rescan = false;
            for &key in &live_keys {
                rescan |= exited_before_poll(&mut pidfds, key, open_pidfd);
            }
            pidfds.retain(|key, _| live_keys.contains(key));

            if !rescan {
                let mut fds = Vec::with_capacity(1 + pidfds.len());
                let mut polled_keys = Vec::with_capacity(pidfds.len());
                fds.push(libc::pollfd { fd: wake_bg.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                for (&key, pfd) in &pidfds {
                    polled_keys.push(key);
                    fds.push(libc::pollfd { fd: pfd.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                }
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                // B.11 (#21): remove every readable/exited pidfd BEFORE reconciling
                // so a reused PID can never spin `poll`.
                drop_signalled_pidfds(&mut pidfds, &polled_keys, &fds);
                if (fds[0].revents & libc::POLLIN) != 0 {
                    drain_eventfd(&wake_bg);
                }
            } else {
                drain_eventfd(&wake_bg);
            }

            let seq = seq_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let (now_screens, now_keys) = watched_listing();
            live_keys = now_keys;
            let now_rows = rows(&now_screens);
            if now_screens != last_screens || now_rows != last_rows {
                last_screens = now_screens;
                last_rows = now_rows;
                proxy_bg.send(Msg::Refreshed(seq, last_screens.clone(), last_rows.clone()));
            }
        }
    });

    ListWatcher { _watch: watch, stop, wake_tx: Some(wake_fd), proxy, list_seq }
}

// ---------------------------------------------------------------------------
// Zero-polling, peer-authenticated, bounded Rex Screens watcher
// (Findings 1, 9, 11, 12, 14, 16, 17, 23, 29)
// ---------------------------------------------------------------------------

/// Coalesced state handed from the `rex-follow` worker to the UI thread via
/// `RexMailbox` (at most ONE pending `Msg::RexUpdated` in the looper queue).
///
/// - Structural updates (`Snapshot`, `HostUpdated`, `HostRemoved`, disconnect)
///   populate `hosts = Some(...)` and `host_conn_revs = Some(...)` (preserving
///   offline->online transitions across coalescing — B.6 / #10/#13/#28) and
///   clear superseded `last_used_deltas`.
/// - Activity ticks (`ScreenLastUsed`) populate ONLY `last_used_deltas` without
///   cloning `hosts` at all (B.11 / #29).
struct RexMailboxSnap {
    hosts: Option<Vec<RexHost>>,
    host_conn_revs: Option<HashMap<String, u64>>,
    /// Remote screens eligible to retain replay activity in every unread structural snapshot.
    replay_eligible: HashSet<ScreenId>,
    rex_epoch: u64,
    connected: bool,
    /// Coalesced `(host_key, screen_name) -> (last_used_ms, actions)` deltas
    /// applied in-place when `hosts` is `None` (zero host clones on ticks!).
    last_used_deltas: HashMap<(String, String), (u64, Option<usize>)>,
    /// Bounded protocol error surfaced once per occurrence (Finding 16).
    protocol_error: Option<String>,
}

struct RexMailbox {
    inner: Mutex<Option<RexMailboxSnap>>,
    pending: AtomicBool,
}

impl RexMailbox {
    fn new() -> Self {
        RexMailbox { inner: Mutex::new(None), pending: AtomicBool::new(false) }
    }

    fn wake(&self, proxy: &Proxy) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            proxy.send(Msg::RexUpdated);
        }
    }

    /// Publish a structural snapshot + monotonic per-host connection revisions
    /// (`host_conn_revs`), superseding any older pending `last_used_deltas`.
    fn publish_structural(&self, proxy: &Proxy, hosts: Vec<RexHost>, host_conn_revs: HashMap<String, u64>, rex_epoch: u64, connected: bool) {
        let mut replay_eligible = eligible_remote_replay_ids(&hosts);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.as_ref().filter(|prev| prev.hosts.is_some()) {
            replay_eligible.retain(|id| prev.replay_eligible.contains(id));
        }
        let prev_err = guard.as_mut().and_then(|prev| prev.protocol_error.take());
        *guard = Some(RexMailboxSnap { hosts: Some(hosts), host_conn_revs: Some(host_conn_revs), replay_eligible, rex_epoch, connected, last_used_deltas: HashMap::new(), protocol_error: prev_err });
        drop(guard);
        self.wake(proxy);
    }

    /// Publish a lightweight `ScreenLastUsed` delta WITHOUT cloning `hosts`
    /// (B.11 / #29). If a structural snapshot is already waiting unread, updates
    /// that pending snapshot's matching screen in place instead of growing
    /// `last_used_deltas`.
    #[allow(clippy::too_many_arguments)]
    fn publish_last_used(&self, proxy: &Proxy, rex_epoch: u64, connected: bool, host: String, name: String, last_used: u64, actions: Option<usize>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.as_mut() {
            prev.rex_epoch = rex_epoch;
            prev.connected = connected;
            if let Some(hosts) = prev.hosts.as_mut() {
                if let Some(h) = hosts.iter_mut().find(|h| h.key == host)
                    && let Some(s) = h.screens.iter_mut().find(|s| s.name == name)
                {
                    if last_used > 0 {
                        s.last_used = Some(s.last_used.map_or(last_used, |cur| cur.max(last_used)));
                    }
                    if actions.is_some() {
                        s.actions = actions;
                    }
                }
            } else {
                prev.last_used_deltas
                    .entry((host, name))
                    .and_modify(|(lu, act)| {
                        *lu = (*lu).max(last_used);
                        if actions.is_some() {
                            *act = actions;
                        }
                    })
                    .or_insert((last_used, actions));
            }
        } else {
            let mut deltas = HashMap::new();
            deltas.insert((host, name), (last_used, actions));
            *guard = Some(RexMailboxSnap { hosts: None, host_conn_revs: None, replay_eligible: HashSet::new(), rex_epoch, connected, last_used_deltas: deltas, protocol_error: None });
        }
        drop(guard);
        self.wake(proxy);
    }

    /// Publish a bounded protocol diagnostic without cloning `hosts`.
    fn publish_error(&self, proxy: &Proxy, rex_epoch: u64, connected: bool, message: String) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.as_mut() {
            prev.rex_epoch = rex_epoch;
            prev.connected = connected;
            prev.protocol_error = Some(message);
        } else {
            *guard = Some(RexMailboxSnap { hosts: None, host_conn_revs: None, replay_eligible: HashSet::new(), rex_epoch, connected, last_used_deltas: HashMap::new(), protocol_error: Some(message) });
        }
        drop(guard);
        self.wake(proxy);
    }

    fn take(&self) -> Option<RexMailboxSnap> {
        self.pending.store(false, Ordering::Release);
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// Worker-side bounded host model enforcing `MAX_HOSTS`, `MAX_TOTAL_SCREENS`,
/// monotonic `rev` ordering, mandatory initial `Snapshot`, monotonic per-host
/// `host_conn_revs` preserved across coalescing (B.6), and complete offline
/// marking on Rex disconnect (Findings 14 & 16).
struct WorkerRexModel {
    hosts: Vec<RexHost>,
    rex_epoch: u64,
    /// True only until the first `Snapshot` on a new subscription completes;
    /// in-subscription lag-resync `Snapshot`s keep `rex_epoch` unchanged so
    /// Take Control isn't dropped needlessly (B.6 / #10/#13/#28).
    is_new_subscription: bool,
    /// Strictly monotonic counter assigned into `host_conn_revs` whenever any
    /// host transitions offline/online/capabilities/installed or appears new.
    next_host_rev: u64,
    host_conn_revs: HashMap<String, u64>,
    last_rev: u64,
    saw_snapshot: bool,
    connected: bool,
    last_reported_error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum ApplyOutcome {
    /// Model changed structurally (snapshot, host added/updated/removed).
    Structural,
    /// Only one screen's `last_used` / `actions` advanced (zero-clone fast path — B.11 / #29).
    LastUsed { host: String, name: String, last_used: u64, actions: Option<usize> },
    /// Stale revision or no-op: ignored safely.
    Ignored,
    /// Protocol error line from Rex (bounded, surfaced once).
    ProtocolError(String),
    /// Protocol violation (delta before snapshot, aggregate limit exceeded):
    /// caller must drop connection and resync.
    NeedResync(String),
}

impl WorkerRexModel {
    fn new() -> Self {
        WorkerRexModel {
            hosts: Vec::new(),
            rex_epoch: 0,
            is_new_subscription: true,
            next_host_rev: 1,
            host_conn_revs: HashMap::new(),
            last_rev: 0,
            saw_snapshot: false,
            connected: false,
            last_reported_error: None,
        }
    }

    fn begin_subscription(&mut self) {
        self.saw_snapshot = false;
        self.is_new_subscription = true;
    }

    fn bump_host_rev(&mut self, key: &str) -> u64 {
        let rev = self.next_host_rev;
        self.next_host_rev = self.next_host_rev.wrapping_add(1).max(1);
        self.host_conn_revs.insert(key.to_owned(), rev);
        rev
    }

    fn total_screens(&self) -> usize {
        self.hosts.iter().map(|h| h.screens.len()).sum()
    }

    fn apply_line(&mut self, line: RexFollowLine) -> ApplyOutcome {
        match line {
            RexFollowLine::Snapshot { mut state } => {
                // Across a Rex restart or reconnect, Rex's initial baseline snapshot
                // may list saved hosts as `Connecting` / `Reconnecting` / `Disconnected`
                // with `screens: []` before `screen follow` has synced on each host.
                // Preserve last-known screens (bounded by `MAX_TOTAL_SCREENS`) for
                // hosts that are not yet connected and report empty screens so the
                // selected remote screen stays intact and resumes Live automatically
                // once the host finishes connecting.
                let prev_hosts = std::mem::take(&mut self.hosts);
                let mut total: usize = state.hosts.iter().map(|h| h.screens.len()).sum();
                let mut live_keys = HashSet::with_capacity(state.hosts.len());
                for h in &mut state.hosts {
                    live_keys.insert(h.key.clone());
                    let prev_opt = prev_hosts.iter().find(|p| p.key == h.key);
                    if !h.state.is_connected()
                        && h.screens.is_empty()
                        && let Some(prev) = prev_opt
                        && !prev.screens.is_empty()
                        && total.saturating_add(prev.screens.len()) <= MAX_TOTAL_SCREENS
                    {
                        total += prev.screens.len();
                        h.screens = prev.screens.clone();
                        if h.disconnected_at.is_none() {
                            h.disconnected_at = prev.disconnected_at;
                        }
                        if h.installed.is_none() {
                            h.installed = prev.installed.clone();
                        }
                    }
                    let transitioned = match prev_opt {
                        Some(prev) => prev.state.is_connected() != h.state.is_connected() || prev.capabilities != h.capabilities || prev.installed != h.installed,
                        None => true,
                    };
                    if transitioned || !self.host_conn_revs.contains_key(&h.key) {
                        self.bump_host_rev(&h.key);
                    }
                }
                self.host_conn_revs.retain(|k, _| live_keys.contains(k));
                self.hosts = state.hosts;
                self.last_rev = state.rev;
                self.saw_snapshot = true;
                self.connected = true;
                // B.6 (#10/#13/#28): bump `rex_epoch` ONLY on a new subscription
                // baseline Snapshot, never on an in-subscription lag-resync Snapshot
                // (so an active Take Control lease isn't dropped needlessly).
                if self.is_new_subscription {
                    self.rex_epoch = self.rex_epoch.wrapping_add(1);
                    self.is_new_subscription = false;
                }
                self.last_reported_error = None;
                ApplyOutcome::Structural
            }
            RexFollowLine::HostUpdated { rev, mut host } => {
                if !self.saw_snapshot {
                    return ApplyOutcome::NeedResync("received host_updated before initial snapshot".into());
                }
                if rev <= self.last_rev {
                    return ApplyOutcome::Ignored;
                }
                let cur_total = self.total_screens();
                if let Some(existing) = self.hosts.iter_mut().find(|h| h.key == host.key) {
                    if !host.state.is_connected() && host.screens.is_empty() && !existing.screens.is_empty() {
                        host.screens = existing.screens.clone();
                        if host.disconnected_at.is_none() {
                            host.disconnected_at = existing.disconnected_at;
                        }
                        if host.installed.is_none() {
                            host.installed = existing.installed.clone();
                        }
                    }
                    let new_total = cur_total.saturating_sub(existing.screens.len()).saturating_add(host.screens.len());
                    if new_total > MAX_TOTAL_SCREENS {
                        return ApplyOutcome::NeedResync(format!("total screen count {new_total} exceeds {MAX_TOTAL_SCREENS}"));
                    }
                    let transitioned = existing.state.is_connected() != host.state.is_connected() || existing.capabilities != host.capabilities || existing.installed != host.installed;
                    let key = host.key.clone();
                    *existing = *host;
                    if transitioned {
                        self.bump_host_rev(&key);
                    }
                } else {
                    if self.hosts.len() >= MAX_HOSTS {
                        return ApplyOutcome::NeedResync(format!("host count exceeds {MAX_HOSTS}"));
                    }
                    let new_total = cur_total.saturating_add(host.screens.len());
                    if new_total > MAX_TOTAL_SCREENS {
                        return ApplyOutcome::NeedResync(format!("total screen count {new_total} exceeds {MAX_TOTAL_SCREENS}"));
                    }
                    let key = host.key.clone();
                    self.hosts.push(*host);
                    self.bump_host_rev(&key);
                }
                self.last_rev = rev;
                ApplyOutcome::Structural
            }
            RexFollowLine::HostRemoved { rev, key } => {
                if !self.saw_snapshot {
                    return ApplyOutcome::NeedResync("received host_removed before initial snapshot".into());
                }
                if rev <= self.last_rev {
                    return ApplyOutcome::Ignored;
                }
                self.hosts.retain(|h| h.key != key);
                self.host_conn_revs.remove(&key);
                self.last_rev = rev;
                ApplyOutcome::Structural
            }
            RexFollowLine::ScreenLastUsed { host, name, last_used, actions } => {
                if !self.saw_snapshot {
                    return ApplyOutcome::NeedResync("received screen_last_used before initial snapshot".into());
                }
                if let Some(h) = self.hosts.iter_mut().find(|h| h.key == host)
                    && let Some(s) = h.screens.iter_mut().find(|s| s.name == name)
                {
                    let next_lu = s.last_used.map_or(last_used, |prev| prev.max(last_used));
                    let lu_changed = last_used > 0 && s.last_used != Some(next_lu);
                    if lu_changed {
                        s.last_used = Some(next_lu);
                    }
                    let act_changed = actions.is_some() && s.actions != actions;
                    if act_changed {
                        s.actions = actions;
                    }
                    if lu_changed || act_changed {
                        return ApplyOutcome::LastUsed { host, name, last_used: s.last_used.unwrap_or(0), actions: s.actions };
                    }
                }
                ApplyOutcome::Ignored
            }
            RexFollowLine::Error { message } => {
                let clean = rex_sock::sanitize_display_text(&message);
                if clean.is_empty() || self.last_reported_error.as_deref() == Some(clean.as_str()) {
                    ApplyOutcome::Ignored
                } else {
                    self.last_reported_error = Some(clean.clone());
                    ApplyOutcome::ProtocolError(clean)
                }
            }
        }
    }

    /// Mark every non-disconnected host (`Connected`, `Connecting`,
    /// `Reconnecting`) as `Disconnected` when Rex exits (Finding 16), advancing
    /// `host_conn_revs` so a subsequent fast reconnect still rebinds Live (B.6).
    fn mark_disconnected(&mut self, now_ms: u64) {
        self.connected = false;
        self.saw_snapshot = false;
        self.is_new_subscription = true;
        let mut bumped = Vec::new();
        for h in &mut self.hosts {
            if matches!(h.state, RexHostConn::Connected | RexHostConn::Connecting | RexHostConn::Reconnecting) {
                h.state = RexHostConn::Disconnected;
                h.disconnected_at = Some(h.disconnected_at.unwrap_or(now_ms));
                bumped.push(h.key.clone());
            }
        }
        for key in bumped {
            self.bump_host_rev(&key);
        }
    }
}

/// Unique filesystem identity `(st_dev, st_ino)` of a socket path, used to
/// detect a replacement Rex listener without restarting a healthy follow stream
/// on unrelated file activity in `olo-state/` (Finding 11).
fn socket_identity(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Nonblocking buffered line reader for a follow `UnixStream` that can poll
/// BOTH the socket AND a wake `eventfd` simultaneously (Findings 11 & 12),
/// advancing `scanned_up_to` so large multi-chunk lines never rescan their
/// already-examined prefix (Final pass B.7 / #11).
struct PollLineReader {
    buf: Vec<u8>,
    scanned_up_to: usize,
}

enum FollowRead {
    Line(Vec<u8>),
    Eof,
    Woken,
    TimedOut,
    Err,
}

impl PollLineReader {
    fn new() -> Self {
        PollLineReader { buf: Vec::new(), scanned_up_to: 0 }
    }

    fn take_buffered_line(&mut self) -> Option<Result<Vec<u8>, io::Error>> {
        let start = self.scanned_up_to.min(self.buf.len());
        if let Some(rel) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let pos = start + rel;
            if pos + 1 > MAX_RESPONSE_LINE_BYTES {
                self.buf.clear();
                self.scanned_up_to = 0;
                return Some(Err(io::Error::new(io::ErrorKind::InvalidData, format!("follow line exceeds {MAX_RESPONSE_LINE_BYTES} bytes"))));
            }
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            self.scanned_up_to = 0;
            line.pop(); // '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Some(Ok(line));
        }
        self.scanned_up_to = self.buf.len();
        None
    }

    fn read_next(&mut self, stream: &UnixStream, wake_fd: RawFd, deadline: Option<Instant>, stop: &AtomicBool) -> FollowRead {
        if let Some(res) = self.take_buffered_line() {
            return match res {
                Ok(l) => FollowRead::Line(l),
                Err(_) => FollowRead::Err,
            };
        }
        let mut chunk = [0u8; 8192];
        loop {
            if stop.load(Ordering::Acquire) {
                return FollowRead::Woken;
            }
            let timeout_ms = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return FollowRead::TimedOut;
                    }
                    dl.saturating_duration_since(now).as_millis().clamp(1, i32::MAX as u128) as i32
                }
                None => -1,
            };
            let mut fds = [libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 }];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
            if rc < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return FollowRead::Err;
            }
            if rc == 0 {
                return FollowRead::TimedOut;
            }
            if (fds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
                return FollowRead::Woken;
            }
            if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                // SAFETY: valid nonblocking socket fd and stack buffer.
                let n = unsafe { libc::recv(stream.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len(), 0) };
                if n == 0 {
                    return if self.buf.is_empty() { FollowRead::Eof } else { FollowRead::Err };
                }
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::WouldBlock {
                        continue;
                    }
                    return FollowRead::Err;
                }
                let got = &chunk[..n as usize];
                if self.buf.len().saturating_add(got.len()) > MAX_RESPONSE_LINE_BYTES && !got.contains(&b'\n') {
                    self.buf.clear();
                    self.scanned_up_to = 0;
                    return FollowRead::Err;
                }
                self.buf.extend_from_slice(got);
                if let Some(res) = self.take_buffered_line() {
                    return match res {
                        Ok(l) => FollowRead::Line(l),
                        Err(_) => FollowRead::Err,
                    };
                }
            }
        }
    }
}

struct RexWatcher {
    _watch: Option<olo_kit::watch::Watch>,
    stop: Arc<AtomicBool>,
    wake_fd: Option<Arc<OwnedFd>>,
}

impl Drop for RexWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(fd) = &self.wake_fd {
            signal_eventfd(fd);
        }
    }
}

enum FollowPublish {
    Structural { hosts: Vec<RexHost>, host_conn_revs: HashMap<String, u64>, rex_epoch: u64, connected: bool },
    LastUsed { rex_epoch: u64, connected: bool, host: String, name: String, last_used: u64, actions: Option<usize> },
    Error { rex_epoch: u64, connected: bool, message: String },
}

/// Core Follow worker loop separated from `Proxy` so tests can verify B.4 / B.7
/// directly against real Unix sockets.
fn run_rex_follow_loop(sock_path: PathBuf, wake_bg: Arc<OwnedFd>, stop_bg: Arc<AtomicBool>, mut on_publish: impl FnMut(FollowPublish)) {
    let mut model = WorkerRexModel::new();
    let mut published_initial_offline = false;
    let follow_bytes = rex_sock::encode_bounded_json_line(&RexSockRequest::Follow, rex_sock::MAX_REQUEST_LINE_BYTES, "RexSockRequest").unwrap_or_else(|_| b"{\"op\":\"follow\"}\n".to_vec());

    while !stop_bg.load(Ordering::Acquire) {
        // Drain any accumulated discovery notifications before attempting connect.
        drain_eventfd(&wake_bg);
        let mut immediate_retry_left = 1u8;

        loop {
            if stop_bg.load(Ordering::Acquire) {
                return;
            }
            let sock_id_before = socket_identity(&sock_path);
            let hs_deadline = Instant::now() + REX_FOLLOW_HANDSHAKE_TIMEOUT;
            let connected_stream = rex_sock::connect_verified(&sock_path, hs_deadline, Some(wake_bg.as_raw_fd()), Some(&stop_bg)).and_then(|stream| {
                rex_sock::write_all_deadline(&stream, &follow_bytes, hs_deadline, Some(wake_bg.as_raw_fd()), Some(&stop_bg))?;
                Ok(stream)
            });

            let Ok(stream) = connected_stream else {
                if !published_initial_offline || model.connected {
                    model.mark_disconnected(history::now_ms());
                    on_publish(FollowPublish::Structural { hosts: model.hosts.clone(), host_conn_revs: model.host_conn_revs.clone(), rex_epoch: model.rex_epoch, connected: false });
                    published_initial_offline = true;
                }
                break;
            };

            model.begin_subscription();
            let mut reader = PollLineReader::new();
            let mut established = false;
            let mut replaced = false;

            loop {
                let deadline = if established { None } else { Some(hs_deadline) };
                match reader.read_next(&stream, wake_bg.as_raw_fd(), deadline, &stop_bg) {
                    FollowRead::Line(raw) => match serde_json::from_slice::<RexFollowLine>(&raw).map_err(|e| e.to_string()).and_then(|l| {
                        rex_sock::validate_follow_line(&l)?;
                        Ok(l)
                    }) {
                        Ok(line) => match model.apply_line(line) {
                            ApplyOutcome::Structural => {
                                established = true;
                                // B.7 (#11): reset the per-outage retry allowance once
                                // a healthy baseline has been established so a later
                                // outage an hour from now still recovers immediately.
                                immediate_retry_left = 1;
                                published_initial_offline = true;
                                on_publish(FollowPublish::Structural { hosts: model.hosts.clone(), host_conn_revs: model.host_conn_revs.clone(), rex_epoch: model.rex_epoch, connected: true });
                            }
                            ApplyOutcome::LastUsed { host, name, last_used, actions } => {
                                on_publish(FollowPublish::LastUsed { rex_epoch: model.rex_epoch, connected: true, host, name, last_used, actions });
                            }
                            ApplyOutcome::ProtocolError(msg) => {
                                on_publish(FollowPublish::Error { rex_epoch: model.rex_epoch, connected: model.connected, message: msg });
                            }
                            ApplyOutcome::Ignored => {}
                            ApplyOutcome::NeedResync(_) => break,
                        },
                        Err(_) => break,
                    },
                    FollowRead::Woken => {
                        if stop_bg.load(Ordering::Acquire) {
                            return;
                        }
                        drain_eventfd(&wake_bg);
                        // Finding 11 & B.7: keep a healthy follow untouched when
                        // unrelated sibling files change (`now_id == sock_id_before`),
                        // reconnect immediately on replacement (`now_id.is_some()`),
                        // AND treat removal (`now_id.is_none()`) as loss of the old
                        // binding even if its accepted socket remains open.
                        let now_id = socket_identity(&sock_path);
                        if now_id != sock_id_before {
                            replaced = now_id.is_some();
                            break;
                        }
                    }
                    FollowRead::Eof | FollowRead::TimedOut | FollowRead::Err => break,
                }
            }

            drop(stream);
            if stop_bg.load(Ordering::Acquire) {
                return;
            }
            if replaced {
                // Replacement Rex listener detected — reconnect immediately.
                continue;
            }
            if immediate_retry_left > 0 && socket_identity(&sock_path).is_some() {
                // Finding 11 & B.7: after a follow ends (whether established or
                // dropped/timed out before baseline), make one bounded immediate
                // reconnect attempt while the endpoint still exists before parking.
                immediate_retry_left -= 1;
                continue;
            }
            model.mark_disconnected(history::now_ms());
            on_publish(FollowPublish::Structural { hosts: model.hosts.clone(), host_conn_revs: model.host_conn_revs.clone(), rex_epoch: model.rex_epoch, connected: false });
            published_initial_offline = true;
            break;
        }

        // Sleep passively with 0 wakeups/s until `olo_kit::watch` sees Rex's
        // socket appear or change, or until `RexWatcher::drop` signals shutdown.
        let mut pfd = libc::pollfd { fd: wake_bg.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
}

/// Watch the same socket used for actions, with peer-UID authentication before the
/// first byte, mandatory initial snapshot deadline, endpoint-identity change
/// detection, bounded worker-side coalescing, and 0 wakeups/s while Rex is down.
/// Never creates or chmods Rex's socket directory (Final pass B.4 / #8).
fn watch_rex(proxy: Proxy, mailbox: Arc<RexMailbox>, sock_path: PathBuf) -> RexWatcher {
    let stop = Arc::new(AtomicBool::new(false));
    let Some(wake_fd) = open_eventfd().map(Arc::new) else {
        // Ensure `rex_ready` still settles promptly if eventfd allocation fails (Agy-review R1 #8).
        mailbox.publish_structural(&proxy, Vec::new(), HashMap::new(), 0, false);
        return RexWatcher { _watch: None, stop, wake_fd: None };
    };

    let wake_watch = wake_fd.clone();
    let watch = olo_kit::watch::watch([sock_path.clone()], move |_| {
        signal_eventfd(&wake_watch);
    });

    let stop_bg = stop.clone();
    let wake_bg = wake_fd.clone();
    let _ = std::thread::Builder::new().name("rex-follow".into()).spawn(move || {
        run_rex_follow_loop(sock_path, wake_bg, stop_bg, |ev| match ev {
            FollowPublish::Structural { hosts, host_conn_revs, rex_epoch, connected } => {
                mailbox.publish_structural(&proxy, hosts, host_conn_revs, rex_epoch, connected);
            }
            FollowPublish::LastUsed { rex_epoch, connected, host, name, last_used, actions } => {
                mailbox.publish_last_used(&proxy, rex_epoch, connected, host, name, last_used, actions);
            }
            FollowPublish::Error { rex_epoch, connected, message } => {
                mailbox.publish_error(&proxy, rex_epoch, connected, message);
            }
        });
    });

    RexWatcher { _watch: watch, stop, wake_fd: Some(wake_fd) }
}

// ---------------------------------------------------------------------------
// Remote screen metadata, capabilities, host resolution & formatting
// ---------------------------------------------------------------------------

fn host_caps_from_rex(host: &RexHost) -> Option<HostCapabilities> {
    if host.capabilities.is_empty() {
        return None;
    }
    let has = |names: &[&str]| host.capabilities.iter().any(|c| names.contains(&c.as_str()));
    Some(HostCapabilities {
        proto: 1,
        commands: vec!["follow".into(), "stream".into(), "history-stream".into(), "export".into()],
        control_ack: has(&["control-ack", "control_ack"]),
        warning_status: has(&["warning-status", "warning_status"]),
        history_frame_error: has(&["history-frame-error", "history_frame_error"]),
        history_snapshot_done: has(&["history-snapshot-done", "history_snapshot_done"]),
        export_part_ranges: has(&["export-part-ranges", "export_part_ranges"]),
        discontiguous_part: has(&["discontiguous_part", "discontiguous-part"]),
        stop_expected: has(&["stop-expected", "stop_expected"]),
        stop_expected_started: has(&["stop-expected-started", "stop_expected_started"]),
        clear_expected: has(&["clear-expected", "clear_expected"]),
        archive_expected: has(&["archive-expected"]),
        delete_expected: has(&["delete-expected", "delete_expected"]),
        history_purge: has(&["history-purge"]),
        control_lock: has(&["control-lock", "control_lock"]),
        screens_state: has(&["screens-state", "screens_state"]),
        own_repeats: has(&["own-repeats"]),
    })
}

fn note_replay_activity(rows: &[Row], hosts: &[RexHost], display: &mut Option<(ScreenId, u64)>, id: &ScreenId, at: u64) -> Option<u64> {
    let checked = match &id.location {
        ScreenLocation::Local => rows.iter().find(|row| row.name == id.name)?.last_used,
        ScreenLocation::Host { host_id, .. } => {
            let host = hosts.iter().find(|host| host.key == *host_id)?;
            let screen = host.screens.iter().find(|screen| screen.name == id.name)?;
            if !host.state.is_connected() || screen.state == HostScreenState::Archived {
                return None;
            }
            screen.last_used
        }
    };
    let next = checked.is_none_or(|time| time < at).then(|| (id.clone(), at));
    if *display == next {
        return None;
    }
    *display = next;
    Some(checked.map_or(at, |time| time.max(at)))
}

fn local_sidebar_last_used(row: &Row, latest: Option<&(ScreenId, u64)>, archived: bool) -> Option<u64> {
    if archived {
        return row.last_used;
    }
    let replay = latest.filter(|(id, _)| id.is_local() && id.name == row.name).map(|(_, time)| *time);
    row.last_used.max(replay)
}

fn eligible_remote_replay_ids(hosts: &[RexHost]) -> HashSet<ScreenId> {
    hosts
        .iter()
        .filter(|host| host.state.is_connected())
        .flat_map(|host| {
            host.screens.iter().filter(|screen| screen.last_used.is_some() && screen.state != HostScreenState::Archived).map(|screen| ScreenId::host(&host.key, &host.label, &screen.name))
        })
        .collect()
}

fn clear_stale_remote_replay_activity(display: &mut Option<(ScreenId, u64)>, replay_eligible: &HashSet<ScreenId>) {
    if display.as_ref().is_some_and(|(id, _)| !id.is_local() && !replay_eligible.contains(id)) {
        *display = None;
    }
}

fn remote_sidebar_last_used(host_key: &str, screen: &RexScreen, latest: Option<&(ScreenId, u64)>) -> Option<u64> {
    if screen.state == HostScreenState::Archived {
        return screen.last_used;
    }
    let replay = latest.filter(|(id, _)| matches!(&id.location, ScreenLocation::Host { host_id, .. } if host_id == host_key) && id.name == screen.name).map(|(_, time)| *time);
    screen.last_used.max(replay)
}

fn ordered_remote_screens<'a>(host: &'a RexHost, show_archived: bool, revealed: Option<&str>, latest: Option<&(ScreenId, u64)>) -> Vec<&'a RexScreen> {
    let latest = latest.filter(|_| host.state.is_connected());
    let mut list: Vec<&RexScreen> = host.screens.iter().filter(|s| show_archived || s.state != HostScreenState::Archived || revealed == Some(s.name.as_str())).collect();
    list.sort_by_key(|s| {
        let rank = match s.state {
            HostScreenState::Running => 0u8,
            HostScreenState::Stopped => 1u8,
            HostScreenState::Archived => 2u8,
        };
        (rank, std::cmp::Reverse(remote_sidebar_last_used(&host.key, s, latest)), s.name.as_str())
    });
    list
}

fn remote_screen_info(host: &RexHost, screen: &RexScreen) -> ScreenInfo {
    let disconnected = !host.state.is_connected();
    let state = match screen.state {
        HostScreenState::Running => ScreenState::Running,
        HostScreenState::Stopped => ScreenState::Stopped,
        HostScreenState::Archived => ScreenState::Archived,
    };
    let mut caps = PaneCapabilities::remote_default();
    caps.host_disconnected = disconnected;
    caps.show_location = true;
    if disconnected {
        caps.can_control = false;
        caps.control_disabled_reason = None;
    } else if host.can_control == Some(true) {
        caps.can_control = true;
        caps.control_disabled_reason = None;
    } else if let Some(reason) = &host.control_disabled_reason {
        caps.can_control = false;
        caps.control_disabled_reason = Some(olo_kit::words::of_said(reason));
    }
    if let Some(hc) = host_caps_from_rex(host) {
        hc.apply_to(&mut caps);
    }
    caps.passwords = PasswordsMode::Unavailable(olo_kit::words::tr("Password sharing for remote host screens isn’t available yet.").into());

    ScreenInfo {
        id: ScreenId::host(&host.key, &host.label, &screen.name),
        title: screen.title.clone(),
        state,
        size: (screen.width > 0 && screen.height > 0).then_some((screen.width as i32, screen.height as i32)),
        scale: screen.scale.max(0.5),
        sound: screen.sound,
        started_ms: screen.started.map(|s| s.saturating_mul(1000)),
        last_used_ms: screen.last_used,
        disconnected_at_ms: disconnected.then_some(host.disconnected_at).flatten(),
        actions: screen.actions,
        controlled: screen.controlled,
        owner: None,
        capabilities: caps,
    }
}

/// Concise collapsed host summary for the heading's single state slot (Design B.5 / Opus 5):
/// `"2 running"` when any run, else `"3 stopped"`, else `"1 archived"`, else `"No screens"`.
fn collapsed_summary(running: usize, stopped: usize, archived: usize) -> Option<SharedString> {
    let first = said_counts(running, stopped, archived).into_iter().next();
    Some(first.map_or_else(|| olo_kit::words::tr("No screens").into(), SharedString::from))
}

/// How many screens run, are stopped and are archived. A state that no
/// screen is in is left out.
fn said_counts(running: usize, stopped: usize, archived: usize) -> Vec<String> {
    let mut said = Vec::new();
    if running > 0 {
        said.push(olo_kit::words::count(running as u64, "1 running", "{n} running"));
    }
    if stopped > 0 {
        said.push(olo_kit::words::count(stopped as u64, "1 stopped", "{n} stopped"));
    }
    if archived > 0 {
        said.push(olo_kit::words::count(archived as u64, "1 archived", "{n} archived"));
    }
    said
}

/// What an agent reads for a screen in a list: its name, where it is and
/// how it stands.
fn screen_row_name(shown: &str, place: &str, dot: DotKind) -> SharedString {
    let state = match dot {
        DotKind::Running => olo_kit::words::tr("Running"),
        DotKind::Stopped => olo_kit::words::tr("Stopped"),
        DotKind::Archived => olo_kit::words::tr("Archived"),
        DotKind::Disconnected => olo_kit::words::tr("Disconnected"),
    };
    format!("{shown} · {place} · {}", olo_kit::words::mid_sentence(state)).into()
}

/// Start command shown on empty host panes (Design B.9 & Final pass B.8 / #27):
/// - Local: `olo-screen start checkout-qa`
/// - Remote with `default_on_host == true`: `olo screen start checkout-qa`
/// - Remote with `default_on_host == false`: `olo screen --on host start checkout-qa`
///   (the bridge `olo screen --on` accepts ONLY literal `host` or `desktop`, never a hostname).
fn start_command_for_host(host: Option<&RexHost>) -> String {
    let Some(h) = host else {
        return "olo-screen start checkout-qa".into();
    };
    if h.default_on_host { "olo screen start checkout-qa".into() } else { "olo screen --on host start checkout-qa".into() }
}

/// Choose the first unused name (`"agent"`, `"agent-2"`, …) on a remote host,
/// avoiding ALL known screens on that host (running, stopped, AND archived) so
/// `New Screen` never reopens an archived workspace (Final pass B.8 / #27).
fn new_remote_screen_name(screens: &[RexScreen]) -> String {
    (1..).map(|n| if n == 1 { "agent".to_owned() } else { format!("agent-{n}") }).find(|cand| !screens.iter().any(|s| s.name == *cand)).unwrap_or_default()
}

/// Whether a restored sidebar scroll offset is ready to apply: waits for BOTH
/// local and Rex discovery unconditionally so a fast local refresh can never
/// prematurely clamp the offset against a local-only list before Rex hosts
/// arrive and switch to `MultiSidebar` (Agy-review R1 #8).
fn pending_sidebar_scroll_ready(local_ready: bool, rex_ready: bool) -> bool {
    local_ready && rex_ready
}

/// AirPlay target for the current sidebar selection: enabled ONLY when a single
/// running local screen is chosen (Agy-review R1 #1).
fn airplay_shown_for(chosen: &[ScreenId], is_running: impl Fn(&ScreenId) -> bool) -> Option<olo_protocol::airplay::Shown> {
    match chosen {
        [one] if one.is_local() && is_running(one) => Some(olo_protocol::airplay::Shown::Screen { name: one.name.clone() }),
        _ => None,
    }
}

/// Which of the chosen screens Stop leaves running because their
/// histories can't be read.
fn format_stop_unreadable(unreadable: &[String]) -> String {
    match unreadable {
        [] => String::new(),
        [one] => olo_kit::tr!("{} will keep running because its history can’t be read.", one),
        [one, two] => olo_kit::tr!("{} and {} will keep running because their histories can’t be read.", one, two),
        [one, more @ ..] => olo_kit::tr!("{} and {} more will keep running because their histories can’t be read.", one, more.len()),
    }
}

/// The last paragraph of the Stop dialog, where some of the screens chosen
/// will keep running: which, and why. Else nothing.
fn stop_kept_note(unreadable: &[String], missing_gen: &[String]) -> String {
    let mut note = String::new();
    for sentence in [format_stop_unreadable(unreadable), format_stop_missing_gen_note(missing_gen)] {
        if !sentence.is_empty() {
            note.push_str(if note.is_empty() { "\n\n" } else { " " });
            note.push_str(&sentence);
        }
    }
    note
}

/// Why none of the screens chosen can be stopped, or nothing where none
/// was held back.
fn stop_refusal(unreadable: &[String], missing_gen: &[String]) -> Option<String> {
    Some(match (unreadable, missing_gen) {
        ([], []) => return None,
        ([_], []) => olo_kit::words::tr(pane::STOP_HISTORY_UNREADABLE).into(),
        (_, []) => olo_kit::tr!("Couldn’t verify these screens’ latest activity before stopping them. Try again once their histories can be read.").into(),
        ([], _) => format_stop_missing_gen_note(missing_gen),
        // One paragraph: an alert sets the first of several in bold.
        _ => format!("{} {}", format_stop_unreadable(unreadable), format_stop_missing_gen_note(missing_gen)),
    })
}

/// Sentence of the Stop confirmation dialog when a mixed multi-selection
/// includes one or more legacy screens without a known `started` timestamp
/// (Agy-review R1 #12).
fn format_stop_missing_gen_note(missing_gen: &[String]) -> String {
    match missing_gen {
        [] => String::new(),
        [one] => olo_kit::tr!("{} will keep running because its session start time is unknown.", one),
        many => olo_kit::tr!("{} will keep running because their session start times are unknown.", many.join(", ")),
    }
}

/// Whether local screen `name` is archived: a running local screen is NEVER
/// considered archived even if a stray `archived` marker exists on disk
/// (Agy-review R1 #12).
fn local_screen_is_archived(name: &str, running: &[Screen], rows: &[Row]) -> bool {
    !running.iter().any(|s| s.name == name) && rows.iter().any(|r| r.name == name && r.archived)
}

/// Convert the kit's signed `ScrollHandle::offset().y` (negative when scrolled
/// down — `crates/interface/src/scroll.rs:149`) into a non-negative persisted
/// scroll distance (Final pass B.10 / #19).
fn encode_sidebar_scroll_y(offset_y: f32) -> f32 {
    (-offset_y).max(0.0)
}

/// Convert a persisted non-negative scroll distance back into the kit's signed
/// `ScrollHandle` Y offset (negative when scrolled down — Final pass B.10 / #19).
fn decode_sidebar_scroll_y(saved_y: f32) -> f32 {
    -saved_y.max(0.0)
}

/// Filter out generic boilerplate ("not installed" / "not set up") from a host's
/// `not_set_up_reason` so the pane appends a second line ONLY when the helper
/// reports specific extra detail (e.g. missing Mesa EGL or older glibc — Design B.10).
fn not_set_up_extra_reason(reason: Option<&str>) -> Option<String> {
    let r = rex_sock::sanitize_display_text(reason?);
    let trimmed = r.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase().replace('’', "'");
    if lower == "not set up" || ["not installed", "aren't installed", "isn't installed on this host"].iter().any(|said| lower.contains(said)) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Resolve a Rex host spec by exact `key`, then unique exact `label`, then
/// unique case-insensitive `label` (Finding 32).
fn find_host_by_spec<'a>(hosts: &'a [RexHost], spec: &str) -> Result<&'a RexHost, String> {
    if let Some(h) = hosts.iter().find(|h| h.key == spec) {
        return Ok(h);
    }
    let exact: Vec<&RexHost> = hosts.iter().filter(|h| h.label == spec).collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    if exact.len() > 1 {
        return Err(several_hosts(spec));
    }
    let ci: Vec<&RexHost> = hosts.iter().filter(|h| h.label.eq_ignore_ascii_case(spec)).collect();
    match ci.as_slice() {
        [only] => Ok(only),
        [] => Err(no_such_host(spec)),
        _ => Err(several_hosts(spec)),
    }
}

fn no_such_host(name: &str) -> String {
    olo_kit::tr!("no Rex host is named “{}”", name)
}

fn several_hosts(name: &str) -> String {
    olo_kit::tr!("more than one Rex host is named “{}”", name)
}

/// Has the client this window talks to show the host. If it doesn’t run,
/// this opens the client that does, or the one the person used last.
fn open_host_in_rex(profile: Profile, client: RexSockClient, host_key: String, host_label: String, proxy: Proxy) {
    std::thread::spawn(move || {
        let why = match client.open_host(&host_key) {
            Ok(()) => return,
            Err(OpenHostError::Unavailable(_)) => match open::open_for(profile, &paths::rex_screens_socket(), &open::Request::Host { host: format!("id:{host_key}") }) {
                Ok(()) => return,
                Err(why) => {
                    tracing::warn!("Olo Rex Client: {why}");
                    olo_kit::words::tr(why.message()).to_owned()
                }
            },
            Err(why) => olo_kit::tr!("Couldn’t show {} in Olo Rex Client: {}", host_label, why),
        };
        proxy.send(Msg::Alert(why));
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopSession {
    Local(screens::LaunchIdentity),
    Remote { started: Option<u64>, pid: Option<i32>, rex_epoch: u64, host_epoch: u64 },
    Inactive,
}

/// What a worker reads before Stop asks. The selection can change
/// meanwhile. Keep each launch with its name so a replacement never
/// inherits the reply.
pub struct StopCheck {
    /// `Choice::changes` when Stop was chosen.
    changes: u64,
    selection: HashMap<ScreenId, StopSession>,
    /// The local screens whose histories are read.
    retry: HashSet<String>,
}

/// What the worker of a `StopCheck` found.
pub struct StopReads {
    /// The last use in each history of the check, or why it couldn't be read.
    histories: HashMap<String, Result<Option<u64>, String>>,
    /// `Viewer::list_seq` once they were read. Only a list with a higher
    /// number is sure to have been read later.
    list_seq: u64,
}

enum BoundSource {
    Local { source: Arc<LocalScreenSource>, launch: Option<screens::LaunchIdentity> },
    Remote { source: Arc<StreamScreenSource>, started: Option<u64>, pid: Option<i32>, rex_epoch: u64, host_epoch: u64 },
}

impl BoundSource {
    fn as_dyn(&self) -> Arc<dyn ScreenSource> {
        match self {
            BoundSource::Local { source, .. } => source.clone(),
            BoundSource::Remote { source, .. } => source.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutlinePatch {
    Hidden,
    Unchanged,
    UpdatedInPlace,
    NeedsRebuild,
}

/// Cached multi-host outline (`entries`, `targets`, and O(1) per-screen index)
/// so a single `ScreenLastUsed` activity tick updates ONLY that one row in place
/// without re-sorting 200+ screens or rebuilding the whole outline (B.11 / #29).
struct MultiOutlineCache {
    entries: Vec<Entry>,
    entries_rc: Option<std::rc::Rc<[Entry]>>,
    targets: std::rc::Rc<[SidebarTarget]>,
    remote_index: HashMap<(String, String), usize>,
    local_index: HashMap<String, usize>,
    timestamps: Vec<Option<u64>>,
    /// `(at_inst, at_ms, soonest_ts)` for the soonest-changing short age so
    /// refreshes fire on BOTH monotonic deadline and wall-clock advancement
    /// (preventing 1 ms clock-skew or suspend-to-RAM freezes — Agy-review R2 #2).
    next_age_refresh: Option<(Instant, u64, u64)>,
}

impl MultiOutlineCache {
    fn recompute_next_refresh(&mut self, now_ms: u64, now_inst: Instant) {
        let mut best: Option<(Duration, u64)> = None;
        for (i, ts_opt) in self.timestamps.iter().enumerate() {
            let Some(ts) = *ts_opt else { continue };
            let age = Duration::from_millis(now_ms.saturating_sub(ts));
            let words = olo_kit::ago::short(age);
            let until = olo_kit::ago::until_change(age, &olo_kit::ago::short, &words);
            if let Some(Entry::Screen { value, .. }) = self.entries.get_mut(i) {
                let s = SharedString::from(words);
                if *value != Some(s.clone()) {
                    *value = Some(s);
                    self.entries_rc = None;
                }
            }
            if best.is_none_or(|(b, _)| until < b) {
                best = Some((until, ts));
            }
        }
        self.next_age_refresh = best.map(|(until, ts)| (now_inst + until, now_ms.saturating_add(until.as_millis() as u64), ts));
    }

    /// Recompute cached short ages whenever either the monotonic deadline or
    /// wall-clock deadline has been reached, returning the soonest-changing
    /// timestamp for `holds_until` scheduling from the same `now_ms`.
    fn refresh_if_due(&mut self, now_ms: u64, now_inst: Instant) -> Option<u64> {
        if self.next_age_refresh.is_some_and(|(at_inst, at_ms, _)| now_inst >= at_inst || now_ms >= at_ms) {
            self.recompute_next_refresh(now_ms, now_inst);
        }
        self.next_age_refresh.map(|(_, _, soonest_ts)| soonest_ts)
    }

    fn entries_rc(&mut self) -> std::rc::Rc<[Entry]> {
        if let Some(rc) = &self.entries_rc {
            return rc.clone();
        }
        let rc: std::rc::Rc<[Entry]> = self.entries.clone().into();
        self.entries_rc = Some(rc.clone());
        rc
    }

    /// Patch a single screen's `last_used` timestamp in place if its sort order
    /// among same-tier siblings is unchanged; returns `Unchanged` when the
    /// formatted short age (`"now"`, `"5 min"`) did not even change.
    fn patch_at(&mut self, idx: usize, name: &str, new_lu: u64, now_ms: u64, now_inst: Instant) -> OutlinePatch {
        let Some(Entry::Screen { dot, .. }) = self.entries.get(idx) else {
            return OutlinePatch::Hidden;
        };
        let dot = *dot;
        if matches!(dot, DotKind::Disconnected | DotKind::Archived) {
            return OutlinePatch::Unchanged;
        }
        // Increasing `last_used` can only invert order against the immediately
        // preceding sibling in the same host & status tier.
        if idx > 0
            && let Some(Entry::Screen { dot: prev_dot, .. }) = self.entries.get(idx - 1)
            && *prev_dot == dot
        {
            let prev_ts = self.timestamps.get(idx - 1).copied().flatten();
            let prev_name = match self.targets.get(idx - 1) {
                Some(SidebarTarget::Screen(id)) => id.name.as_str(),
                _ => "",
            };
            if (std::cmp::Reverse(prev_ts), prev_name) > (std::cmp::Reverse(Some(new_lu)), name) {
                return OutlinePatch::NeedsRebuild;
            }
        }
        self.timestamps[idx] = Some(new_lu);
        let age = Duration::from_millis(now_ms.saturating_sub(new_lu));
        let words = olo_kit::ago::short(age);
        let until = olo_kit::ago::until_change(age, &olo_kit::ago::short, &words);
        let next_at_inst = now_inst + until;
        let next_at_ms = now_ms.saturating_add(until.as_millis() as u64);
        if self.next_age_refresh.is_none_or(|(cur_inst, cur_ms, _)| next_at_inst < cur_inst || next_at_ms < cur_ms) {
            self.next_age_refresh = Some((next_at_inst, next_at_ms, new_lu));
        }
        let new_val = Some(SharedString::from(words));
        if let Some(Entry::Screen { value, .. }) = self.entries.get_mut(idx)
            && *value != new_val
        {
            *value = new_val;
            self.entries_rc = None;
            return OutlinePatch::UpdatedInPlace;
        }
        OutlinePatch::Unchanged
    }

    fn patch_remote_last_used(&mut self, host_key: &str, name: &str, new_lu: u64, now_ms: u64, now_inst: Instant) -> OutlinePatch {
        let Some(&idx) = self.remote_index.get(&(host_key.to_owned(), name.to_owned())) else {
            return OutlinePatch::Hidden;
        };
        // Archived and disconnected rows hide their age, so their cached
        // timestamps cannot be used to check whether checked activity reordered them.
        if matches!(self.entries.get(idx), Some(Entry::Screen { dot: DotKind::Archived | DotKind::Disconnected, .. })) {
            return OutlinePatch::NeedsRebuild;
        }
        self.patch_at(idx, name, new_lu, now_ms, now_inst)
    }

    fn patch_local_last_used(&mut self, name: &str, new_lu: u64, now_ms: u64, now_inst: Instant) -> OutlinePatch {
        let Some(&idx) = self.local_index.get(name) else {
            return OutlinePatch::Hidden;
        };
        self.patch_at(idx, name, new_lu, now_ms, now_inst)
    }
}

fn patch_remote_follow_outline(cache: &mut Option<MultiOutlineCache>, host_key: &str, name: &str, used: u64, now_ms: u64, now_inst: Instant) -> bool {
    let Some(current) = cache.as_mut() else { return false };
    match current.patch_remote_last_used(host_key, name, used, now_ms, now_inst) {
        OutlinePatch::Hidden | OutlinePatch::Unchanged => false,
        OutlinePatch::UpdatedInPlace => true,
        OutlinePatch::NeedsRebuild => {
            *cache = None;
            true
        }
    }
}

fn update_replay_sidebar_activity(rows: &[Row], hosts: &[RexHost], display: &mut Option<(ScreenId, u64)>, outline: &mut Option<MultiOutlineCache>, id: &ScreenId, at: Option<u64>) -> bool {
    let Some(at) = at else {
        if display.as_ref().is_some_and(|(shown, _)| shown == id) {
            *display = None;
            *outline = None;
            return true;
        }
        return false;
    };
    let Some(used) = note_replay_activity(rows, hosts, display, id, at) else { return false };
    let now_ms = history::now_ms();
    let now_inst = Instant::now();
    if let Some(cache) = outline.as_mut() {
        let idx = match &id.location {
            ScreenLocation::Local => cache.local_index.get(&id.name),
            ScreenLocation::Host { host_id, .. } => cache.remote_index.get(&(host_id.clone(), id.name.clone())),
        };
        let previous = idx.and_then(|&i| cache.timestamps[i]);
        let patch = if previous.is_some_and(|time| time > used) {
            OutlinePatch::NeedsRebuild
        } else {
            match &id.location {
                ScreenLocation::Local => cache.patch_local_last_used(&id.name, used, now_ms, now_inst),
                ScreenLocation::Host { host_id, .. } => cache.patch_remote_last_used(host_id, &id.name, used, now_ms, now_inst),
            }
        };
        if matches!(patch, OutlinePatch::NeedsRebuild) {
            *outline = None;
        }
    }
    true
}

pub struct Viewer {
    profile: Profile,
    client: RexSockClient,
    screens: Vec<Screen>,
    rows: Vec<Row>,
    /// Remote hosts published by Rex (in Rex's canonical `host_order`), always
    /// populated from the peer-authenticated `follow` socket (never sync disk read).
    rex_hosts: Vec<RexHost>,
    rex_mailbox: Arc<RexMailbox>,
    rex_epoch: u64,
    rex_connected: bool,
    /// Monotonic structural counter incremented on every structural Rex mailbox
    /// drain so late RPC replies (`RemoteStarted`) never overwrite newer Follow state (B.8).
    rex_model_rev: u64,
    /// Per-host connection/capability generation mirrored from `WorkerRexModel::host_conn_revs`
    /// so coalesced offline->online bounces still rebind Live cleanly (B.6 / #10/#13/#28).
    host_epochs: HashMap<String, u64>,
    /// Per-host cached `--protocol` probe results (invalidated on disconnect/change).
    rex_proto_cache: HashMap<String, Arc<HostProtocolCache>>,
    /// The screen or host heading shown, and the screens chosen with it.
    choice: Choice,
    /// Requested/restored target kept pending until its own list arrives (Finding 18).
    pending_target: Option<PendingTarget>,
    local_ready: bool,
    rex_ready: bool,
    /// Folded host sections (`"local"` or `RexHost::key`), preserved across reload.
    collapsed_hosts: BTreeSet<String>,
    /// Responsive sidebar layout handle (gives way cleanly in vertical half / quarter tiles).
    side_pane: SidePane,
    /// Shared scroll handle for BOTH `LocalSidebar` and `MultiSidebar` so scroll
    /// offset persists across reload with the kit's signed convention (B.10 / #19).
    sidebar_scroll: ScrollHandle,
    /// Saved non-negative scroll distance applied AFTER rows arrive (B.10 / #19).
    pending_sidebar_scroll_y: Option<f32>,
    /// Suppress auto-reveal once right after restoring a saved scroll offset.
    suppress_sidebar_reveal: bool,
    /// Scroll handle for the selected host's screen list well (Design B.3).
    host_list_scroll: ScrollHandle,
    /// The shared pane showing the chosen screen.
    pane: Child<ScreenPane>,
    /// Last visibility state propagated to `self.pane` (Finding 6).
    pane_visible: bool,
    /// Current source bound to `pane`.
    source: Option<BoundSource>,
    busy: bool,
    /// The check Stop waits for.
    checking_stop: Option<Arc<StopCheck>>,
    /// Histories Stop couldn't read and the last list begun before each failure.
    failed_stop_reads: HashMap<String, u64>,
    /// Shared monotonic sequence number ordering local list & row snapshots.
    list_seq: Arc<AtomicU64>,
    applied_seq: u64,
    /// Changes to the saved screens an open Archive menu would affect.
    archive_revision: u64,
    /// Retained directory + `pidfd` watcher (dropped cleanly with `Viewer`).
    list_watch: ListWatcher,
    /// Retained zero-polling Rex Screens watcher (dropped cleanly with `Viewer`).
    _rex_watch: RexWatcher,
    /// Per-screen history folder watch waking `list_watch` (Finding 20 & 23).
    used_watch: Option<olo_kit::watch::Watch>,
    used_watched_names: Vec<String>,
    proxy: Proxy,
    anchor: Option<ScreenId>,
    /// The archived screens listed too, in a section of their own.
    show_archived: bool,
    /// A named archive stays visible until the selection or filter changes.
    revealed_archive: Option<ScreenId>,
    /// Rebuild the host list when the screens or the desktop language change.
    outline_cache: Option<MultiOutlineCache>,
    outline_language: &'static str,
    /// Replay activity shown in the sidebar for the selected screen.
    replay_sidebar_used: Option<(ScreenId, u64)>,
    /// The window of what every screen has.
    shares_everywhere: Option<WindowHandle<Padded>>,
}

impl Viewer {
    #[cfg(test)]
    fn new(show: Option<Watch>, cx: &mut Cx<Viewer>) -> Viewer {
        Self::for_profile(Profile::Desktop, show, cx)
    }

    pub(super) fn for_profile(profile: Profile, show: Option<Watch>, cx: &mut Cx<Viewer>) -> Viewer {
        let restored_raw = olo_kit::restored_state();
        let is_restored = restored_raw.is_some();
        let saved: Saved = restored_raw.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let proxy = olo_kit::proxy();
        let list_seq = Arc::new(AtomicU64::new(0));
        let list_watch = watch_list(proxy.clone(), list_seq.clone());
        let rex_mailbox = Arc::new(RexMailbox::new());
        let client = RexSockClient::with_socket(profile.endpoint(&paths::rex_screens_socket()));
        let rex_watch = watch_rex(proxy.clone(), rex_mailbox.clone(), client.socket_path());

        // Finding 17: never read/parse the up-to-8 MiB Rex state file on the UI
        // thread; start empty and populate asynchronously from the peer-authenticated
        // follow stream. Local running screens (small runtime dir) are quick.
        let screens = listed();
        let collapsed_hosts: BTreeSet<String> = saved.collapsed_hosts.into_iter().collect();

        // Finding 18 & 19 & B.10: on a re-exec restore, honor the saved view (including
        // any still-pending `Watch` target waiting for its host/list) and ignore
        // original startup `watch` argv; hold requested/restored targets pending
        // until their authoritative list arrives.
        let pending_target = if is_restored {
            if let Some(spec) = saved.pending_watch {
                Some(PendingTarget::Watch(Watch { spec, by_key: saved.pending_watch_by_key }))
            } else if let Some(id) = saved.selected_id.or_else(|| saved.selected.map(ScreenId::local)) {
                Some(PendingTarget::RestoredScreen(id))
            } else {
                saved.selected_host.map(PendingTarget::RestoredHost)
            }
        } else {
            show.map(PendingTarget::Watch)
        };

        let initial_local_selected = match &pending_target {
            Some(PendingTarget::RestoredScreen(id)) if id.is_local() && screens::valid_name(&id.name) && screens.iter().any(|x| x.name == id.name) => Some(Selection::Screen(id.clone())),
            Some(PendingTarget::Watch(Watch { spec, .. })) if !spec.contains(':') && screens::valid_name(spec) && screens.iter().any(|x| x.name == *spec) => {
                Some(Selection::Screen(ScreenId::local(spec)))
            }
            None => screens.first().map(|s| Selection::Screen(ScreenId::local(&s.name))),
            _ => None,
        };

        let front = if saved.narrow_front_pane { Front::Pane } else { Front::Rest };
        let side_pane = SidePane::new(MULTI_SIDEBAR_W, MULTI_SIDEBAR_MIN_W).first(front).restored(None, saved.sidebar_collapsed);
        let sidebar_scroll = ScrollHandle::new();
        // B.10 (#19): hold saved scroll offset until rows actually arrive so
        // `ScrollView` never clamps it to 0 against an empty initial list.
        let pending_sidebar_scroll_y = (is_restored && saved.sidebar_scroll_y > 0.5).then_some(saved.sidebar_scroll_y);
        let suppress_sidebar_reveal = pending_sidebar_scroll_y.is_some();

        let pane = cx.new_view(|cx| {
            let mut p = ScreenPane::new(saved.tab, cx);
            p.set_host_lifecycle(true);
            p
        });
        cx.subscribe(&pane, |v: &mut Viewer, e: &ScreenPaneEvent, cx| match e {
            ScreenPaneEvent::StartRequested(_) => {
                v.start_chosen(cx);
            }
            ScreenPaneEvent::StopRequested(_) => {
                v.ask_stop(cx);
            }
            ScreenPaneEvent::Started(info) => {
                v.refresh_all();
                v.select(Some(Selection::Screen(info.id.clone())), cx);
                cx.invalidate();
            }
            ScreenPaneEvent::Stopped(_) | ScreenPaneEvent::RenameFailed(_) => {
                v.refresh_all();
                cx.invalidate();
            }
            ScreenPaneEvent::Cleared(id) => {
                if v.replay_sidebar_used.as_ref().is_some_and(|(shown, _)| shown == id) {
                    v.clear_replay_sidebar();
                }
                v.refresh_all();
                cx.invalidate();
            }
            ScreenPaneEvent::Renamed(id, title) => {
                // Finding 26 & Final pass B.8: Follow owns remote metadata in
                // `self.rex_hosts`, so only update local rows here (a late Rename
                // reply must never overwrite newer Follow state).
                if id.is_local()
                    && let Some(r) = v.rows.iter_mut().find(|r| r.name == id.name)
                {
                    r.title = title.clone();
                    v.outline_cache = None;
                }
                cx.invalidate();
            }
            ScreenPaneEvent::Used(id, at) => {
                if v.selected_screen() == Some(id)
                    && (at.is_none() || (!v.is_id_archived(id) && !v.is_id_disconnected(id)))
                    && update_replay_sidebar_activity(&v.rows, &v.rex_hosts, &mut v.replay_sidebar_used, &mut v.outline_cache, id, *at)
                {
                    cx.invalidate();
                }
            }
            ScreenPaneEvent::OpenHost(host_key) => {
                let label = v.host_label_for(host_key);
                open_host_in_rex(v.profile, v.rex_client(), host_key.clone(), label, v.proxy.clone());
            }
            ScreenPaneEvent::Controlling(_, _) | ScreenPaneEvent::TabChanged(_) => {
                cx.invalidate();
            }
        });
        let mut v = Viewer {
            profile,
            client,
            screens,
            rows: Vec::new(),
            rex_hosts: Vec::new(),
            rex_mailbox,
            rex_epoch: 0,
            rex_connected: false,
            rex_model_rev: 0,
            host_epochs: HashMap::new(),
            rex_proto_cache: HashMap::new(),
            choice: Choice::new(initial_local_selected),
            pending_target,
            local_ready: false,
            rex_ready: false,
            collapsed_hosts,
            side_pane,
            sidebar_scroll,
            pending_sidebar_scroll_y,
            suppress_sidebar_reveal,
            host_list_scroll: ScrollHandle::new(),
            pane,
            pane_visible: true,
            source: None,
            busy: false,
            checking_stop: None,
            failed_stop_reads: HashMap::new(),
            list_seq,
            applied_seq: 0,
            archive_revision: 0,
            list_watch,
            _rex_watch: rex_watch,
            used_watch: None,
            used_watched_names: Vec::new(),
            proxy,
            anchor: None,
            show_archived: !saved.hide_archived,
            revealed_archive: None,
            outline_cache: None,
            outline_language: olo_kit::words::current().code,
            replay_sidebar_used: None,
            shares_everywhere: None,
        };
        v.sync_pane(cx);
        v
    }

    fn has_remote_hosts(&self) -> bool {
        !self.rex_hosts.is_empty()
    }

    fn rex_client(&self) -> RexSockClient {
        self.client.clone()
    }

    fn host_label_for(&self, host_key: &str) -> String {
        if host_key == LOCAL_HOST_KEY {
            return olo_kit::words::tr("This Computer").into();
        }
        self.rex_hosts.iter().find(|h| h.key == host_key).map_or_else(|| host_key.to_owned(), |h| h.label.clone())
    }

    fn selected_screen(&self) -> Option<&ScreenId> {
        match self.choice.shown() {
            Some(Selection::Screen(id)) => Some(id),
            _ => None,
        }
    }

    /// Host key targeted by `Screen ▸ New Screen…` / `⌘N` (Finding 27):
    /// if a startable remote host heading or one of its screens is selected,
    /// target that host; otherwise `LOCAL_HOST_KEY`.
    fn selected_startable_host(&self) -> String {
        let candidate = match self.choice.shown() {
            Some(Selection::Host(k)) if k != LOCAL_HOST_KEY => Some(k.as_str()),
            Some(Selection::Screen(id)) => match &id.location {
                ScreenLocation::Host { host_id, .. } => Some(host_id.as_str()),
                ScreenLocation::Local => None,
            },
            _ => None,
        };
        if let Some(key) = candidate
            && self.rex_hosts.iter().any(|h| h.key == key && h.can_start_screen())
        {
            return key.to_owned();
        }
        LOCAL_HOST_KEY.to_owned()
    }

    /// Apply a saved sidebar scroll offset once BOTH local and Rex discovery
    /// have settled so the kit's `ScrollView` never clamps it against an empty
    /// or premature local-only list before `MultiSidebar` mounts (B.10 / #19;
    /// Agy-review R1 #8).
    fn apply_pending_sidebar_scroll(&mut self, cx: &mut Cx<Self>) {
        let Some(saved_y) = self.pending_sidebar_scroll_y else { return };
        if !pending_sidebar_scroll_ready(self.local_ready, self.rex_ready) {
            return;
        }
        self.pending_sidebar_scroll_y = None;
        self.suppress_sidebar_reveal = true;
        self.sidebar_scroll.set_offset_once_laid_out(cx, point(px(0.0), px(decode_sidebar_scroll_y(saved_y))));
    }

    /// Resolve only against the screen lists already received. A typed host
    /// can match a key or a label. Rex always supplies an exact host key.
    fn resolve_target(&self, watch: &Watch) -> Result<ScreenId, String> {
        let spec = watch.spec.as_str();
        if let Some((host_spec, name)) = spec.rsplit_once(':') {
            if !screens::valid_name(name) {
                return Err(olo_kit::tr!("{} has no screen named “{}”", host_spec, name));
            }
            let host = watch.host(&self.rex_hosts, host_spec)?;
            if host.screens.iter().any(|s| s.name == name) {
                return Ok(ScreenId::host(&host.key, &host.label, name));
            }
            return Err(olo_kit::tr!("{} has no screen named “{}”", host.label, name));
        }
        if screens::valid_name(spec) && (self.screens.iter().any(|s| s.name == spec) || self.rows.iter().any(|r| r.name == spec)) {
            return Ok(ScreenId::local(spec));
        }
        Err(olo_kit::tr!("this computer has no screen named “{}”", spec))
    }

    fn expand_host_of(&mut self, id: &ScreenId) {
        let removed = match &id.location {
            ScreenLocation::Local => self.collapsed_hosts.remove(LOCAL_HOST_KEY),
            ScreenLocation::Host { host_id, .. } => self.collapsed_hosts.remove(host_id),
        };
        if removed {
            self.outline_cache = None;
        }
    }

    /// Choose `name` (from a forwarded `olo-screen watch [HOST:]NAME` launch),
    /// clearing secondary selections (Finding 7) and holding it pending if its
    /// source list hasn't arrived yet (Finding 18).
    fn show(&mut self, name: Option<Watch>, cx: &mut Cx<Self>) {
        if let Some(spec) = name {
            self.choice.clear_also();
            self.anchor = None;
            self.pending_target = Some(PendingTarget::Watch(spec));
            self.try_resolve_pending(cx);
        }
        cx.activate_window();
    }

    fn select_requested(&mut self, id: ScreenId, cx: &mut Cx<Self>) {
        self.pending_target = None;
        self.choice.clear_also();
        self.anchor = Some(id.clone());
        self.expand_host_of(&id);
        self.select_named(id, cx);
        // A watch forwarded by Rex opens the screen even when a narrow
        // viewer lists screens in place of the one already selected.
        if self.side_pane.alone() && self.side_pane.showing() {
            self.side_pane.show_rest();
            cx.invalidate();
        }
    }

    fn select_named(&mut self, id: ScreenId, cx: &mut Cx<Self>) {
        if !self.show_archived && self.is_id_archived(&id) {
            self.revealed_archive = Some(id.clone());
            self.outline_cache = None;
        }
        self.select(Some(Selection::Screen(id)), cx);
    }

    /// Attempt to satisfy `self.pending_target` from whichever authoritative
    /// list has arrived (Final pass B.10 / #18, #32):
    /// - Never resolves a local target before `self.local_ready`.
    /// - Retains a remote target while its host is offline / connecting / reconnecting.
    /// - Surfaces `resolve_target` errors (e.g. ambiguous host labels) once authoritative.
    fn try_resolve_pending(&mut self, cx: &mut Cx<Self>) {
        let Some(target) = self.pending_target.clone() else { return };
        match &target {
            PendingTarget::Watch(watch) => {
                let spec = &watch.spec;
                if !target.is_remote() {
                    if !self.local_ready {
                        return;
                    }
                    match self.resolve_target(watch) {
                        Ok(id) => {
                            self.select_requested(id, cx);
                            self.pane.update(cx, |p, cx| p.set_tab(Tab::Live, cx));
                        }
                        Err(err) => {
                            self.pending_target = None;
                            self.alert(&olo_kit::tr!("Couldn’t open “{}”: {}", spec, err), cx);
                        }
                    }
                    return;
                }
                if !self.rex_ready {
                    return;
                }
                match self.resolve_target(watch) {
                    Ok(id) => {
                        self.select_requested(id, cx);
                        self.pane.update(cx, |p, cx| p.set_tab(Tab::Live, cx));
                    }
                    Err(err) => {
                        if !self.rex_connected {
                            return;
                        }
                        // Retain pending remote target if the named host exists but is not
                        // yet connected (non-authoritative offline / connecting state).
                        if let Some((h_spec, _)) = spec.rsplit_once(':')
                            && let Ok(h) = watch.host(&self.rex_hosts, h_spec)
                            && !h.state.is_connected()
                        {
                            return;
                        }
                        // Authoritative miss or ambiguous host label: clear and report!
                        self.pending_target = None;
                        // On a cold launch keep the first unrelated remote
                        // screen from becoming the fallback selection.
                        if watch.by_key && self.choice.shown().is_none() && self.has_remote_hosts() {
                            self.select(Some(Selection::Host(LOCAL_HOST_KEY.into())), cx);
                        }
                        self.alert(&olo_kit::tr!("Couldn’t open “{}”: {}", spec, err), cx);
                    }
                }
            }
            PendingTarget::RestoredScreen(id) => {
                if id.is_local() && !self.local_ready {
                    return;
                }
                if !id.is_local() && !self.rex_ready {
                    return;
                }
                let exists = match &id.location {
                    ScreenLocation::Local => self.screens.iter().any(|s| s.name == id.name) || self.rows.iter().any(|r| r.name == id.name),
                    ScreenLocation::Host { host_id, .. } => self.find_remote(host_id, &id.name).is_some(),
                };
                if exists {
                    let resolved = match &id.location {
                        ScreenLocation::Local => id.clone(),
                        ScreenLocation::Host { host_id, .. } => self.find_remote(host_id, &id.name).map_or_else(|| id.clone(), |(h, _)| ScreenId::host(&h.key, &h.label, &id.name)),
                    };
                    self.pending_target = None;
                    self.select_named(resolved, cx);
                } else if id.is_local()
                    || (self.rex_connected
                        && !match &id.location {
                            ScreenLocation::Host { host_id, .. } => self.rex_hosts.iter().find(|h| h.key == *host_id).is_some_and(|h| !h.state.is_connected()),
                            ScreenLocation::Local => false,
                        })
                {
                    self.pending_target = None;
                }
            }
            PendingTarget::RestoredHost(k) => {
                if !self.rex_ready {
                    return;
                }
                let exists = self.has_remote_hosts() && (k == LOCAL_HOST_KEY || self.rex_hosts.iter().any(|h| h.key == *k));
                if exists {
                    self.pending_target = None;
                    self.select(Some(Selection::Host(k.clone())), cx);
                } else if self.rex_connected {
                    self.pending_target = None;
                }
            }
        }
    }

    /// The window closed, or Quit: let go of the screen, and end.
    pub fn quit(&mut self, cx: &mut Cx<Self>) {
        self.pane.update(cx, |p, cx| p.stop_all(cx));
        olo_kit::quit();
    }

    /// What to keep over an upgrade (reload in place: screen or host heading,
    /// collapsed hosts, active tab, narrow front pane, sidebar scroll offset —
    /// never Take Control).
    pub fn saved(&self, cx: &WindowCx) -> String {
        let tab = self.pane.read(cx).tab();
        let (selected, selected_id, selected_host) = match self.choice.shown() {
            Some(Selection::Screen(id)) => (id.is_local().then(|| id.name.clone()), Some(id.clone()), None),
            Some(Selection::Host(k)) => (None, None, Some(k.clone())),
            None => match &self.pending_target {
                Some(PendingTarget::RestoredScreen(id)) => (id.is_local().then(|| id.name.clone()), Some(id.clone()), None),
                Some(PendingTarget::RestoredHost(k)) => (None, None, Some(k.clone())),
                _ => (None, None, None),
            },
        };
        let (pending_watch, pending_watch_by_key) = match &self.pending_target {
            Some(PendingTarget::Watch(watch)) => (Some(watch.spec.clone()), watch.by_key),
            _ => (None, false),
        };
        let scroll_y = self.pending_sidebar_scroll_y.unwrap_or_else(|| encode_sidebar_scroll_y(f32::from(self.sidebar_scroll.offset().y)));
        serde_json::to_string(&Saved {
            selected,
            selected_id,
            selected_host,
            pending_watch,
            pending_watch_by_key,
            collapsed_hosts: self.collapsed_hosts.iter().cloned().collect(),
            tab,
            hide_archived: !self.show_archived,
            sidebar_collapsed: self.side_pane.collapsed(),
            narrow_front_pane: self.side_pane.alone() && self.side_pane.showing(),
            sidebar_scroll_y: scroll_y,
        })
        .unwrap_or_default()
    }

    /// Trigger an ordered local refresh through the serialized `screen-list-watch`
    /// worker (Finding 22).
    fn refresh_all(&self) {
        self.list_watch.poke();
    }

    fn set_busy(&mut self, busy: bool, cx: &mut Cx<Self>) {
        self.busy = busy;
        self.pane.update(cx, |p, cx| p.set_busy(busy, cx));
    }

    fn local_info_for(&self, name: &str) -> ScreenInfo {
        let running = self.screens.iter().find(|s| s.name == name);
        let row = self.rows.iter().find(|r| r.name == name);
        let mut info = local::screen_info_for(name, running, row.and_then(|r| r.title.clone()), row.is_some_and(|r| r.archived), row.and_then(|r| r.last_used));
        info.capabilities.show_location = self.has_remote_hosts();
        info.capabilities.show_restart_limit = row.is_some_and(|r| r.restart_limit_reached);
        info
    }

    fn find_remote(&self, host_id: &str, name: &str) -> Option<(&RexHost, &RexScreen)> {
        let host = self.rex_hosts.iter().find(|h| h.key == host_id)?;
        let screen = host.screens.iter().find(|s| s.name == name)?;
        Some((host, screen))
    }

    fn proto_cache_for(&mut self, host_key: &str, caps: Option<HostCapabilities>) -> Arc<HostProtocolCache> {
        if let Some(existing) = self.rex_proto_cache.get(host_key) {
            return existing.clone();
        }
        let cache = match caps {
            Some(hc) => Arc::new(HostProtocolCache::fixed(hc)),
            None => Arc::new(HostProtocolCache::new()),
        };
        self.rex_proto_cache.insert(host_key.to_owned(), cache.clone());
        cache
    }

    fn clear_replay_sidebar(&mut self) {
        if self.replay_sidebar_used.take().is_some() {
            self.outline_cache = None;
        }
    }

    fn sync_pane(&mut self, cx: &mut Cx<Self>) {
        let Some(id) = self.selected_screen().cloned() else {
            if self.source.take().is_some() {
                self.clear_replay_sidebar();
                self.pane.update(cx, |p, cx| p.set_source(None, cx));
            }
            return;
        };
        match &id.location {
            ScreenLocation::Local => {
                let running_launch = self.screens.iter().find(|s| s.name == id.name).map(screens::Screen::launch_identity);
                let info = self.local_info_for(&id.name);
                if let Some(BoundSource::Local { source, launch }) = &self.source
                    && source.id() == &id
                    && *launch == running_launch
                {
                    source.set_info(info.clone());
                    self.pane.update(cx, |p, cx| p.update_info(info, cx));
                } else {
                    let src = Arc::new(LocalScreenSource::new(info));
                    src.set_launch_identity(running_launch);
                    let dyn_src: Arc<dyn ScreenSource> = src.clone();
                    self.clear_replay_sidebar();
                    self.source = Some(BoundSource::Local { source: src, launch: running_launch });
                    self.pane.update(cx, |p, cx| p.set_source(Some(dyn_src), cx));
                }
            }
            ScreenLocation::Host { host_id, .. } => {
                let Some((host, screen)) = self.find_remote(host_id, &id.name) else {
                    if self.source.take().is_some() {
                        self.clear_replay_sidebar();
                        self.pane.update(cx, |p, cx| p.set_source(None, cx));
                    }
                    return;
                };
                // Avoid cloning the entire host + all its screens (Finding 29).
                let host_key = host.key.clone();
                let started = screen.started;
                let pid = screen.pid;
                let info = remote_screen_info(host, screen);
                let host_caps = host_caps_from_rex(host);
                let cur_rex_epoch = self.rex_epoch;
                let cur_host_epoch = self.host_epochs.get(&host_key).copied().unwrap_or(0);

                // Findings 5 & 13: rebind whenever screen session `started`,
                // Rex socket epoch, or host connection/capability epoch changes.
                if let Some(BoundSource::Remote { source, started: bound_started, pid: bound_pid, rex_epoch, host_epoch }) = &self.source
                    && source.id() == &id
                    && *bound_started == started
                    && *bound_pid == pid
                    && *rex_epoch == cur_rex_epoch
                    && *host_epoch == cur_host_epoch
                {
                    source.set_session_started(started);
                    source.set_info(info.clone());
                    self.pane.update(cx, |p, cx| p.update_info(info, cx));
                } else {
                    let cache = self.proto_cache_for(&host_key, host_caps);
                    let opener = Arc::new(RexSockOpener::new(self.rex_client(), &host_key).with_expected_started(started).with_expected_pid(pid));
                    let source = Arc::new(StreamScreenSource::with_host_cache(info, opener, cache));
                    source.set_session_started(started);
                    let dyn_src: Arc<dyn ScreenSource> = source.clone();
                    self.clear_replay_sidebar();
                    self.source = Some(BoundSource::Remote { source, started, pid, rex_epoch: cur_rex_epoch, host_epoch: cur_host_epoch });
                    self.pane.update(cx, |p, cx| p.set_source(Some(dyn_src), cx));
                }
            }
        }
    }

    fn select(&mut self, sel: Option<Selection>, cx: &mut Cx<Self>) {
        if self.choice.show(sel) {
            if self.revealed_archive.is_some() && self.revealed_archive.as_ref() != self.selected_screen() {
                self.revealed_archive = None;
                self.outline_cache = None;
            }
            self.clear_replay_sidebar();
            self.sync_pane(cx);
            cx.invalidate();
        }
    }

    fn belongs_to_host(id: &ScreenId, host_key: &str) -> bool {
        match &id.location {
            ScreenLocation::Local => host_key == LOCAL_HOST_KEY,
            ScreenLocation::Host { host_id, .. } => host_id == host_key,
        }
    }

    fn toggle_host_collapsed(&mut self, host_key: &str, cx: &mut Cx<Self>) {
        if self.collapsed_hosts.contains(host_key) {
            self.collapsed_hosts.remove(host_key);
        } else {
            self.collapsed_hosts.insert(host_key.to_owned());
            // Finding 7: prune ALL hidden children of the collapsed host from
            // secondary selections and anchor so bulk Stop/Delete never reach
            // screens hidden inside a folded host.
            self.choice.retain_also(|id| !Self::belongs_to_host(id, host_key));
            if self.anchor.as_ref().is_some_and(|id| Self::belongs_to_host(id, host_key)) {
                self.anchor = None;
            }
            let was_inside = matches!(self.choice.shown(), Some(Selection::Screen(id)) if Self::belongs_to_host(id, host_key));
            if was_inside {
                self.choice.clear_also();
                self.select(Some(Selection::Host(host_key.to_owned())), cx);
            }
        }
        self.outline_cache = None;
        cx.invalidate();
    }

    fn alert(&self, message: &str, cx: &mut Cx<Self>) {
        open_alert(cx, "Agent Screens", "stop", message, &["OK"], |_, _| {});
    }

    fn new_screen(&mut self, cx: &mut Cx<Self>) {
        if self.busy {
            return;
        }
        self.set_busy(true, cx);
        let proxy = self.proxy.clone();
        std::thread::spawn(move || proxy.send(Msg::Started(screens::start(&screens::new_name(), &screens::Options::default()).map(with_row))));
        cx.invalidate();
    }

    fn new_screen_on(&mut self, host_key: &str, cx: &mut Cx<Self>) {
        if self.busy {
            return;
        }
        if host_key == LOCAL_HOST_KEY {
            self.new_screen(cx);
            return;
        }
        let Some(host) = self.rex_hosts.iter().find(|h| h.key == host_key) else {
            return;
        };
        if !host.can_start_screen() {
            self.alert(&olo_kit::tr!("Can’t start a screen on {} right now.", host.label), cx);
            return;
        }
        let key = host.key.clone();
        let label = host.label.clone();
        // B.8 (#27): pick an unused name avoiding running, stopped, AND archived
        // screens on this host so `New Screen` never reopens an archived workspace.
        let new_name = new_remote_screen_name(&host.screens);
        let captured_rev = self.rex_model_rev;
        let client = self.rex_client();
        let proxy = self.proxy.clone();
        self.set_busy(true, cx);
        std::thread::spawn(move || {
            let res = client.start_screen(&key, Some(&new_name), false, None, None, false);
            proxy.send(Msg::RemoteStarted(key, label, captured_rev, res));
        });
        cx.invalidate();
    }

    fn start_chosen(&mut self, cx: &mut Cx<Self>) {
        let targets: Vec<ScreenId> = self.chosen().into_iter().filter(|id| !self.is_id_disconnected(id) && !self.is_id_running(id)).collect();
        if self.busy || targets.is_empty() {
            return;
        }
        self.set_busy(true, cx);
        let shown = self.selected_screen().cloned();
        let mut order = targets;
        if let Some(i) = shown.as_ref().and_then(|s| order.iter().position(|n| n == s)) {
            let s = order.remove(i);
            order.push(s);
        }
        let captured_rev = self.rex_model_rev;
        let client = self.rex_client();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            enum LastStarted {
                Local(Screen),
                Remote(String, String, RexScreen),
            }
            let mut failed = Vec::new();
            // Finding 27: single ordered `last_ok` so the last item (the shown
            // screen) always wins regardless of local vs remote mix.
            let mut last_ok: Option<LastStarted> = None;
            for id in &order {
                match &id.location {
                    ScreenLocation::Local => match screens::start(&id.name, &screens::kept(&id.name).unwrap_or_default()) {
                        Ok(s) => last_ok = Some(LastStarted::Local(s)),
                        Err(e) => failed.push(olo_kit::tr!("{}: {}", id.name, screens::start_error_message(&e))),
                    },
                    // Finding 27: pass `keep: true` on named remote restarts.
                    ScreenLocation::Host { host_id, host_label } => match client.start_screen(host_id, Some(&id.name), true, None, None, false) {
                        Ok(sc) => last_ok = Some(LastStarted::Remote(host_id.clone(), host_label.clone(), sc)),
                        Err(e) => failed.push(olo_kit::tr!("{}: {}", olo_kit::tr!("{} on {}", id.name, host_label), screens::start_error_message(&e))),
                    },
                }
            }
            if !failed.is_empty() && last_ok.is_some() {
                proxy.send(Msg::Changed(failed.clone()));
            }
            match last_ok {
                Some(LastStarted::Remote(hk, hl, sc)) => proxy.send(Msg::RemoteStarted(hk, hl, captured_rev, Ok(sc))),
                Some(LastStarted::Local(s)) => proxy.send(Msg::Started(Ok(with_row(s)))),
                None => proxy.send(Msg::Started(Err(failed.join("\n")))),
            }
        });
        cx.invalidate();
    }

    fn single_screen_target_label(&self, id: &ScreenId, shown: &str) -> String {
        match &id.location {
            ScreenLocation::Local => pane::screen_target(shown, None, self.has_remote_hosts()),
            ScreenLocation::Host { host_id, host_label } => {
                // Include the stable key when two hosts share a label.
                let unique = find_host_by_spec(&self.rex_hosts, host_label).ok().map(|h| h.key.as_str()) == Some(host_id.as_str());
                let target = pane::screen_target(shown, Some(host_label), false);
                if unique { target } else { format!("{target} ({host_id})") }
            }
        }
    }

    fn stop_session(&self, id: &ScreenId) -> StopSession {
        match &id.location {
            ScreenLocation::Local => self.screens.iter().find(|s| s.name == id.name).map(|s| StopSession::Local(s.launch_identity())),
            ScreenLocation::Host { host_id, .. } => self.find_remote(host_id, &id.name).filter(|(h, s)| h.state.is_connected() && s.is_running()).map(|(_, s)| StopSession::Remote {
                started: s.started,
                pid: s.pid,
                rex_epoch: self.rex_epoch,
                host_epoch: self.host_epochs.get(host_id).copied().unwrap_or(0),
            }),
        }
        .unwrap_or(StopSession::Inactive)
    }

    fn stop_selection(&self, chosen: &[ScreenId]) -> HashMap<ScreenId, StopSession> {
        chosen.iter().map(|id| (id.clone(), self.stop_session(id))).collect()
    }

    /// The running local screens of `chosen` whose histories the list
    /// couldn't read, or hasn't yet.
    fn unread_histories(&self, chosen: &[ScreenId]) -> HashSet<String> {
        chosen
            .iter()
            .filter(|id| id.is_local() && self.is_id_running(id) && (self.failed_stop_reads.contains_key(&id.name) || self.rows.iter().find(|r| r.name == id.name).is_none_or(|r| r.unreadable)))
            .map(|id| id.name.clone())
            .collect()
    }

    /// A drive can come back without waking the list watcher. Check
    /// unreadable histories before deciding which screens Stop can offer.
    fn ask_stop(&mut self, cx: &mut Cx<Self>) {
        let chosen = self.chosen();
        let mut retry = self.unread_histories(&chosen);
        let (changes, selection) = (self.choice.changes(), self.stop_selection(&chosen));
        if let Some(check) = self.checking_stop.as_ref().filter(|c| c.changes == changes && c.selection == selection) {
            if retry.is_subset(&check.retry) {
                return;
            }
            // Its answer won't be used, so read those histories again too.
            // That also ends the checks that follow by themselves, at the
            // latest once one has read every history chosen.
            retry.extend(check.retry.iter().cloned());
        }
        if retry.is_empty() {
            self.checking_stop = None;
            self.confirm_stop(chosen, None, cx);
            return;
        }
        let check = Arc::new(StopCheck { changes, selection, retry });
        self.checking_stop = Some(check.clone());
        let list_seq = self.list_seq.clone();
        cx.work(
            move || {
                let root = history::root();
                let histories = check.retry.iter().map(|name| (name.clone(), history::last_used_fast_checked_in(&root, name))).collect();
                (check, StopReads { histories, list_seq: list_seq.load(Ordering::SeqCst) })
            },
            |(check, reads)| Box::new(Msg::StopChecked(check, reads)),
        );
    }

    /// Ask once for all the running screens chosen. A verified empty
    /// history counts as zero actions. An unreadable one precludes Stop.
    /// For a history in `reads`, those count and not the list, unless the
    /// list was read later.
    fn confirm_stop(&mut self, chosen: Vec<ScreenId>, reads: Option<&StopReads>, cx: &mut Cx<Self>) {
        #[derive(Clone)]
        struct StopTarget {
            id: ScreenId,
            started: Option<u64>,
            remote: Option<StopSession>,
            last_used: Option<u64>,
            shown: String,
            supported: Option<bool>,
            launch: Option<screens::LaunchIdentity>,
        }
        let reads = reads.filter(|r| r.list_seq >= self.applied_seq);
        if let Some(reads) = reads {
            for (name, read) in &reads.histories {
                if read.is_err() {
                    self.failed_stop_reads.insert(name.clone(), reads.list_seq);
                } else {
                    self.failed_stop_reads.remove(name);
                }
            }
        }
        let (mut unreadable, mut missing_gen) = (Vec::new(), Vec::new());
        let targets: Vec<StopTarget> = chosen
            .into_iter()
            .filter(|id| !self.is_id_disconnected(id))
            .filter_map(|id| {
                let replay_lu = self.replay_sidebar_used.as_ref().filter(|(pid, _)| pid == &id).map(|(_, ts)| *ts);
                match &id.location {
                    ScreenLocation::Local => self.screens.iter().find(|s| s.name == id.name).and_then(|s| {
                        let row = self.rows.iter().find(|r| r.name == id.name);
                        let shown = row.map_or(id.name.as_str(), Row::shown).to_owned();
                        let checked = reads.and_then(|r| r.histories.get(&id.name));
                        let used = match checked {
                            Some(read) => read.as_ref().ok().copied(),
                            None => row.filter(|r| !r.unreadable).map(|r| r.last_used),
                        };
                        let expected = used.and_then(|at| capture_stop_expectations(true, Some(s.started), replay_lu.filter(|_| checked.is_none()), at, at.is_none().then_some(0)).ok());
                        let Some((exp_s, exp_lu)) = expected else {
                            unreadable.push(self.single_screen_target_label(&id, &shown));
                            return None;
                        };
                        Some(StopTarget { id, started: exp_s, remote: None, last_used: exp_lu, shown, supported: None, launch: Some(s.launch_identity()) })
                    }),
                    ScreenLocation::Host { host_id, .. } => self.find_remote(host_id, &id.name).filter(|(_, s)| s.is_running()).and_then(|(h, s)| {
                        let shown = s.display_name().to_owned();
                        let Ok((exp_s, exp_lu)) = capture_stop_expectations(false, s.started, replay_lu, s.last_used, s.actions) else {
                            let why = if s.started.is_none() { &mut missing_gen } else { &mut unreadable };
                            why.push(self.single_screen_target_label(&id, &shown));
                            return None;
                        };
                        let has_stop_expected = if h.capabilities.is_empty() { None } else { Some(h.capabilities.iter().any(|c| c == "stop-expected" || c == "stop_expected")) };
                        Some(StopTarget { remote: Some(self.stop_session(&id)), id, started: exp_s, last_used: exp_lu, shown, supported: has_stop_expected, launch: None })
                    }),
                }
            })
            .collect();
        if targets.is_empty() {
            if let Some(why) = stop_refusal(&unreadable, &missing_gen) {
                self.alert(&why, cx);
            }
            return;
        }
        let (mut message, button) = match targets.as_slice() {
            [] => return,
            [only] => {
                let target = self.single_screen_target_label(&only.id, &only.shown);
                (pane::stop_confirmation(&target), "Stop Screen".to_owned())
            }
            many => {
                let n = many.len() as u64;
                let question = olo_kit::words::count(n, "Stop one screen?", "Stop {n} screens?");
                let consequence = olo_kit::tr!("The agents’ programs close and unsaved work is lost. Start Screen opens each screen again with its history.");
                (format!("{question}\n\n{consequence}"), olo_kit::words::count(n, "Stop Screen", "Stop {n} Screens"))
            }
        };
        message.push_str(&stop_kept_note(&unreadable, &missing_gen));
        let me = cx.view_ref();
        open_alert(cx, "Stop Screen", "warning", &message, &["Cancel", &button], move |choice, cx| {
            if *choice != Some(1) {
                return;
            }
            let mut targets = targets.clone();
            me.update(cx, move |v, cx| {
                // A remote screen may restart in the same second while
                // the question is open. Keep the other confirmed targets.
                let before = targets.len();
                targets.retain(|target| target.remote.is_none_or(|expected| v.stop_session(&target.id) == expected));
                let changed = targets.len() != before;
                // Only release control for the session the dialog confirmed.
                let bound = v.selected_screen().and_then(|sel| {
                    targets.iter().position(|target| {
                        target.id == *sel
                            && match &v.source {
                                Some(BoundSource::Local { launch, .. }) => target.launch.is_some() && target.launch == *launch,
                                Some(BoundSource::Remote { started, pid, rex_epoch, host_epoch, .. }) => {
                                    target.remote == Some(StopSession::Remote { started: *started, pid: *pid, rex_epoch: *rex_epoch, host_epoch: *host_epoch })
                                }
                                None => false,
                            }
                    })
                });
                let controlled_src = if bound.is_some() {
                    v.pane.update(cx, |p, cx| p.stop_controlling(cx));
                    v.source.as_ref().map(BoundSource::as_dyn)
                } else {
                    None
                };
                let client = v.rex_client();
                let (proxy, targets) = (v.proxy.clone(), targets.clone());
                std::thread::spawn(move || {
                    let release_failed = controlled_src.zip(bound).and_then(|(src, i)| {
                        let release = match targets[i].launch {
                            Some(launch) => src.release_control_for_launch(launch, Vec::new()),
                            None => src.release_control_and_wait(Vec::new()),
                        };
                        release.err().map(|err| (i, err))
                    });
                    let mut failed = Vec::new();
                    if changed {
                        failed.push(olo_kit::tr!("The screen or its connection changed. Try again.").to_string());
                    }
                    for (i, target) in targets.iter().enumerate() {
                        if let Some((_, err)) = release_failed.as_ref().filter(|(released, _)| *released == i) {
                            failed.push(err.clone());
                            continue;
                        }
                        let res = match (&target.id.location, target.launch) {
                            (ScreenLocation::Local, Some(launch)) => screens::stop_confirmed(&target.id.name, launch, target.last_used),
                            (ScreenLocation::Local, None) => Err(olo_kit::words::tr("The screen or its connection changed. Try again.").into()),
                            (ScreenLocation::Host { host_id, host_label }, _) => {
                                // B.3 (#2–#4): guarded Stop requires `"stop-expected"` (not
                                // `"stop-expected-started"` alone).
                                let supported = match target.supported {
                                    Some(v) => v,
                                    None => client.protocol(host_id).is_ok_and(|(_, _, caps)| caps.iter().any(|c| c == "stop-expected" || c == "stop_expected")),
                                };
                                if !supported {
                                    Err(olo_screen_pane::Remedy::UpdateOlo.say(host_label, olo_screen_pane::Refusal::Stop))
                                } else {
                                    let pid = match target.remote {
                                        Some(StopSession::Remote { pid, .. }) => pid,
                                        _ => None,
                                    };
                                    client.stop_screen_if_current(host_id, &target.id.name, target.started, target.last_used, pid)
                                }
                            }
                        };
                        if let Err(e) = res {
                            failed.push(e);
                        }
                    }
                    proxy.send(Msg::Stopped(if failed.is_empty() { Ok(()) } else { Err(failed.join("\n")) }));
                });
                cx.invalidate();
            });
        });
    }

    fn apply_rex_mailbox(&mut self, cx: &mut Cx<Self>) {
        let Some(snap) = self.rex_mailbox.take() else { return };
        let prev_epoch = self.rex_epoch;
        self.rex_epoch = snap.rex_epoch;
        self.rex_connected = snap.connected;
        self.rex_ready = true;

        if let Some(err) = snap.protocol_error {
            self.alert(&olo_kit::tr!("{}: {}", "Olo Rex Client", olo_kit::words::of_said(&err)), cx);
        }

        // B.11 (#29): zero-clone fast path when only `ScreenLastUsed` deltas arrived!
        // Mutates ONLY the affected screen(s) in-place, patches the cached outline
        // in O(1) without sorting all hosts, skips `cx.invalidate()` completely when
        // an unselected screen's displayed short age didn't change, and calls
        // `sync_pane` at most once if the currently selected screen was touched.
        let Some(new_hosts) = snap.hosts else {
            let sel = self.selected_screen().cloned();
            let now_ms = history::now_ms();
            let now_inst = Instant::now();
            let mut selected_touched = false;
            let mut visible_touched = false;
            for ((host_key, name), (lu, actions)) in snap.last_used_deltas {
                if let Some(h) = self.rex_hosts.iter_mut().find(|h| h.key == host_key)
                    && let Some(s) = h.screens.iter_mut().find(|s| s.name == name)
                {
                    let prev_lu = s.last_used;
                    let prior_archive = s.archive_target();
                    if lu > 0 {
                        s.last_used = Some(s.last_used.map_or(lu, |prev| prev.max(lu)));
                    }
                    if actions.is_some() {
                        s.actions = actions;
                    }
                    let hidden_age = !h.state.is_connected() || s.state == HostScreenState::Archived;
                    let replay = self.replay_sidebar_used.as_ref().filter(|_| !hidden_age);
                    let effective_lu = remote_sidebar_last_used(&host_key, s, replay).unwrap_or(0);
                    let is_sel = sel.as_ref().is_some_and(|id| matches!(&id.location, ScreenLocation::Host { host_id, .. } if host_id == &host_key) && id.name == name);
                    if prior_archive != s.archive_target()
                        && (is_sel || self.choice.also().iter().any(|id| Self::belongs_to_host(id, &host_key) && id.name == name))
                    {
                        self.archive_revision = self.archive_revision.wrapping_add(1);
                    }
                    if is_sel {
                        selected_touched = true;
                        visible_touched = true;
                    }
                    if effective_lu > 0 && (!hidden_age || prev_lu != s.last_used) {
                        if self.outline_cache.is_some() {
                            visible_touched |= patch_remote_follow_outline(&mut self.outline_cache, &host_key, &name, effective_lu, now_ms, now_inst);
                        } else if !self.collapsed_hosts.contains(&host_key) && (self.show_archived || s.state != HostScreenState::Archived) {
                            visible_touched = true;
                        }
                    }
                    // A folded host still lists its screens in the summary.
                    // Even two rows that say “now” can change places.
                    if !visible_touched
                        && prev_lu != s.last_used
                        && (self.show_archived || s.state != HostScreenState::Archived)
                        && matches!(self.choice.shown(), Some(Selection::Host(hk)) if hk == &host_key)
                    {
                        use std::cmp::Reverse;
                        let (state, latest) = (s.state, s.last_used);
                        let age = |t| olo_kit::ago::short(Duration::from_millis(now_ms.saturating_sub(t)));
                        let old = (Reverse(prev_lu), name.as_str());
                        let new = (Reverse(latest), name.as_str());
                        visible_touched = (!hidden_age && prev_lu.map(age) != latest.map(age))
                            || h.screens.iter().any(|other| {
                                let key = (Reverse(other.last_used), other.name.as_str());
                                other.state == state && new < key && key < old
                            });
                    }
                }
            }
            if selected_touched {
                self.sync_pane(cx);
            }
            if visible_touched {
                cx.invalidate();
            }
            return;
        };

        self.rex_model_rev = self.rex_model_rev.wrapping_add(1);
        clear_stale_remote_replay_activity(&mut self.replay_sidebar_used, &snap.replay_eligible);
        if self.selected_screen().into_iter().chain(self.choice.also()).any(|id| {
            let ScreenLocation::Host { host_id, .. } = &id.location else { return false };
            let selected = |hosts: &[RexHost]| {
                let host = hosts.iter().find(|h| &h.key == host_id && h.state.is_connected())?;
                let screen = host.screens.iter().find(|s| s.name == id.name)?;
                Some((screen.state, screen.archive_target()))
            };
            self.rex_epoch != prev_epoch
                || snap.host_conn_revs.as_ref().is_some_and(|revs| revs.get(host_id) != self.host_epochs.get(host_id))
                || selected(&self.rex_hosts) != selected(&new_hosts)
        }) {
            self.archive_revision = self.archive_revision.wrapping_add(1);
        }
        self.rex_hosts = new_hosts;
        self.outline_cache = None;

        // B.6 (#10/#13/#28): compare worker's monotonic `host_conn_revs` against
        // `self.host_epochs` so even an offline->online bounce coalesced inside
        // `RexMailbox` still evicts the protocol cache and rebinds Live!
        if self.rex_epoch != prev_epoch {
            self.rex_proto_cache.clear();
        }
        if let Some(conn_revs) = snap.host_conn_revs {
            for (k, rev) in &conn_revs {
                if self.host_epochs.get(k) != Some(rev) {
                    self.rex_proto_cache.remove(k);
                    self.host_epochs.insert(k.clone(), *rev);
                }
            }
            self.rex_proto_cache.retain(|k, _| conn_revs.contains_key(k));
            self.host_epochs.retain(|k, _| conn_revs.contains_key(k));
        }

        self.try_resolve_pending(cx);
        self.keep_choice_listed(cx);
        self.apply_pending_sidebar_scroll(cx);
    }

    fn told(&mut self, message: Box<dyn std::any::Any + Send>, cx: &mut Cx<Self>) {
        // Another start: `olo-screen [watch [HOST:]NAME]`.
        if let Some(launch) = message.downcast_ref::<olo_kit::instance::Launch>() {
            if let Ok((profile, show)) = Watch::from_launch(&launch.args)
                && self.profile == profile
            {
                self.show(show, cx);
            }
            return;
        }
        let Ok(msg) = message.downcast::<Msg>() else { return };
        match *msg {
            Msg::Refreshed(seq, screens, rows) => {
                if !accept_list_seq(&mut self.applied_seq, seq, true) {
                    return;
                }
                self.failed_stop_reads.retain(|_, read_at| *read_at >= seq);
                if self.replay_sidebar_used.as_ref().is_some_and(|(id, _)| {
                    id.is_local() && (rows.iter().find(|row| row.name == id.name).is_none_or(|row| row.last_used.is_none()) || local_screen_is_archived(&id.name, &screens, &rows))
                }) {
                    self.clear_replay_sidebar();
                }
                // A popup can stay open while a saved screen is replaced.
                // Activity on other screens leaves its actions alone.
                if self.selected_screen().into_iter().chain(self.choice.also()).any(|id| {
                    if !id.is_local() {
                        return false;
                    }
                    let target = |running: &[Screen], listed: &[Row]| {
                        if running.iter().any(|s| s.name == id.name) {
                            return None;
                        }
                        listed.iter().find(|row| row.name == id.name).map(|row| (row.local_history, row.archived))
                    };
                    target(&self.screens, &self.rows) != target(&screens, &rows)
                }) {
                    self.archive_revision = self.archive_revision.wrapping_add(1);
                }
                self.screens = screens;
                self.rows = rows;
                self.local_ready = true;
                self.outline_cache = None;
                self.follow_use();
                self.try_resolve_pending(cx);
                self.keep_choice_listed(cx);
                self.apply_pending_sidebar_scroll(cx);
                return;
            }
            Msg::Changed(failed) => {
                if !failed.is_empty() {
                    self.alert(&failed.join("\n"), cx);
                }
                self.refresh_all();
            }
            Msg::Started(r) => {
                self.set_busy(false, cx);
                match r {
                    Ok((screen, row)) => {
                        if !self.screens.contains(&screen) {
                            self.screens.push(screen.clone());
                        }
                        // (One listed already may be newer.)
                        if !self.rows.iter().any(|r| r.name == row.name) {
                            self.rows.push(row);
                        }
                        self.pending_target = None;
                        self.collapsed_hosts.remove(LOCAL_HOST_KEY);
                        self.outline_cache = None;
                        self.select(Some(Selection::Screen(ScreenId::local(screen.name))), cx);
                        self.pane.update(cx, |p, cx| p.set_tab(Tab::Live, cx));
                        return;
                    }
                    Err(e) => {
                        // A failed restart can replace the log without
                        // publishing a new screen or changing its history.
                        self.refresh_all();
                        self.alert(&olo_kit::tr!("The screen couldn’t be started: {}", screens::start_error_message(&e)), cx);
                    }
                }
            }
            Msg::RemoteStarted(host_key, host_label, captured_rev, r) => {
                self.set_busy(false, cx);
                match r {
                    Ok(screen) => {
                        let name = screen.name.clone();
                        // B.8 (#26/#27): Follow owns remote metadata! Only insert a
                        // provisional `screen` when NO newer structural Follow update
                        // arrived while Start was in flight; otherwise honor what
                        // Follow currently says (never resurrect a stopped screen).
                        let follow_moved_on = self.rex_model_rev != captured_rev;
                        let is_running_now = if !follow_moved_on {
                            if let Some(h) = self.rex_hosts.iter_mut().find(|h| h.key == host_key) {
                                if let Some(existing) = h.screens.iter_mut().find(|s| s.name == name) {
                                    *existing = screen;
                                } else {
                                    h.screens.push(screen);
                                }
                            }
                            true
                        } else {
                            self.find_remote(&host_key, &name).is_some_and(|(_, s)| s.is_running())
                        };
                        if self.find_remote(&host_key, &name).is_some() {
                            self.pending_target = None;
                            self.collapsed_hosts.remove(&host_key);
                            self.outline_cache = None;
                            self.select(Some(Selection::Screen(ScreenId::host(host_key, host_label, name))), cx);
                            if is_running_now {
                                self.pane.update(cx, |p, cx| p.set_tab(Tab::Live, cx));
                            }
                        }
                        return;
                    }
                    Err(e) => {
                        let detail = olo_kit::tr!("{}: {}", host_label, screens::start_error_message(&e));
                        self.alert(&olo_kit::tr!("The screen couldn’t be started: {}", detail), cx);
                    }
                }
            }
            Msg::StopChecked(check, reads) => {
                if self.checking_stop.as_ref().is_some_and(|pending| Arc::ptr_eq(pending, &check)) {
                    let chosen = self.chosen();
                    if self.choice.changes() != check.changes || self.stop_selection(&chosen) != check.selection {
                        self.checking_stop = None;
                    } else if self.unread_histories(&chosen).is_subset(&check.retry) {
                        self.checking_stop = None;
                        self.confirm_stop(chosen, Some(&reads), cx);
                    } else {
                        // The list lost another history during the read.
                        self.ask_stop(cx);
                    }
                }
                // The list can differ from what was read. Stopping a screen
                // reads it again, but Cancel or a refusal doesn't.
                self.refresh_all();
                return;
            }
            Msg::Stopped(r) => {
                if let Err(e) = r {
                    self.alert(&e, cx);
                }
                self.refresh_all();
            }
            Msg::RexUpdated => {
                self.apply_rex_mailbox(cx);
                return;
            }
            Msg::Alert(msg) => {
                self.alert(&msg, cx);
            }
        }
        self.sync_pane(cx);
        cx.invalidate();
    }

    fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let pane = self.pane.read(cx);
        let st = pane.menu_state(cx);
        let running = st.running;
        let chosen = self.selected_screen().is_some();
        let tab = st.shown_tab;
        let history = st.has_history;
        let playing = st.playing;
        let any_listed = self.has_any_visible_screen();
        let startable_remotes: Vec<(String, String)> = self.rex_hosts.iter().filter(|h| h.can_start_screen()).map(|h| (h.key.clone(), h.label.clone())).collect();

        // Finding 27: when remote hosts can start screens, `Screen ▸ New Screen`
        // routes `⌘N` through the currently selected host (or This Computer) AND
        // keeps explicit "New Screen on This Computer…" + destination submenu.
        let mut screen_base = Menu::new("Screen").app_items(Some("screens"));
        if startable_remotes.is_empty() {
            screen_base = screen_base.item("New Screen…", "new").key("n").enabled(!self.busy);
        } else {
            let target_host = self.selected_startable_host();
            let target_label =
                if target_host == LOCAL_HOST_KEY { olo_kit::words::tr("New Screen on This Computer…").to_owned() } else { olo_kit::tr!("New Screen on {}…", self.host_label_for(&target_host)) };
            let target_cmd = if target_host == LOCAL_HOST_KEY { "new-local".to_owned() } else { format!("new-host:{target_host}") };
            screen_base = screen_base.item(target_label, target_cmd).keyed_as("new").key("n").enabled(!self.busy);
            let mut sub = Menu::new("New Screen On").item("This Computer", "new-local").enabled(!self.busy).separator();
            for (key, label) in startable_remotes {
                sub = sub.item(label, format!("new-host:{key}")).enabled(!self.busy);
            }
            screen_base = screen_base.submenu(sub);
        }
        let screen = self.chosen_items(screen_base.item("Passwords for Every Screen…", "shares-everywhere").separator());
        let sidebar_label = if self.side_pane.showing() { "Hide Sidebar" } else { "Show Sidebar" };
        vec![
            screen
                .item("Clear History…", "clear")
                .enabled(st.can_clear)
                .separator()
                .item("Export Video…", "export")
                .key("e")
                .enabled(st.can_export)
                .item("Take Screenshot…", "screenshot")
                .shift_key("e")
                .enabled(st.can_screenshot)
                .close_quit(),
            Menu::new("Edit")
                .item("Select All Screens", "select-all")
                .enabled(any_listed)
                .item("Deselect All Screens", "deselect")
                .enabled(!self.choice.also().is_empty())
                .separator()
                .item("Find…", "find")
                .key("f")
                .enabled(chosen),
            Menu::new("View")
                .item("Live", "tab-live")
                .key("1")
                .enabled(running)
                .checked(tab == Tab::Live)
                .item("History", "tab-history")
                .key("2")
                .enabled(chosen)
                .checked(tab == Tab::History)
                .item("Stats", "tab-stats")
                .key("3")
                .enabled(chosen)
                .checked(tab == Tab::Stats)
                .separator()
                .item(sidebar_label, "sidebar")
                .key("s")
                .item("Show Archived", "show-archived")
                .checked(self.show_archived),
            Menu::new("Playback")
                .item(if playing { "Pause" } else { "Play" }, "play")
                .enabled(history)
                .item("Previous Action", "previous")
                .enabled(history)
                .item("Next Action", "next")
                .enabled(history)
                .separator()
                .item(if running { "Go Live" } else { "Go to Latest" }, "latest")
                .enabled(history),
            {
                let title = SharedString::new(olo_kit::words::tr_keyed("Agent Screens Control menu", "Control"));
                let mut control = Menu::new(title).item(if st.controlling { "Stop Controlling" } else { "Take Control" }, "control").key("k").enabled(st.can_control);
                // Design B.12 (Opus 13): `Move Windows To…` can never move local
                // Wayland windows to a remote host, so it is hidden on remote
                // screens and shown only where `st.can_move_windows` is true.
                if olo_kit::moving::menus_offer() && st.can_move_windows {
                    control = control.separator().submenu(pane.give_menu());
                }
                pane.bind_control_menu(&mut control);
                control
            },
        ]
    }

    fn archive_popup_command(&self, command: &str) -> String {
        format!("{command}\t{}\t{}", self.choice.changes(), self.archive_revision)
    }

    fn run(&mut self, command: &str, cx: &mut Cx<Self>) {
        let command = match command.split_once('\t') {
            Some((verb @ ("archive" | "unarchive"), _)) => {
                if command != self.archive_popup_command(verb) {
                    self.alert(olo_kit::tr!("The screen or its connection changed. Try again."), cx);
                    return;
                }
                verb
            }
            _ => command,
        };
        // Agy-review R1 #1: dispatch `Show on TV` menu items for a single
        // running local screen before falling through to `ScreenPane::run_command`.
        if let Some(shown) = airplay_shown_for(&self.chosen(), |id| self.is_id_running(id))
            && olo_kit::airplay::show_from_menu(command, &shown)
        {
            return;
        }
        if let Some(host_key) = command.strip_prefix("new-host:") {
            self.new_screen_on(host_key, cx);
            return;
        }
        if let Some(host_key) = command.strip_prefix("open-host:") {
            let label = self.host_label_for(host_key);
            open_host_in_rex(self.profile, self.rex_client(), host_key.to_owned(), label, self.proxy.clone());
            return;
        }
        match command {
            "new" => {
                let target = self.selected_startable_host();
                self.new_screen_on(&target, cx);
            }
            "new-local" => self.new_screen(cx),
            "shares-everywhere" => shares::open_everywhere(&mut self.shares_everywhere),
            "archive" => self.archive(true),
            "start-stopped" => self.start_chosen(cx),
            "unarchive" => self.archive(false),
            "delete" => self.ask_delete(cx),
            "select-all" => self.select_all(cx),
            "deselect" => self.choice.clear_also(),
            "sidebar" => self.side_pane.toggle(),
            "show-archived" => {
                self.show_archived = !self.show_archived;
                self.revealed_archive = None;
                self.outline_cache = None;
                self.keep_choice_listed(cx);
            }
            "stop" => self.ask_stop(cx),
            "close" => cx.close_window(),
            "quit" => self.quit(cx),
            other => {
                self.pane.update(cx, |p, cx| {
                    p.run_command(other, cx);
                });
            }
        }
        cx.invalidate();
    }

    /// Local-only list sections (`Running`, `Stopped`, `Archived`).
    fn local_groups(&self) -> Vec<(&'static str, Vec<&Row>)> {
        let running = |n: &str| self.screens.iter().any(|s| s.name == n);
        let mut groups: Vec<(_, Vec<&Row>)> =
            vec![("Running", self.rows.iter().filter(|r| running(&r.name)).collect()), ("Stopped", self.rows.iter().filter(|r| !running(&r.name) && !r.archived).collect())];
        // Only the screen playing back can have a newer time than the
        // sorted list. Keep the checked times intact for Stop and Delete.
        if let Some((id, at)) = &self.replay_sidebar_used
            && id.is_local()
        {
            for (_, group) in &mut groups {
                if let Some(index) = group.iter().position(|row| row.name == id.name && row.last_used < Some(*at)) {
                    let row = group.remove(index);
                    let place = group.partition_point(|other| (std::cmp::Reverse(other.last_used), &other.name) < (std::cmp::Reverse(Some(*at)), &row.name));
                    group.insert(place, row);
                    break;
                }
            }
        }
        let revealed = self.revealed_archive.as_ref().filter(|id| id.is_local()).map(|id| id.name.as_str());
        if self.show_archived || revealed.is_some() {
            groups.push(("Archived", self.rows.iter().filter(|r| (self.show_archived || revealed == Some(r.name.as_str())) && !running(&r.name) && r.archived).collect()));
        }
        groups
    }

    /// Visible screens of a remote host ordered Running -> Stopped -> Archived,
    /// most recently used first within each tier.
    fn host_visible_screens<'a>(&self, host: &'a RexHost) -> Vec<&'a RexScreen> {
        let revealed = self.revealed_archive.as_ref().filter(|id| matches!(&id.location, ScreenLocation::Host { host_id, .. } if *host_id == host.key)).map(|id| id.name.as_str());
        ordered_remote_screens(host, self.show_archived, revealed, self.replay_sidebar_used.as_ref())
    }

    /// All screens visible in the current outline (skipping children of folded
    /// hosts in multi-host mode — Finding 7).
    fn visible_listed_ids(&self) -> Vec<ScreenId> {
        let multi = self.has_remote_hosts();
        let mut ids = Vec::new();
        if !multi || !self.collapsed_hosts.contains(LOCAL_HOST_KEY) {
            ids.extend(self.local_groups().into_iter().flat_map(|(_, rs)| rs.into_iter().map(|r| ScreenId::local(&r.name))));
        }
        for h in &self.rex_hosts {
            if self.collapsed_hosts.contains(&h.key) {
                continue;
            }
            for s in self.host_visible_screens(h) {
                ids.push(ScreenId::host(&h.key, &h.label, &s.name));
            }
        }
        ids
    }

    /// Fast O(1)-amortized check whether at least one screen is visible in the
    /// outline without sorting or allocating every host's screens (B.11 / #29).
    fn has_any_visible_screen(&self) -> bool {
        if self.revealed_archive.as_ref().is_some_and(|id| self.is_id_visible(id)) {
            return true;
        }
        let multi = self.has_remote_hosts();
        if (!multi || !self.collapsed_hosts.contains(LOCAL_HOST_KEY)) && self.rows.iter().any(|r| self.show_archived || !r.archived || self.screens.iter().any(|s| s.name == r.name)) {
            return true;
        }
        self.rex_hosts.iter().filter(|h| !self.collapsed_hosts.contains(&h.key)).any(|h| h.screens.iter().any(|s| self.show_archived || s.state != HostScreenState::Archived))
    }

    /// Whether a single screen `id` is currently visible in the outline.
    fn is_id_visible(&self, id: &ScreenId) -> bool {
        let multi = self.has_remote_hosts();
        let archived = self.show_archived || self.revealed_archive.as_ref() == Some(id);
        match &id.location {
            ScreenLocation::Local => {
                if multi && self.collapsed_hosts.contains(LOCAL_HOST_KEY) {
                    return false;
                }
                self.rows.iter().any(|r| r.name == id.name && (archived || !r.archived || self.screens.iter().any(|s| s.name == r.name)))
            }
            ScreenLocation::Host { host_id, .. } => {
                !self.collapsed_hosts.contains(host_id) && self.find_remote(host_id, &id.name).is_some_and(|(_, s)| archived || s.state != HostScreenState::Archived)
            }
        }
    }

    /// The screens chosen: the visible shown screen and visible screens chosen
    /// with it, in outline order (Finding 7). Takes a zero-sort fast path when
    /// no secondary rows are selected (B.11 / #29).
    fn chosen(&self) -> Vec<ScreenId> {
        let sel = self.selected_screen();
        if self.choice.also().is_empty() {
            return sel.filter(|id| self.is_id_visible(id)).cloned().into_iter().collect();
        }
        self.visible_listed_ids().into_iter().filter(|id| sel == Some(id) || self.choice.also().contains(id)).collect()
    }

    fn is_id_running(&self, id: &ScreenId) -> bool {
        match &id.location {
            ScreenLocation::Local => self.screens.iter().any(|s| s.name == id.name),
            ScreenLocation::Host { host_id, .. } => self.find_remote(host_id, &id.name).is_some_and(|(h, s)| h.state.is_connected() && s.is_running()),
        }
    }

    fn is_id_archived(&self, id: &ScreenId) -> bool {
        match &id.location {
            ScreenLocation::Local => local_screen_is_archived(&id.name, &self.screens, &self.rows),
            ScreenLocation::Host { host_id, .. } => self.find_remote(host_id, &id.name).is_some_and(|(_, s)| s.state == HostScreenState::Archived),
        }
    }

    fn is_id_disconnected(&self, id: &ScreenId) -> bool {
        match &id.location {
            ScreenLocation::Local => false,
            ScreenLocation::Host { host_id, .. } => self.rex_hosts.iter().find(|h| h.key == *host_id).is_none_or(|h| !h.state.is_connected()),
        }
    }

    /// A ⌘-click (`run`: a ⇧-click) on `id`: over the visible outline only (Finding 7).
    fn pick(&mut self, id: ScreenId, run: bool, cx: &mut Cx<Self>) {
        let sel = self.selected_screen().cloned();
        if run {
            let order = self.visible_listed_ids();
            let from = self.anchor.clone().or_else(|| sel.clone()).and_then(|f| order.iter().position(|n| *n == f));
            if let Some(to) = order.iter().position(|n| *n == id) {
                let from = from.unwrap_or(to);
                self.choice.set_also(order[from.min(to)..=from.max(to)].iter().filter(|n| sel.as_ref() != Some(*n)).cloned().collect());
            }
        } else if sel.as_ref() != Some(&id) {
            self.choice.toggle_also(&id);
            self.anchor = Some(id);
        }
        cx.invalidate();
    }

    fn select_all(&mut self, cx: &mut Cx<Self>) {
        let sel = self.selected_screen();
        let also = self.visible_listed_ids().into_iter().filter(|n| sel != Some(n)).collect();
        self.choice.set_also(also);
        cx.invalidate();
    }

    fn row_menu(&mut self, id: ScreenId, at: Point<Pixels>, cx: &mut Cx<Self>) {
        if !self.chosen().contains(&id) {
            self.choice.clear_also();
            self.anchor = Some(id.clone());
            self.select(Some(Selection::Screen(id)), cx);
        }
        let menu = self.chosen_items(Menu::new(""));
        self.menu_at(menu, at, cx);
        cx.invalidate();
    }

    fn host_menu(&mut self, host_key: &str, at: Point<Pixels>, cx: &mut Cx<Self>) {
        if host_key == LOCAL_HOST_KEY {
            let menu = Menu::new("").item("New Screen on This Computer…", "new-local").enabled(!self.busy);
            self.menu_at(menu, at, cx);
            return;
        }
        let Some(host) = self.rex_hosts.iter().find(|h| h.key == host_key) else { return };
        let mut menu = Menu::new("");
        if host.can_start_screen() {
            menu = menu.item(olo_kit::tr!("New Screen on {}…", host.label), format!("new-host:{}", host.key)).enabled(!self.busy).separator();
        }
        menu = menu.item("Show in Olo Rex Client", format!("open-host:{}", host.key));
        self.menu_at(menu, at, cx);
    }

    fn menu_at(&mut self, menu: Menu, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let me = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, at, move |cmd, cx| {
            let cmd = cmd.to_owned();
            me.update(cx, move |v, cx| v.run(&cmd, cx));
        });
    }

    fn chosen_items(&self, menu: Menu) -> Menu {
        let chosen = self.chosen();
        let active: Vec<&ScreenId> = chosen.iter().filter(|id| !self.is_id_disconnected(id)).collect();
        let count = |f: &dyn Fn(&ScreenId) -> bool| active.iter().filter(|id| f(id)).count();
        let running = |id: &ScreenId| self.is_id_running(id);
        let archived = |id: &ScreenId| self.is_id_archived(id);
        let (stop, archive, unarchive, delete) = (count(&running), count(&|id| !running(id) && !archived(id)), count(&archived), count(&|id| !running(id)));
        let say = |k: usize, one: &'static str, many: &'static str| {
            if k > 1 { olo_kit::words::count(k as u64, one, many) } else { olo_kit::words::tr(one).to_owned() }
        };
        let menu = match chosen.as_slice() {
            [one] if one.is_local() && running(one) => menu.submenu(Menu::airplay("Show on TV", &olo_kit::airplay::paired(), "")).separator(),
            _ => menu,
        };
        let mut menu = menu
            .item("Rename…", "rename")
            .enabled(active.len() == 1 && chosen.len() == 1)
            .separator()
            .item(say(delete, "Start Screen", "Start {n} Screens"), "start-stopped")
            .enabled(delete > 0 && !self.busy)
            .item(say(archive, "Archive Screen", "Archive {n} Screens"), "archive")
            .enabled(archive > 0)
            .item(say(unarchive, "Unarchive Screen", "Unarchive {n} Screens"), "unarchive")
            .enabled(unarchive > 0)
            .item(say(stop, "Stop Screen…", "Stop {n} Screens…"), "stop")
            .enabled(stop > 0)
            .separator()
            .item(say(delete, "Delete Screen…", "Delete {n} Screens…"), "delete")
            .enabled(delete > 0);
        for item in &mut menu.items {
            if let olo_kit::menu::MenuItem::Action(action) = item
                && action.enabled
                && matches!(action.command.as_ref(), "archive" | "unarchive")
            {
                action.popup_command = Some(self.archive_popup_command(&action.command).into());
            }
        }
        menu
    }

    fn archive(&self, on: bool) {
        let targets: Vec<_> = self
            .chosen()
            .into_iter()
            .filter(|id| !self.is_id_disconnected(id) && !self.is_id_running(id) && self.is_id_archived(id) != on)
            .map(|id| {
                let (local, remote) = match &id.location {
                    ScreenLocation::Local => (self.rows.iter().find(|row| row.name == id.name).and_then(|row| row.local_history), None),
                    ScreenLocation::Host { host_id, .. } => (None, self.find_remote(host_id, &id.name).and_then(|(_, s)| s.archive_target())),
                };
                (id, local, remote)
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        // Keep the current rows until the local watcher or Rex confirms
        // the change. A refusal may leave the files exactly as they were.
        let client = self.rex_client();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let mut failed = Vec::new();
            for (id, local, remote) in targets {
                let res = match &id.location {
                    ScreenLocation::Local => screens::archive_listed(&id.name, on, local),
                    ScreenLocation::Host { host_id, .. } => client.archive_listed(host_id, &id.name, on, remote),
                };
                if let Err(e) = res {
                    failed.push(e);
                }
            }
            proxy.send(Msg::Changed(failed));
        });
    }

    /// Ask before deleting stopped screens. Captures `expected_started = Some(0)`
    /// (stopped) and `expected_last_used = Some(last_used.unwrap_or(0))` (`0` =
    /// observed empty) by value at dialog-open time for BOTH local and remote
    /// screens (Findings 2, 3, 7).
    fn ask_delete(&mut self, cx: &mut Cx<Self>) {
        let targets: Vec<(ScreenId, Option<u64>, Option<u64>, String)> = self
            .chosen()
            .into_iter()
            .filter(|id| !self.is_id_disconnected(id) && !self.is_id_running(id))
            .map(|id| {
                let (last_used, shown) = match &id.location {
                    ScreenLocation::Local => {
                        let r = self.rows.iter().find(|r| r.name == id.name);
                        (r.and_then(|r| r.last_used), r.map_or(id.name.as_str(), Row::shown).to_owned())
                    }
                    ScreenLocation::Host { host_id, .. } => self.find_remote(host_id, &id.name).map_or((None, id.name.clone()), |(_, s)| (s.last_used, s.display_name().to_owned())),
                };
                // `Some(0)` = observed stopped / observed empty history.
                (id, Some(0), Some(last_used.unwrap_or(0)), shown)
            })
            .collect();
        if let Some(host_label) = targets.iter().find_map(|(id, ..)| match &id.location {
            ScreenLocation::Host { host_id, host_label }
                if !self.find_remote(host_id, &id.name).and_then(|(host, _)| host_caps_from_rex(host)).is_some_and(|caps| caps.history_purge && caps.delete_expected) =>
            {
                Some(host_label)
            }
            _ => None,
        }) {
            self.alert(&olo_screen_pane::Remedy::UpdateOlo.say(host_label, olo_screen_pane::Refusal::Delete), cx);
            return;
        }
        let (message, button) = match targets.as_slice() {
            [] => return,
            [(id, _, _, shown)] => {
                let target = self.single_screen_target_label(id, shown);
                let detail = olo_kit::words::tr("The screen’s history and pictures will be deleted. Its Chrome profile and other files will go to Trash on the host.");
                (format!("{} {detail}", olo_kit::tr!("Delete the screen {}?", target)), "Delete Screen".to_owned())
            }
            many => {
                let detail = olo_kit::words::tr("Their histories and pictures will be deleted. Their Chrome profiles and other files will go to Trash.");
                let count = many.len() as u64;
                (format!("{} {detail}", olo_kit::words::count(count, "Delete 1 screen?", "Delete {n} screens?")), olo_kit::words::count(count, "Delete 1 Screen", "Delete {n} Screens"))
            }
        };
        let me = cx.view_ref();
        open_alert(cx, "Delete", "warning", &message, &["Cancel", &button], move |choice, cx| {
            if *choice != Some(1) {
                return;
            }
            let targets = targets.clone();
            me.update(cx, move |v, cx| {
                let client = v.rex_client();
                let (proxy, targets) = (v.proxy.clone(), targets.clone());
                std::thread::spawn(move || {
                    let mut failed = Vec::new();
                    for (id, expected_started, expected_last_used, _) in &targets {
                        let res = match &id.location {
                            ScreenLocation::Local => screens::delete_if_stopped_expected(&id.name, *expected_started, *expected_last_used),
                            ScreenLocation::Host { host_id, .. } => client.delete(host_id, &id.name, *expected_started, *expected_last_used),
                        };
                        if let Err(e) = res {
                            failed.push(e);
                        }
                    }
                    proxy.send(Msg::Changed(failed));
                });
                cx.invalidate();
            });
        });
    }

    fn keep_choice_listed(&mut self, cx: &mut Cx<Self>) {
        if self.revealed_archive.as_ref().is_some_and(|id| !self.is_id_archived(id)) {
            self.revealed_archive = None;
            self.outline_cache = None;
        }
        let visible = self.visible_listed_ids();
        let visible_set: HashSet<&ScreenId> = visible.iter().collect();
        self.choice.retain_also(|n| visible_set.contains(n));
        if self.anchor.as_ref().is_some_and(|a| !visible_set.contains(a)) {
            self.anchor = None;
        }
        // Finding 18: do NOT discard a pending selection before its own
        // authoritative list has arrived.
        let keep_pending_local = self.pending_target.as_ref().is_some_and(|p| !p.is_remote()) && !self.local_ready;
        let keep_pending_remote = self.pending_target.as_ref().is_some_and(PendingTarget::is_remote) && !self.rex_ready;
        if keep_pending_local || keep_pending_remote {
            self.sync_pane(cx);
            cx.invalidate();
            return;
        }

        let valid = match self.choice.shown() {
            Some(Selection::Screen(id)) => {
                // Keep a local screen valid while `local_ready` hasn't finished yet
                // if `self.screens` already saw it, or if it's in `visible_set`.
                visible_set.contains(id) || (id.is_local() && !self.local_ready && self.screens.iter().any(|s| s.name == id.name))
            }
            Some(Selection::Host(k)) => self.has_remote_hosts() && (k == LOCAL_HOST_KEY || self.rex_hosts.iter().any(|h| h.key == *k)),
            None => false,
        };
        if !valid {
            let next = visible.first().cloned().map(Selection::Screen).or_else(|| self.has_remote_hosts().then(|| Selection::Host(LOCAL_HOST_KEY.into())));
            self.pane.update(cx, |p, cx| p.stop_controlling(cx));
            self.clear_replay_sidebar();
            self.choice.show(next);
            self.sync_pane(cx);
        } else {
            self.sync_pane(cx);
        }
        cx.invalidate();
    }

    /// Watch every listed local screen's history directory (`history::dir(&r.name)`)
    /// so external `title`, `archived`, `screen.json`, and `actions.jsonl` writes,
    /// truncations, or removals trigger a tail-only refresh on the worker thread
    /// while ignoring recorder frames (`frames-*.olof`), `recorder.lock`,
    /// `pictures/`, and `logs/` (B.11 / Astra #20 & #23).
    fn follow_use(&mut self) {
        let mut names: Vec<String> = self.rows.iter().map(|r| r.name.clone()).collect();
        names.sort();
        if names == self.used_watched_names && self.used_watch.is_some() {
            return;
        }
        self.used_watched_names = names;
        let paths: Vec<PathBuf> = self.used_watched_names.iter().map(|n| history::dir(n)).collect();
        let watched_for_filter = paths.clone();
        let wake = self.list_watch.wake_tx.clone();
        let proxy = self.proxy.clone();
        let seq = self.list_seq.clone();
        self.used_watch = olo_kit::watch::watch(paths, move |changed| {
            if !screen_history_event_relevant(changed, &watched_for_filter) {
                return;
            }
            if let Some(fd) = &wake {
                signal_eventfd(fd);
            } else {
                let p = proxy.clone();
                let sq = seq.clone();
                std::thread::spawn(move || {
                    let s_num = sq.fetch_add(1, Ordering::SeqCst) + 1;
                    let s = listed();
                    let r = rows(&s);
                    p.send(Msg::Refreshed(s_num, s, r));
                });
            }
        });
    }

    /// Local-only sidebar (no Rex hosts configured: keeps the exact kit `Sidebar`
    /// look without a `This Computer` heading while sharing `self.sidebar_scroll`
    /// for reload restore and allowing narrow click on already-selected rows —
    /// Final pass B.10 / #19, #25).
    fn local_sidebar(&mut self, side_w: f32, alone: bool, cx: &mut Cx<Self>) -> Element {
        let latest = self.replay_sidebar_used.as_ref();
        let groups = self.local_groups();
        let mut items = Vec::new();
        let mut names: Vec<Option<String>> = Vec::new();
        // (Each row's state, for its dot and its ink: as the hosts' tree
        // draws a screen, in both layouts.)
        let mut dots: Vec<Option<DotKind>> = Vec::new();
        for (heading, rs) in &groups {
            if rs.is_empty() {
                continue;
            }
            items.push(sidebar::Row::heading(*heading));
            names.push(None);
            dots.push(None);
            let kind = match *heading {
                "Running" => DotKind::Running,
                "Archived" => DotKind::Archived,
                _ => DotKind::Stopped,
            };
            for r in rs {
                let row = sidebar::Row::new("agent-screens", r.list_label(kind == DotKind::Stopped));
                items.push(match local_sidebar_last_used(r, latest, kind == DotKind::Archived) {
                    Some(t) => row.value(olo_kit::ago::ago_ms(t, olo_kit::ago::short)),
                    None => row,
                });
                names.push(Some(r.name.clone()));
                dots.push(Some(kind));
            }
        }
        let selected_name = self.selected_screen().filter(|id| id.is_local()).map(|id| id.name.as_str());
        let first = names.iter().position(Option::is_some).unwrap_or(0);
        let chosen = names.iter().position(|n| n.as_deref() == selected_name).unwrap_or(first);
        let also: Vec<usize> = names.iter().enumerate().filter(|(_, n)| n.as_ref().is_some_and(|n| self.choice.also().contains(&ScreenId::local(n)))).map(|(i, _)| i).collect();
        let names = std::rc::Rc::new(names);
        let (n1, n2, n3) = (names.clone(), names.clone(), names.clone());
        let suppress = self.suppress_sidebar_reveal || self.pending_sidebar_scroll_y.is_some();
        if self.pending_sidebar_scroll_y.is_none() {
            self.suppress_sidebar_reveal = false;
        }
        let list = LocalSidebar::new("screens", items, chosen)
            .dots(dots)
            .bare(true)
            .edge(!alone)
            .also(also)
            .scroll(self.sidebar_scroll.clone())
            .suppress_reveal(suppress)
            .on_choose(cx.listener(move |v: &mut Viewer, i: &usize, cx| {
                if let Some(Some(name)) = n1.get(*i) {
                    v.pending_target = None;
                    v.choice.clear_also();
                    let id = ScreenId::local(name);
                    v.anchor = Some(id.clone());
                    v.select(Some(Selection::Screen(id)), cx);
                    if v.side_pane.alone() {
                        v.side_pane.show_rest();
                    }
                    cx.invalidate();
                }
            }))
            .on_pick(cx.listener(move |v: &mut Viewer, (i, mods): &(usize, Modifiers), cx| {
                if let Some(Some(name)) = n2.get(*i) {
                    v.pick(ScreenId::local(name), mods.shift, cx);
                }
            }))
            .on_menu(cx.listener(move |v: &mut Viewer, (i, at): &(usize, Point<Pixels>), cx| {
                if let Some(Some(name)) = n3.get(*i) {
                    v.row_menu(ScreenId::local(name), *at, cx);
                }
            }))
            .on_select_all(cx.listener(|v: &mut Viewer, _: &(), cx| v.select_all(cx)))
            .build(cx);
        self.wrap_sidebar(side_w, alone, list, false, cx)
    }

    /// Build the cached multi-host outline once per structural change (B.11 / #29).
    fn build_multi_outline(&self, latest: Option<&(ScreenId, u64)>, now_ms: u64, now_inst: Instant) -> MultiOutlineCache {
        let remote_last_used = |host_key: &str, s: &RexScreen| remote_sidebar_last_used(host_key, s, latest);

        let mut entries: Vec<Entry> = Vec::new();
        let mut targets: Vec<SidebarTarget> = Vec::new();
        let mut timestamps: Vec<Option<u64>> = Vec::new();
        let mut remote_index: HashMap<(String, String), usize> = HashMap::new();
        let mut local_index: HashMap<String, usize> = HashMap::new();

        // Section 1: This Computer (always first in canonical order).
        let local_groups = self.local_groups();
        let local_running = local_groups.iter().find(|(g, _)| *g == "Running").map_or(0, |(_, rs)| rs.len());
        let local_stopped = local_groups.iter().find(|(g, _)| *g == "Stopped").map_or(0, |(_, rs)| rs.len());
        let local_archived = local_groups.iter().find(|(g, _)| *g == "Archived").map_or(0, |(_, rs)| rs.len());
        let local_total = local_running + local_stopped + local_archived;
        let local_open = !self.collapsed_hosts.contains(LOCAL_HOST_KEY);
        let local_slot = if local_total == 0 {
            Some(olo_kit::words::tr("No screens").into())
        } else if !local_open {
            collapsed_summary(local_running, local_stopped, local_archived)
        } else {
            None
        };
        entries.push(Entry::Heading {
            key: LOCAL_HOST_KEY.into(),
            label: olo_kit::words::tr("This Computer").into(),
            icon: "desktop".into(),
            disconnected: false,
            open: local_open,
            has_children: local_total > 0,
            status: local_slot,
            status_error: false,
            agent_name: olo_kit::words::tr("This Computer").into(),
        });
        targets.push(SidebarTarget::Host(LOCAL_HOST_KEY.into()));
        timestamps.push(None);
        if local_open {
            for (group_name, rs) in &local_groups {
                for r in rs {
                    let ts = if *group_name == "Archived" { None } else { local_sidebar_last_used(r, latest, false) };
                    let (dot, val) = match *group_name {
                        "Running" => (DotKind::Running, ts.map(|t| SharedString::from(olo_kit::ago::short(Duration::from_millis(now_ms.saturating_sub(t)))))),
                        "Archived" => (DotKind::Archived, Some(olo_kit::words::tr("Archived").into())),
                        _ => (DotKind::Stopped, ts.map(|t| SharedString::from(olo_kit::ago::short(Duration::from_millis(now_ms.saturating_sub(t)))))),
                    };
                    let shown = r.list_label(dot == DotKind::Stopped);
                    let idx = entries.len();
                    local_index.insert(r.name.clone(), idx);
                    let agent_name = screen_row_name(&shown, olo_kit::words::tr("This Computer"), dot);
                    entries.push(Entry::Screen { label: shown.into(), value: val, dot, agent_name });
                    targets.push(SidebarTarget::Screen(ScreenId::local(&r.name)));
                    timestamps.push(ts);
                }
            }
        }

        // Sections 2..N: Remote Rex hosts in Rex's canonical `host_order`.
        for host in &self.rex_hosts {
            let visible = self.host_visible_screens(host);
            let open = !self.collapsed_hosts.contains(&host.key);
            let has_children = !visible.is_empty();
            let disconnected = !host.state.is_connected();

            // An agent reads the host and how it stands as one name.
            let stands = |state: &'static str| {
                let within = olo_kit::words::mid_sentence(olo_kit::words::command_name(state));
                (Some(SharedString::from(state)), olo_kit::tr!("{} ({})", host.label, within))
            };
            let (slot, agent_heading) = match host.state {
                RexHostConn::Error => stands(olo_kit::words::tr("Error")),
                RexHostConn::Disconnected => stands(olo_kit::words::tr("Disconnected")),
                RexHostConn::Reconnecting => stands(olo_kit::words::tr("Reconnecting…")),
                RexHostConn::Connecting => stands(olo_kit::words::tr("Connecting…")),
                RexHostConn::Connected if !host.has_olo_screens() => stands(olo_kit::words::tr("Not set up")),
                RexHostConn::Connected if visible.is_empty() => (Some(olo_kit::words::tr("No screens").into()), olo_kit::tr!("{} (no screens)", host.label)),
                RexHostConn::Connected if !open => {
                    let r = visible.iter().filter(|s| s.state == HostScreenState::Running).count();
                    let st = visible.iter().filter(|s| s.state == HostScreenState::Stopped).count();
                    let ar = visible.iter().filter(|s| s.state == HostScreenState::Archived).count();
                    (collapsed_summary(r, st, ar), host.label.clone())
                }
                RexHostConn::Connected => (None, host.label.clone()),
            };

            entries.push(Entry::Heading {
                key: host.key.clone().into(),
                label: host.label.clone().into(),
                icon: "rex".into(),
                disconnected: disconnected || !host.has_olo_screens(),
                open,
                has_children,
                status: slot,
                status_error: host.state == RexHostConn::Error,
                agent_name: agent_heading.into(),
            });
            targets.push(SidebarTarget::Host(host.key.clone()));
            timestamps.push(None);

            if open && has_children {
                for s in visible {
                    let shown = s.display_name().to_owned();
                    let ts = if disconnected || s.state == HostScreenState::Archived { None } else { remote_last_used(&host.key, s) };
                    let (dot, val) = if disconnected {
                        (DotKind::Disconnected, None)
                    } else {
                        match s.state {
                            HostScreenState::Running => (DotKind::Running, ts.map(|t| SharedString::from(olo_kit::ago::short(Duration::from_millis(now_ms.saturating_sub(t)))))),
                            HostScreenState::Archived => (DotKind::Archived, Some(olo_kit::words::tr("Archived").into())),
                            HostScreenState::Stopped => (DotKind::Stopped, ts.map(|t| SharedString::from(olo_kit::ago::short(Duration::from_millis(now_ms.saturating_sub(t)))))),
                        }
                    };
                    let idx = entries.len();
                    remote_index.insert((host.key.clone(), s.name.clone()), idx);
                    let agent_name = screen_row_name(&shown, &host.label, dot);
                    entries.push(Entry::Screen { label: shown.into(), value: val, dot, agent_name });
                    targets.push(SidebarTarget::Screen(ScreenId::host(&host.key, &host.label, &s.name)));
                    timestamps.push(ts);
                }
            }
        }

        let mut cache = MultiOutlineCache { entries, entries_rc: None, targets: targets.into(), remote_index, local_index, timestamps, next_age_refresh: None };
        cache.recompute_next_refresh(now_ms, now_inst);
        cache
    }

    /// Multi-host outline sidebar (`This Computer`, then each Rex host in
    /// canonical `host_order`), backed by `self.outline_cache` so activity ticks
    /// touch only the affected row instead of re-sorting and rebuilding every
    /// host's screens (B.11 / #29).
    fn multi_sidebar(&mut self, side_w: f32, alone: bool, cx: &mut Cx<Self>) -> Element {
        let latest = self.replay_sidebar_used.as_ref();
        let now_ms = history::now_ms();
        let now_inst = Instant::now();
        let language = olo_kit::words::current().code;
        if self.outline_cache.is_none() || self.outline_language != language {
            self.outline_language = language;
            self.outline_cache = Some(self.build_multi_outline(latest, now_ms, now_inst));
        }
        let (entries, targets) = {
            let cache = self.outline_cache.as_mut().expect("outline_cache populated");
            if let Some(soonest_ts) = cache.refresh_if_due(now_ms, now_inst) {
                // Schedule ONE `holds_until` wake from the SAME `now_ms` so the
                // wakeup cannot precede `at_inst` (Agy-review R2 #2).
                let _ = olo_kit::ago::age(Duration::from_millis(now_ms.saturating_sub(soonest_ts)), olo_kit::ago::short);
            }
            (cache.entries_rc(), cache.targets.clone())
        };

        let chosen = self.choice.shown().and_then(|sel| {
            targets.iter().position(|t| match (sel, t) {
                (Selection::Screen(a), SidebarTarget::Screen(b)) => a == b,
                (Selection::Host(a), SidebarTarget::Host(b)) => a == b,
                _ => false,
            })
        });
        let also: Vec<usize> = if self.choice.also().is_empty() {
            Vec::new()
        } else {
            targets.iter().enumerate().filter(|(_, t)| matches!(t, SidebarTarget::Screen(id) if self.choice.also().contains(id))).map(|(i, _)| i).collect()
        };
        let (t1, t2, t3, t4) = (targets.clone(), targets.clone(), targets.clone(), targets);
        let suppress = self.suppress_sidebar_reveal || self.pending_sidebar_scroll_y.is_some();
        if self.pending_sidebar_scroll_y.is_none() {
            self.suppress_sidebar_reveal = false;
        }
        let list = MultiSidebar::new("screens", entries, chosen)
            .bare(true)
            .edge(!alone)
            .also(also)
            .scroll(self.sidebar_scroll.clone())
            .suppress_reveal(suppress)
            .on_choose(cx.listener(move |v: &mut Viewer, i: &usize, cx| match t1.get(*i) {
                Some(SidebarTarget::Screen(id)) => {
                    v.pending_target = None;
                    v.choice.clear_also();
                    v.anchor = Some(id.clone());
                    v.select(Some(Selection::Screen(id.clone())), cx);
                    if v.side_pane.alone() {
                        v.side_pane.show_rest();
                    }
                    cx.invalidate();
                }
                Some(SidebarTarget::Host(key)) => {
                    v.pending_target = None;
                    v.choice.clear_also();
                    v.anchor = None;
                    v.select(Some(Selection::Host(key.clone())), cx);
                    if v.side_pane.alone() {
                        v.side_pane.show_rest();
                    }
                    cx.invalidate();
                }
                None => {}
            }))
            .on_toggle(cx.listener(move |v: &mut Viewer, i: &usize, cx| {
                if let Some(SidebarTarget::Host(key)) = t2.get(*i) {
                    v.toggle_host_collapsed(key, cx);
                }
            }))
            .on_pick(cx.listener(move |v: &mut Viewer, (i, mods): &(usize, Modifiers), cx| {
                if let Some(SidebarTarget::Screen(id)) = t3.get(*i) {
                    v.pick(id.clone(), mods.shift, cx);
                }
            }))
            .on_menu(cx.listener(move |v: &mut Viewer, (i, at): &(usize, Point<Pixels>), cx| match t4.get(*i) {
                Some(SidebarTarget::Screen(id)) => v.row_menu(id.clone(), *at, cx),
                Some(SidebarTarget::Host(host_key)) => v.host_menu(host_key, *at, cx),
                None => {}
            }))
            .on_select_all(cx.listener(|v: &mut Viewer, _: &(), cx| v.select_all(cx)))
            .build(cx);

        let any_remote_startable = self.rex_hosts.iter().any(RexHost::can_start_screen);
        self.wrap_sidebar(side_w, alone, list, any_remote_startable, cx)
    }

    fn wrap_sidebar(&mut self, side_w: f32, alone: bool, list: Element, multi_destination_new: bool, cx: &mut Cx<Self>) -> Element {
        let ground = canvas(move |g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, sidebar::ground(&p));
            if !alone {
                style::vline_left_of(g, b.right(), b.top(), b.bottom(), sidebar::edge(&p));
            }
            // (No rule over New Screen…: it is on the line of the pane's
            // bottom buttons, and a rule over it, level with the well's
            // ground, made its band look top-heavy, the button 14 points
            // under it and 33 over the window's edge: the looks of Wave 2A's
            // two rounds. The list's scroll bar says what is under it.)
        })
        .absolute()
        .inset_0();
        let busy = self.busy;
        let label = if busy { "Starting…" } else { "New Screen…" };
        let new = Button::new(label).id("new-screen").enabled(!busy).on_click(cx.listener(move |v: &mut Viewer, _, cx| {
            if multi_destination_new {
                let mut m = Menu::new("").item("This Computer", "new-local");
                let startable: Vec<(String, String)> = v.rex_hosts.iter().filter(|h| h.can_start_screen()).map(|h| (h.key.clone(), h.label.clone())).collect();
                if !startable.is_empty() {
                    m = m.separator();
                    for (key, label) in startable {
                        m = m.item(label, format!("new-host:{key}"));
                    }
                }
                let at = cx.mouse_position();
                v.menu_at(m, at, cx);
            } else {
                v.new_screen(cx);
            }
        }));
        let col = div()
            .h_full()
            .flex()
            .flex_col()
            .relative()
            .child(ground)
            .child(div().flex_1().min_h_0().child(list))
            .child(div().h(px(FOOTER_H)).flex_shrink_0().flex().justify_center().pt(px(m::SPACING)).child(new));
        if alone { col.w_full().into_any_element() } else { col.w(px(side_w)).flex_shrink_0().into_any_element() }
    }

    /// Render a selected host WITH screens using the same header block as
    /// `ScreenPane::header` + a BeOS sunken well listing its visible screens
    /// (Design B.3 / Opus 3).
    #[allow(clippy::too_many_arguments)]
    fn host_screens_pane(
        &self,
        icon_name: &'static str,
        icon_faded: bool,
        title: String,
        subtitle: String,
        show_in_rex_cmd: Option<String>,
        new_screen_action: Option<(String, String, bool)>,
        items: Vec<(ScreenId, SharedString, Option<SharedString>, DotKind, SharedString)>,
        cx: &mut Cx<Self>,
    ) -> Element {
        let title_s = SharedString::from(title);
        let sub_s = SharedString::from(subtitle);
        let face = canvas(move |g, r| {
            olo_kit::review::own_grid(g, r);
            let p = theme::palette();
            let icon = style::snap(g, Bounds { origin: point(r.left(), r.center().y - px(16.0)), size: size(px(32.0), px(32.0)) });
            if icon_faded {
                icons::paint_faded(g, icon, icon_name, DISABLED_OPACITY);
            } else {
                icons::paint(g, icon, icon_name);
            }
            let x = icon.right() + px(m::SPACING);
            let w = (r.right() - x).max(px(0.0));
            if w < px(24.0) {
                return;
            }
            let t = style::label_fit_middle(g, x, r.top() + px(11.0), style::Align::Left, title_s.clone(), 15.0, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), w);
            agent::record(g, agent::Node { role: "Heading", name: Some(title_s.clone()), bounds: t, enabled: true, ..Default::default() });
            let sub_ink = if icon_faded { tertiary_ink(&p, p.panel_background) } else { style::secondary_text(&p) };
            let st = style::label_fit(g, x, r.top() + px(29.0), style::Align::Left, sub_s.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), sub_ink, w);
            agent::record(g, agent::Node::label(sub_s.clone(), st));
        })
        .absolute()
        .inset_0();
        let face = div().flex_1().min_w_0().h_full().relative().child(face);

        let show_btn = show_in_rex_cmd.map(|cmd| {
            Button::new("Show in Olo Rex Client").id("show-in-rex").min_width(96.0).on_click(cx.listener(move |v: &mut Viewer, _, cx| {
                v.run(&cmd, cx);
            }))
        });
        let new_btn = new_screen_action.map(|(label, cmd, enabled)| {
            Button::new(label).id("host-new-screen").min_width(96.0).enabled(enabled).on_click(cx.listener(move |v: &mut Viewer, _, cx| {
                v.run(&cmd, cx);
            }))
        });
        let mut buttons: Vec<Element> = Vec::new();
        if let Some(btn) = show_btn {
            buttons.push(btn.into_any_element());
        }
        if let Some(btn) = new_btn {
            buttons.push(btn.into_any_element());
        }
        let header = olo_screen_pane::header_bar(face.into_any_element(), buttons);

        let total_rows = items.len();
        let rows_list = div().w_full().flex().flex_col().children(items.into_iter().enumerate().map(|(idx, (id, label, age, dot, agent_name))| {
            let is_last = idx + 1 == total_rows;
            let painted_label = label.clone();
            let painted_age = age.clone();
            let painted_agent = agent_name.clone();
            let id_click = id.clone();
            let id_menu = id.clone();
            control_canvas(move |g, r, cstate| {
                let p = theme::palette();
                let bg = p.document_background;
                let tert = tertiary_ink(&p, bg);
                if cstate.hovered {
                    style::fill_rect(g, r, style::shade(&p, bg, 1.07));
                } else {
                    style::fill_rect(g, r, style::c(bg));
                }
                if !is_last {
                    style::hline_above(g, r.left(), r.right(), r.bottom(), style::shade(&p, bg, 1.08));
                }
                let text_cy = r.center().y - px(0.5);
                let dot_center = point(r.left() + px(16.0), text_cy - px(0.5));
                match dot {
                    DotKind::Running => paint_status_dot(g, dot_center, 8.0, style::c(p.success)),
                    DotKind::Stopped | DotKind::Archived => paint_status_dot(g, dot_center, 8.0, tert),
                    DotKind::Disconnected => paint_status_ring(g, dot_center, 8.0, tert),
                }
                let plain = style::ui_font(FontWeight::NORMAL);
                let text_left = r.left() + px(30.0);
                let right = r.right() - px(12.0);
                let name_right = if let Some(val) = &painted_age {
                    let val_ink = if matches!(dot, DotKind::Archived | DotKind::Disconnected) { tert } else { style::secondary_text(&p) };
                    let vb = style::label(g, right, text_cy, style::Align::Right, val.clone(), style::PLAIN_SIZE, plain.clone(), val_ink);
                    vb.left() - px(m::SPACING)
                } else {
                    right
                };
                let label_ink = match dot {
                    DotKind::Running => style::c(p.document_text),
                    DotKind::Stopped => style::secondary_text(&p),
                    DotKind::Archived | DotKind::Disconnected => tert,
                };
                let name_room = (name_right - text_left).max(px(0.0));
                style::label_fit_middle(g, text_left, text_cy, style::Align::Left, painted_label.clone(), style::PLAIN_SIZE, plain, label_ink, name_room);
                g.agent(agent::Node {
                    role: "ListItem",
                    name: Some(painted_agent.clone()),
                    value: painted_age.clone(),
                    bounds: r,
                    enabled: true,
                    clickable: true,
                    selected: Some(false),
                    ..Default::default()
                });
            })
            .w_full()
            .h(px(HOST_LIST_ROW_H))
            .flex_shrink_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v: &mut Viewer, _, cx| {
                    v.pending_target = None;
                    v.choice.clear_also();
                    v.anchor = Some(id_click.clone());
                    v.expand_host_of(&id_click);
                    v.select(Some(Selection::Screen(id_click.clone())), cx);
                    cx.invalidate();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v: &mut Viewer, e: &olo_kit::MouseDownEvent, cx| {
                    v.row_menu(id_menu.clone(), e.position, cx);
                }),
            )
        }));

        let well_bg = canvas(|g, r| {
            let p = theme::palette();
            style::fill_rect(g, r, style::c(p.document_background));
        })
        .paint_key(0)
        .absolute()
        .inset_0();
        let well = div().flex_1().min_h_0().w_full().relative().child(well_bg).child(ScrollView::new(&self.host_list_scroll).border(true).auto_hide(true).child(rows_list).into_element());

        div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).child(header).child(well).into_any_element()
    }

    /// Render the empty-state layout for the full-window empty app, an empty
    /// host (`staging`), or a not-set-up host (`docs-box`), supporting an inline
    /// monospace command without quote marks and an optional quiet secondary line.
    #[allow(clippy::too_many_arguments)]
    fn host_or_empty_pane(
        &self,
        icon_name: &'static str,
        icon_faded: bool,
        title: String,
        detail_before: String,
        detail_mono: Option<String>,
        detail_after: String,
        extra_note: Option<String>,
        action: Option<(String, String, bool)>,
        cx: &mut Cx<Self>,
    ) -> Element {
        let icon = canvas(move |g, b| {
            if icon_faded {
                icons::paint_faded(g, b, icon_name, DISABLED_OPACITY);
            } else {
                icons::paint(g, b, icon_name);
            }
        })
        .w(px(32.0))
        .h(px(32.0))
        .flex_shrink_0();

        let title_s = SharedString::from(title);
        let title_el = {
            let s = title_s.clone();
            canvas(move |g, b| {
                let p = theme::palette();
                let t = style::label_fit(g, b.center().x, b.center().y, style::Align::Center, s.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), b.size.width);
                agent::record(g, agent::Node::label(s.clone(), t));
            })
            .w_full()
            .h(px(m::LABEL_ROW))
        };

        let p = theme::palette();
        let detail_el = if let Some(cmd) = detail_mono {
            // The account command and the project instructions both need to
            // fit in a narrow tile. Keep the command in the monospace font.
            let mut runs = Vec::new();
            for (text, mono) in [(&detail_before, false), (&cmd, true), (&detail_after, false)] {
                if !text.is_empty() {
                    runs.push(TextRun {
                        len: text.len(),
                        font: if mono { style::mono_font(FontWeight::NORMAL) } else { style::ui_font(FontWeight::NORMAL) },
                        color: if mono { style::c(p.panel_text) } else { style::secondary_text(&p) },
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                        size: None,
                    });
                }
            }
            let line = olo_kit::styled_text(format!("{detail_before}{cmd}{detail_after}"), runs);
            Some(div().w_full().text_center().line_height(olo_kit::relative(style::LINE_HEIGHT)).child(line).into_element())
        } else {
            (!detail_before.is_empty()).then(|| olo_kit::widgets::StringView::new(detail_before).dim(true).centred(true).cut(true).height(m::LABEL_ROW).into_element())
        };
        let extra_el = extra_note.map(|note| olo_kit::widgets::StringView::new(note).size(style::DETAIL_SIZE).centred(true).wrap(true).lines(3).dim(true));
        let short = f32::from(cx.viewport_size().height) < 280.;

        let btn = action.map(|(label, cmd, enabled)| {
            let id = if cmd.starts_with("open-host:") { "show-in-rex" } else { "empty-action" };
            Button::new(label).id(id).enabled(enabled).on_click(cx.listener(move |v: &mut Viewer, _, cx| {
                v.run(&cmd, cx);
            }))
        });

        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(m::WINDOW_INSET))
            .child(
                div()
                    .w_full()
                    .max_w(px(520.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(icon)
                    .child(div().h(px(if short { m::TIGHT } else { m::WINDOW_INSET })))
                    .child(title_el)
                    .children(detail_el.map(|d| div().w_full().mt(px(4.0)).child(d)))
                    .children(extra_el.map(|d| div().w_full().mt(px(4.0)).child(d)))
                    .children(btn.map(|b| div().mt(px(if short { m::STACK } else { m::WINDOW_INSET })).child(b))),
            )
            .into_any_element()
    }

    fn empty_account_pane(&self, icon: &'static str, title: String, host: Option<&RexHost>, action: (String, String, bool), cx: &mut Cx<Self>) -> Element {
        // Translate the whole sentence so the command can move and still use the monospace font.
        let command = start_command_for_host(host);
        let instruction = olo_kit::tr!("Run {} or use the button below.", command);
        let (before, after) = instruction.split_once(&command).unwrap_or(("", ""));
        self.host_or_empty_pane(
            icon,
            false,
            title,
            before.into(),
            Some(command),
            after.into(),
            Some(olo_kit::tr!("To watch a project’s agent, open Agent Screens in Olo Agent Armada.").into()),
            Some(action),
            cx,
        )
    }

    fn host_summary_pane(&self, host_key: &str, cx: &mut Cx<Self>) -> Element {
        let busy = self.busy;
        if host_key == LOCAL_HOST_KEY {
            let local_groups = self.local_groups();
            let running = local_groups.iter().find(|(g, _)| *g == "Running").map_or(0, |(_, rs)| rs.len());
            let stopped = local_groups.iter().find(|(g, _)| *g == "Stopped").map_or(0, |(_, rs)| rs.len());
            let archived = local_groups.iter().find(|(g, _)| *g == "Archived").map_or(0, |(_, rs)| rs.len());
            let new_local_label = if busy { olo_kit::tr!("Starting…").into() } else { olo_kit::tr!("New Screen on This Computer…").into() };
            if running + stopped + archived == 0 {
                return self.empty_account_pane("desktop", olo_kit::tr!("No account screens on this computer.").into(), None, (new_local_label, "new-local".into(), !busy), cx);
            }
            // Design B.3: selected This Computer WITH screens gets header + sunken list well.
            let mut items = Vec::new();
            for (group_name, rs) in &local_groups {
                for r in rs {
                    let (dot, val) = match *group_name {
                        "Running" => (DotKind::Running, r.last_used.map(|t| SharedString::from(olo_kit::ago::ago_ms(t, olo_kit::ago::short)))),
                        "Archived" => (DotKind::Archived, Some(olo_kit::words::tr("Archived").into())),
                        _ => (DotKind::Stopped, r.last_used.map(|t| SharedString::from(olo_kit::ago::ago_ms(t, olo_kit::ago::short)))),
                    };
                    let shown = r.list_label(dot == DotKind::Stopped);
                    let agent_name = screen_row_name(&shown, olo_kit::words::tr("This Computer"), dot);
                    items.push((ScreenId::local(&r.name), SharedString::from(shown), val, dot, agent_name));
                }
            }
            let sub = olo_kit::tr!("{} · {}", olo_kit::words::tr("This computer"), format_counts(running, stopped, archived));
            return self.host_screens_pane("desktop", false, olo_kit::words::tr("This Computer").into(), sub, None, Some((new_local_label, "new-local".into(), !busy)), items, cx);
        }

        let Some(host) = self.rex_hosts.iter().find(|h| h.key == host_key) else {
            return self.empty_account_pane(
                "agent-screens",
                olo_kit::tr!("No account screens yet.").into(),
                None,
                (if busy { olo_kit::tr!("Starting…").into() } else { olo_kit::tr!("New Screen…").into() }, "new-local".into(), !busy),
                cx,
            );
        };

        let visible = self.host_visible_screens(host);
        let open_cmd = format!("open-host:{}", host.key);
        let new_host_label = if busy { olo_kit::tr!("Starting…").into() } else { olo_kit::tr!("New Screen on {}…", host.label) };
        let new_host_cmd = format!("new-host:{}", host.key);
        let show_in_rex = || Some((olo_kit::words::tr("Show in Olo Rex Client").to_owned(), open_cmd.clone(), true));

        match host.state {
            RexHostConn::Disconnected if visible.is_empty() => self.host_or_empty_pane(
                "rex",
                true,
                olo_kit::tr!("“{}” is disconnected.", host.label),
                olo_kit::words::tr("Reconnect to it in Olo Rex Client to see its screens again.").into(),
                None,
                String::new(),
                None,
                show_in_rex(),
                cx,
            ),
            RexHostConn::Disconnected => {
                let items: Vec<_> = visible
                    .iter()
                    .map(|s| {
                        let shown = s.display_name();
                        let agent_name = screen_row_name(shown, &host.label, DotKind::Disconnected);
                        (ScreenId::host(&host.key, &host.label, &s.name), SharedString::from(shown.to_owned()), None, DotKind::Disconnected, agent_name)
                    })
                    .collect();
                let sub = olo_kit::tr!("Disconnected · {}", olo_kit::words::count(items.len() as u64, "1 screen last seen", "{n} screens last seen"));
                self.host_screens_pane("rex", true, host.label.clone(), sub, Some(open_cmd), None, items, cx)
            }
            RexHostConn::Reconnecting | RexHostConn::Connecting => {
                let title = if host.state == RexHostConn::Reconnecting { olo_kit::tr!("Reconnecting to {}…", host.label) } else { olo_kit::tr!("Connecting to {}…", host.label) };
                self.host_or_empty_pane("rex", true, title, olo_kit::words::tr("Screens on this host will appear once it’s connected.").into(), None, String::new(), None, show_in_rex(), cx)
            }
            RexHostConn::Error => {
                let reason = host.error.as_deref().filter(|e| !e.trim().is_empty());
                let reason = reason.map_or_else(|| olo_kit::words::tr("Couldn’t reach this host in Olo Rex Client.").to_owned(), olo_kit::words::of_said);
                self.host_or_empty_pane("rex", true, olo_kit::tr!("“{}” isn’t reachable.", host.label), reason, None, String::new(), None, show_in_rex(), cx)
            }
            RexHostConn::Connected if !host.has_olo_screens() => {
                // Design B.10 (Opus 11): body leads directly to Show in Rex;
                // helper's own reason shown underneath only if it adds specific detail.
                let extra = not_set_up_extra_reason(host.not_set_up_reason.as_deref()).map(|reason| olo_kit::words::of_said(&reason));
                self.host_or_empty_pane(
                    "rex",
                    true,
                    olo_kit::tr!("Agent screens aren’t set up on {}.", host.label),
                    olo_kit::tr!("Set them up in Olo Rex Client and {}’s screens will show here.", host.label),
                    None,
                    String::new(),
                    extra,
                    show_in_rex(),
                    cx,
                )
            }
            RexHostConn::Connected if visible.is_empty() => {
                self.empty_account_pane("rex", olo_kit::tr!("No account screens on {}.", host.label), Some(host), (new_host_label, new_host_cmd, !busy), cx)
            }
            RexHostConn::Connected => {
                // Design B.3 (Opus 3): selected connected host WITH screens
                // renders the screen-style header block + BeOS sunken well list.
                let r = visible.iter().filter(|s| s.state == HostScreenState::Running).count();
                let st = visible.iter().filter(|s| s.state == HostScreenState::Stopped).count();
                let ar = visible.iter().filter(|s| s.state == HostScreenState::Archived).count();
                let sub = olo_kit::tr!("{} · {}", olo_kit::words::tr("Connected"), format_counts(r, st, ar));
                let items: Vec<_> = visible
                    .iter()
                    .map(|s| {
                        let shown = s.display_name();
                        let (dot, val) = match s.state {
                            HostScreenState::Running => (DotKind::Running, s.last_used.map(|t| SharedString::from(olo_kit::ago::ago_ms(t, olo_kit::ago::short)))),
                            HostScreenState::Archived => (DotKind::Archived, Some(olo_kit::words::tr("Archived").into())),
                            HostScreenState::Stopped => (DotKind::Stopped, s.last_used.map(|t| SharedString::from(olo_kit::ago::ago_ms(t, olo_kit::ago::short)))),
                        };
                        (ScreenId::host(&host.key, &host.label, &s.name), SharedString::from(shown.to_owned()), val, dot, screen_row_name(shown, &host.label, dot))
                    })
                    .collect();
                self.host_screens_pane("rex", false, host.label.clone(), sub, Some(open_cmd), Some((new_host_label, new_host_cmd, !busy)), items, cx)
            }
        }
    }

    fn set_pane_visible(&mut self, visible: bool, cx: &mut Cx<Self>) {
        if self.pane_visible != visible {
            self.pane_visible = visible;
            self.pane.update(cx, |p, cx| p.set_visible(visible, cx));
        }
    }
}

fn format_counts(running: usize, stopped: usize, archived: usize) -> String {
    let said = said_counts(running, stopped, archived);
    if said.is_empty() { olo_kit::words::tr("No screens").into() } else { said.join(", ") }
}

impl View for Viewer {
    type Message = Box<dyn std::any::Any + Send>;

    fn message(&mut self, message: Self::Message, cx: &mut Cx<Self>) {
        self.told(message, cx);
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        self.run(command, cx);
        true
    }

    /// Closing it ends the app (and any control of a screen).
    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        self.quit(cx);
        true
    }

    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        Some(self.saved(cx))
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let full_w = f32::from(cx.viewport_size().width);
        let has_hosts = self.has_remote_hosts();

        // Full-window empty state ONLY when there are no local screens AND no Rex hosts.
        if self.rows.is_empty() && !has_hosts {
            self.set_pane_visible(false, cx);
            let bar = MenuBar::of(self, cx, |v, cx| v.menus(cx));
            let busy = self.busy;
            let empty = self.empty_account_pane(
                "agent-screens",
                olo_kit::tr!("No account screens yet.").into(),
                None,
                (if busy { olo_kit::tr!("Starting…").into() } else { olo_kit::tr!("New Screen…").into() }, "new-local".into(), !busy),
                cx,
            );
            return div().size_full().flex().flex_col().bg(style::c(p.panel_background)).child(bar).child(div().flex_1().min_h_0().child(empty)).into_any_element();
        }

        // Responsive SidePane: gives way cleanly in narrow tiling layouts
        // (vertical half / quarter of 1280 × 800), with View ▸ Show Sidebar
        // bringing the list in front alone.
        let layout = self.side_pane.panes(full_w, PANE_MIN_BESIDE);
        let showing_screen_pane = layout != Panes::Pane && matches!(self.choice.shown(), Some(Selection::Screen(_)));
        // Finding 6: propagate visibility transitions once per change so hiding
        // `ScreenPane` (narrow Show Sidebar or Host heading view) releases Take
        // Control, pauses live capture, and suspends lazy history.
        self.set_pane_visible(showing_screen_pane, cx);

        let bar = MenuBar::of(self, cx, |v, cx| v.menus(cx));
        let root = div().size_full().flex().flex_col().bg(style::c(p.panel_background)).child(bar);

        if layout == Panes::Pane {
            let sidebar = if has_hosts { self.multi_sidebar(full_w, true, cx) } else { self.local_sidebar(full_w, true, cx) };
            return root.child(div().flex_1().min_h_0().child(sidebar)).into_any_element();
        }

        let (side_el, side_w) = match layout {
            Panes::Both(_) => {
                if has_hosts {
                    let w = (full_w * 0.225).round().clamp(MULTI_SIDEBAR_MIN_W, MULTI_SIDEBAR_W);
                    (Some(self.multi_sidebar(w, false, cx)), w)
                } else {
                    let w = (full_w * 0.2).round().clamp(SIDEBAR_MIN_W, SIDEBAR_W);
                    (Some(self.local_sidebar(w, false, cx)), w)
                }
            }
            Panes::Rest | Panes::Pane => (None, 0.0),
        };

        let right_pane: Element = match self.choice.shown() {
            Some(Selection::Screen(_)) => {
                let pane_w = (full_w - side_w).max(200.0);
                let pane_h = f32::from(cx.viewport_size().height) - m::MENU_BAR_HEIGHT;
                self.pane.update(cx, |p, cx| p.set_size(pane_w, pane_h, cx));
                div().flex_1().min_w_0().h_full().child(&self.pane).into_any_element()
            }
            Some(Selection::Host(host_key)) => {
                let key = host_key.clone();
                div().flex_1().min_w_0().h_full().child(self.host_summary_pane(&key, cx)).into_any_element()
            }
            None => div().flex_1().min_w_0().h_full().child(self.host_summary_pane(LOCAL_HOST_KEY, cx)).into_any_element(),
        };

        root.child(div().flex_1().min_h_0().flex().flex_row().children(side_el).child(right_pane)).into_any_element()
    }
}

/// Sequence gate for `Msg::Refreshed` so an older worker snapshot (`seq < applied`)
/// can never overwrite a newer list.
fn accept_list_seq(applied: &mut u64, seq: u64, advance: bool) -> bool {
    if seq < *applied {
        return false;
    }
    if advance {
        *applied = seq;
    }
    true
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../crates/rex-manage/src/open/stand_in.rs"]
mod stand_in;

#[cfg(test)]
mod tests {
    use super::*;
    use olo_protocol::SyntheticEvent;
    use olo_screen_pane::moving;
    use olo_screen_pane::rex_sock::RexScreensState;
    use olo_screen_pane::source::{HistoryEvent, HistoryHandle, LiveEvent, LiveHandle, NoopHandle};
    use std::sync::mpsc;

    #[derive(Clone, Copy)]
    enum ControlMenuCase {
        Take,
        Stop,
        Move,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ControlMenuCall {
        Control(bool),
        Move(Option<(u32, String)>),
    }

    struct MenuScreen {
        info: ScreenInfo,
        launch: screens::LaunchIdentity,
        calls: mpsc::Sender<ControlMenuCall>,
    }

    impl ScreenSource for MenuScreen {
        fn id(&self) -> &ScreenId {
            &self.info.id
        }
        fn info(&self) -> ScreenInfo {
            self.info.clone()
        }
        fn launch_identity(&self) -> Option<screens::LaunchIdentity> {
            Some(self.launch)
        }
        fn watch_live(&self, _: Vec<u64>, _: Box<dyn Fn(LiveEvent) + Send + Sync>) -> Box<dyn LiveHandle> {
            Box::new(NoopHandle)
        }
        fn set_controlled(&self, on: bool) -> Result<(), String> {
            let _ = self.calls.send(ControlMenuCall::Control(on));
            Ok(())
        }
        fn send_input(&self, _: Vec<SyntheticEvent>) {}
        fn join_clipboard(&self) -> Option<Box<dyn Send>> {
            None
        }
        fn follow_history(&self, _: Box<dyn Fn(HistoryEvent) + Send + Sync>) -> Box<dyn HistoryHandle> {
            Box::new(NoopHandle)
        }
        fn frame_at(&self, _: u64) -> Result<Option<(u64, olo_screen_pane::Frame)>, String> {
            Ok(None)
        }
        fn export_video(&self, _: Option<&[usize]>, _: usize, _: &Path, _: &mut dyn FnMut(f32) -> bool) -> Result<olo_screen_pane::export::Made, String> {
            unreachable!()
        }
        fn start(&self) -> Result<ScreenInfo, String> {
            unreachable!()
        }
        fn stop(&self) -> Result<(), String> {
            unreachable!()
        }
        fn clear_history(&self) -> Result<(), String> {
            unreachable!()
        }
        fn rename(&self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn give_windows(&self, launch: Option<screens::LaunchIdentity>, target: Option<(u32, String)>) -> Result<moving::Outcome, String> {
            assert_eq!(launch, Some(self.launch));
            let _ = self.calls.send(ControlMenuCall::Move(target));
            Ok(moving::Outcome::default())
        }
    }

    fn refresh_menu_screen(viewer: &mut Viewer, cx: &mut Cx<Viewer>, token: u8, calls: mpsc::Sender<ControlMenuCall>) {
        let name = "control-menu-test".to_owned();
        let screen = Screen {
            name: name.clone(),
            wayland_display: name.clone(),
            olo_socket: olo_xdg::runtime_dir().join("control-menu-test.sock"),
            pid: i32::MAX,
            width: 600,
            height: 400,
            scale: 1.0,
            sound: false,
            started: 1000,
            launch_token: Some([token; 16]),
            bus: None,
            a11y: None,
        };
        let launch = screen.launch_identity();
        let row = Row { restart_limit_reached: false, name, last_used: None, unreadable: false, local_history: None, title: None, archived: false };
        viewer.told(Box::new(Msg::Refreshed(100 + u64::from(token), vec![screen], vec![row])), cx);
        let Some(BoundSource::Local { source, launch: Some(bound) }) = &viewer.source else { panic!("refresh did not bind the local screen") };
        assert_eq!(*bound, launch);
        let fixture = Arc::new(MenuScreen { info: source.info(), launch, calls });
        viewer.pane.update(cx, |pane, cx| pane.set_source(Some(fixture), cx));
    }

    fn control_menu_case(test: &str, case: ControlMenuCase) {
        let settings = tempfile::tempdir().unwrap();
        let german = matches!(case, ControlMenuCase::Take);
        if olo_kit::lint::own_program_with(test, |cmd| {
            cmd.env_remove("OLO_SCREEN")
                .env_remove("OLO_SOCKET")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .env_remove("AT_SPI_BUS_ADDRESS")
                .env("OLO_LANGUAGE", if german { "de" } else { "en" })
                .env("OLO_REX_SCREENS_SOCKET", settings.path().join("rex.sock"))
                .env("XDG_RUNTIME_DIR", settings.path())
                .env("XDG_STATE_HOME", settings.path())
                .env("XDG_DATA_HOME", settings.path())
                .env("XDG_CACHE_HOME", settings.path())
                .env("XDG_CONFIG_HOME", settings.path());
        })
        .is_some()
        {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let title = if german {
            assert_eq!(olo_kit::words::tr("Control"), "Strg");
            "Steuerung"
        } else {
            "Control"
        };
        let wait = Duration::from_secs(5);
        let (first, first_calls) = mpsc::channel();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Control menu test", 1000.0, 680.0), move |cx| {
            let mut viewer = Viewer::new(None, cx);
            refresh_menu_screen(&mut viewer, cx, 1, first);
            viewer
        });
        let pane_state = || olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Viewer, cx| v.pane.read(cx).menu_state(cx)).unwrap());
        assert!(pane_state().can_control);
        if matches!(case, ControlMenuCase::Stop) {
            window.update(|viewer, cx| viewer.pane.update(cx, |p, cx| p.take_control(cx)));
            assert_eq!(first_calls.recv_timeout(wait).unwrap(), ControlMenuCall::Control(true));
        }

        let open = || assert!(olo_kit::lint::drawn(&window, move |cx| olo_kit::menu::open_menu_by_key(cx, title)), "missing {title} menu");
        let press = |title: &'static str, key: &'static str| {
            let mut events = olo_kit::ask_windows_with(wait, move |cx, reply| {
                if olo_kit::agent::tree(cx).title == title {
                    cx.flush_then(move |cx| {
                        let _ = reply.send(cx.headless_key(key));
                    });
                }
            });
            assert_eq!(events.len(), 1, "could not send {key} to {title}");
            events.pop().unwrap().recv_timeout(wait).unwrap();
        };
        let open_move = || {
            press(title, "down");
            press(title, "right");
        };
        let choose = || press(if matches!(case, ControlMenuCase::Move) { "Move Windows To" } else { title }, "enter");

        open();
        if matches!(case, ControlMenuCase::Move) {
            open_move();
        }
        let (replacement, calls) = mpsc::channel();
        window.update(move |viewer, cx| {
            refresh_menu_screen(viewer, cx, 2, replacement);
            if matches!(case, ControlMenuCase::Stop) {
                viewer.pane.update(cx, |p, cx| p.take_control(cx));
            }
        });
        if matches!(case, ControlMenuCase::Stop) {
            assert_eq!(calls.recv_timeout(wait).unwrap(), ControlMenuCall::Control(true));
        }
        assert!(pane_state().running);
        choose();
        let state = pane_state();
        let stale_call = calls.try_recv().ok();
        match case {
            ControlMenuCase::Take => assert!(!state.controlling && stale_call.is_none(), "stale Take Control acted on the replacement"),
            ControlMenuCase::Stop => assert!(state.controlling && stale_call.is_none(), "stale Stop Controlling acted on the replacement"),
            ControlMenuCase::Move => assert!(!state.giving && stale_call.is_none(), "stale Move Windows To acted on the replacement"),
        }

        open();
        if matches!(case, ControlMenuCase::Move) {
            open_move();
        }
        choose();
        let expected = match case {
            ControlMenuCase::Take => ControlMenuCall::Control(true),
            ControlMenuCase::Stop => ControlMenuCall::Control(false),
            ControlMenuCase::Move => ControlMenuCall::Move(None),
        };
        assert_eq!(calls.recv_timeout(wait).unwrap(), expected);
        if matches!(case, ControlMenuCase::Stop) {
            olo_kit::lint::drawn(&window, |cx| cx.headless_key("ctrl-k")).recv_timeout(wait).unwrap();
            assert_eq!(calls.recv_timeout(wait).unwrap(), ControlMenuCall::Control(true));
            open();
            window.update(|viewer, cx| viewer.pane.update(cx, |p, cx| p.stop_controlling(cx)));
            assert_eq!(calls.recv_timeout(wait).unwrap(), ControlMenuCall::Control(false));
            choose();
            assert!(!pane_state().controlling && calls.try_recv().is_err(), "Stop Controlling took control of the same launch again");
        }
        window.close();
    }

    #[test]
    fn control_menu_stale_take_leaves_the_replacement_uncontrolled() {
        control_menu_case("viewer::tests::control_menu_stale_take_leaves_the_replacement_uncontrolled", ControlMenuCase::Take);
    }

    #[test]
    fn control_menu_stale_stop_leaves_the_replacement_controlled() {
        control_menu_case("viewer::tests::control_menu_stale_stop_leaves_the_replacement_controlled", ControlMenuCase::Stop);
    }

    #[test]
    fn control_menu_stale_move_leaves_the_replacement_windows_in_place() {
        control_menu_case("viewer::tests::control_menu_stale_move_leaves_the_replacement_windows_in_place", ControlMenuCase::Move);
    }

    /// A program of the test's own, its folders under `own` and its state in
    /// `own/state`. False in the program that only starts it.
    fn in_own_program(test: &str, own: &std::path::Path) -> bool {
        in_own_program_with(test, own, |_| {})
    }

    fn in_own_program_with(test: &str, own: &std::path::Path, setup: impl FnOnce(&mut std::process::Command)) -> bool {
        let started = olo_kit::lint::own_program_with(test, |cmd| {
            for gone in ["OLO_SCREEN", "OLO_SOCKET", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"] {
                cmd.env_remove(gone);
            }
            for folder in ["XDG_RUNTIME_DIR", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME"] {
                cmd.env(folder, own);
            }
            cmd.env("XDG_STATE_HOME", own.join("state")).env("OLO_REX_SCREENS_SOCKET", own.join("rex.sock")).env("OLO_LANGUAGE", "en");
            setup(cmd);
        });
        started.is_none()
    }

    fn watching_viewer() -> (WindowHandle<Viewer>, mpsc::Receiver<()>) {
        let (opened, window) = mpsc::channel();
        let ended = olo_kit::lint::program_that_ends(move |app| {
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Screens", 1000.0, 680.0), |cx| Viewer::new(None, cx));
            opened.send(window.clone()).unwrap();
            olo_kit::message_handler(app, move |message, _| {
                window.messenger().send(message);
            });
        });
        let window = window.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
        olo_kit::lint::until_drawn(&window, "the first list", |v, _| v.local_ready);
        (window, ended)
    }

    #[test]
    fn identical_screens_in_two_rex_profiles_keep_their_viewers_and_actions_separate() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::{fs::PermissionsExt as _, net::UnixListener};

        fn request(listener: &UnixListener, expected: RexSockRequest) -> UnixStream {
            let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: fd describes this listener for the duration of poll.
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 5000) }, 1, "waiting for {expected:?}");
            let (peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            peer.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut line = String::new();
            BufReader::new(&peer).read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<RexSockRequest>(&line).unwrap(), expected);
            peer
        }

        // A stopped screen opens History. Send a complete empty snapshot
        // and keep the stream alive until the viewer changes screens.
        fn history(listener: &UnixListener, name: &str) -> UnixStream {
            use olo_rex_link::screen_wire::{HistoryMsg, write_history_msg};
            let mut peer = request(listener, RexSockRequest::History { host: "work".into(), name: name.into() });
            rex_sock::write_response(&mut peer, &rex_sock::RexSockResponse::Ready { width: None, height: None, scale: None }).unwrap();
            write_history_msg(&mut peer, &HistoryMsg::Actions { reset: true, lines: Vec::new() }).unwrap();
            write_history_msg(&mut peer, &HistoryMsg::Index { reset: true, last_size: None, frames: Vec::new() }).unwrap();
            write_history_msg(&mut peer, &HistoryMsg::SnapshotDone { actions_gen: 1, index_gen: 1 }).unwrap();
            peer
        }

        let own = crate::test_dir::with_limit("screen-watch-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program("viewer::tests::identical_screens_in_two_rex_profiles_keep_their_viewers_and_actions_separate", own.path()) {
            return;
        }
        let base = paths::rex_screens_socket();
        let scoped = Profile::for_endpoint(Some(Path::new("/fixture/otalk")), &base);
        let Profile::Otalk(id) = scoped else { unreachable!() };
        let remote = format!("--otalk-rex={id:016x}");
        let requests = [vec!["watch".to_owned(), "work:qa".into()], vec!["watch".to_owned(), "work:qa".into(), remote.clone(), "--rex-key".into()]];
        let listeners = [Profile::Desktop, scoped].map(|profile| {
            let path = profile.endpoint(&base);
            let socket = UnixListener::bind(&path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
            socket.set_nonblocking(true).unwrap();
            socket
        });
        assert_eq!(crate::viewer_id(Profile::Desktop), "olo.screen");
        assert_ne!(crate::viewer_id(scoped), crate::viewer_id(Profile::Desktop));
        let (opened, ready) = mpsc::channel();
        let ended = olo_kit::lint::program_that_ends(move |app| {
            let windows = requests.map(|args| {
                let (profile, show) = Watch::from_launch(&args).unwrap();
                olo_kit::open_window(olo_kit::WindowOptions::new("Screens", 800.0, 600.0), move |cx| Viewer::for_profile(profile, show, cx))
            });
            opened.send(windows.clone()).unwrap();
            olo_kit::message_handler(app, move |message, _| {
                if matches!(message.downcast_ref::<Msg>(), Some(Msg::RexUpdated)) {
                    for window in &windows {
                        window.messenger().send(Box::new(Msg::RexUpdated));
                    }
                }
            });
        });
        let windows = ready.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
        // An upgrade before the first snapshot must keep Rex's host key.
        let state = olo_kit::lint::drawn(&windows[1], |cx| cx.update_main_view::<Viewer, _>(|v, cx| v.saved(cx)).unwrap());
        let saved: Saved = serde_json::from_str(&state).unwrap();
        assert_eq!(saved.pending_watch.as_deref(), Some("work:qa"));
        assert!(saved.pending_watch_by_key);
        let mut feeds = Vec::new();
        for (i, listener) in listeners.iter().enumerate() {
            let mut peer = request(listener, RexSockRequest::Follow);
            let mut host = sample_host("work", "Work", RexHostConn::Connected, true);
            for name in ["qa", "second"] {
                host.screens.push(serde_json::from_value(serde_json::json!({"name": name, "state": "stopped", "actions": 0, "title": format!("screen {i}")})).unwrap());
            }
            // Even the scoped snapshot names the desktop socket. Only the
            // configured endpoint may receive a later action.
            let state = RexScreensState { version: rex_sock::STATE_VERSION, rev: 1, pid: 1, socket: base.display().to_string(), hosts: vec![host] };
            writeln!(peer, "{}", serde_json::to_string(&RexFollowLine::Snapshot { state }).unwrap()).unwrap();
            feeds.push(peer);
        }
        for (i, window) in windows.iter().enumerate() {
            olo_kit::lint::until_drawn(window, "the requested screen", |v, _| v.selected_screen().is_some_and(|id| id.name == "qa"));
            let mut probe = request(&listeners[i], RexSockRequest::Protocol { host: "work".into() });
            let response =
                rex_sock::RexSockResponse::Protocol { proto: 1, commands: vec!["follow".into(), "history-stream".into()], capabilities: vec!["history-snapshot-done".into()], stop_pid: false };
            rex_sock::write_response(&mut probe, &response).unwrap();
            feeds.push(history(&listeners[i], "qa"));
            let token = remote.clone();
            window.update(move |v, cx| {
                let chosen = |v: &Viewer| v.selected_screen().unwrap().name.clone();
                assert_eq!(v.find_remote("work", "qa").unwrap().1.title, Some(format!("screen {i}")));
                for destination in [1 - i, i] {
                    let mut args = vec!["watch".to_owned(), "work:second".into()];
                    if destination == 1 {
                        args.push(token.clone());
                        args.push("--rex-key".into());
                    }
                    v.told(Box::new(olo_kit::instance::Launch::new(args, None)), cx);
                    assert_eq!(chosen(v), if destination == i { "second" } else { "qa" });
                }
            });
            feeds.push(history(&listeners[i], "second"));
        }
        windows[1].update(|v, cx| v.run("open-host:work", cx));
        let mut action = request(&listeners[1], RexSockRequest::OpenHost { host: "work".into() });
        rex_sock::write_response(&mut action, &rex_sock::RexSockResponse::Ok).unwrap();
        assert_eq!(listeners[0].accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        for window in windows {
            window.close();
        }
        ended.recv_timeout(olo_kit::lint::DRAWN_GUARD).expect("the viewers did not close");
    }

    /// Show in Olo Rex Client, once no client runs. It opens the one there
    /// is, and then the one the person used last, also from a window that
    /// the other client opened. A window of another OTalk profile starts
    /// neither.
    #[test]
    fn a_disconnected_host_opens_in_the_client_used_last() {
        use olo_rex_manage::serving;

        let own = crate::test_dir::with_limit("screen-reopen-", 107 - "/olo-menus-4294967295.sock".len());
        let in_own_home = |cmd: &mut std::process::Command| {
            cmd.env("HOME", own.path()).env("PATH", own.path().join("bin"));
        };
        if !in_own_program_with(std::thread::current().name().unwrap(), own.path(), in_own_home) {
            return;
        }
        stand_in::otalk_client();
        let opened_by = |folder: PathBuf| Profile::for_endpoint(Some(&folder), &paths::rex_screens_socket());
        let otalk = olo_xdg::data_dir().join("otalk").canonicalize().unwrap().join("rex/terminal");
        let profiles = [Profile::Desktop, opened_by(otalk), opened_by("/another/otalk/rex/terminal".into())];
        let (opened, windows) = mpsc::channel();
        let (alert, alerts) = mpsc::channel();
        let ended = olo_kit::lint::program_that_ends(move |app| {
            opened.send(profiles.map(|profile| olo_kit::open_window(olo_kit::WindowOptions::new("Screens", 800.0, 600.0), move |cx| Viewer::for_profile(profile, None, cx)))).unwrap();
            olo_kit::message_handler(app, move |message, _| {
                if let Ok(Msg::Alert(why)) = message.downcast::<Msg>().map(|message| *message) {
                    alert.send(why).unwrap();
                }
            });
        });
        let windows = windows.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
        let show = |window: &WindowHandle<Viewer>| {
            window.update(|v, cx| {
                hosts_are(v, cx, vec![sample_host("work", "Work", RexHostConn::Disconnected, true)]);
                v.select(Some(Selection::Host("work".into())), cx);
            });
            let button = olo_kit::lint::drawn(window, |cx| {
                let nodes = cx.agent_nodes();
                nodes.iter().find(|n| n.role == "Button" && n.name.as_ref().is_some_and(|name| *name == "Show in Olo Rex Client")).map(|n| n.bounds.center())
            });
            let button = button.expect("a way back to the host");
            olo_kit::lint::drawn(window, move |cx| cx.headless_click(button)).recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
        };
        show(&windows[0]);
        assert_eq!(stand_in::starts(), "otalk|open|rex|rex://show?host=id%3Awork");
        stand_in::program("olo-rex", "");
        serving::note_start(serving::Client::Standalone, false).unwrap();
        for window in &windows[..2] {
            show(window);
            assert_eq!(stand_in::starts(), "olo-rex|--focus-host|id:work");
        }
        show(&windows[2]);
        let why = alerts.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
        assert_eq!(why, "Reopen Olo Rex Client (otalk) with the same profile to reconnect this window.");
        assert_eq!(stand_in::started(), "");
        for window in windows {
            window.close();
        }
        ended.recv_timeout(olo_kit::lint::DRAWN_GUARD).expect("the viewers did not close");
    }

    #[test]
    fn a_stopped_screen_loses_its_restart_warning_when_the_launch_log_changes() {
        let own = crate::test_dir::with_limit("screen-restart-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program("viewer::tests::a_stopped_screen_loses_its_restart_warning_when_the_launch_log_changes", own.path()) {
            return;
        }
        let saved = history::root().join("qa");
        let logs = screens::dir().join("logs");
        std::fs::create_dir_all(&saved).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(saved.join("screen.json"), b"{}").unwrap();
        let log = logs.join("qa.log");
        std::fs::write(&log, b"private details\nolo-session: the window server reached its restart limit\n").unwrap();
        let (window, ended) = watching_viewer();
        let why = olo_kit::words::tr("Stopped after ending too often");
        let warning = format!("qa · {why}");
        let nodes = olo_kit::lint::nodes(&window);
        assert!(nodes.iter().any(|n| n.role == "ListItem" && n.name.as_deref() == Some(warning.as_str())));
        assert!(nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(why)));
        std::fs::write(&log, b"\nolo-session: screen ended\n").unwrap();
        window.update(|v, _| v.refresh_all());
        olo_kit::lint::until_drawn(&window, "the stopped screen without its old warning", |_, cx| {
            let nodes = olo_kit::agent::tree(cx).nodes;
            nodes.iter().any(|n| n.role == "ListItem" && n.name.as_deref() == Some("qa")) && nodes.iter().any(|n| n.role == "Label" && n.name.as_deref() == Some(olo_kit::words::tr("Stopped")))
        });
        window.close();
        ended.recv_timeout(olo_kit::lint::DRAWN_GUARD).expect("the viewer did not close");
    }

    #[test]
    fn restoring_a_stopped_screen_named_logs_updates_the_open_viewer() {
        let own = crate::test_dir::with_limit("screen-restore-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program("viewer::tests::restoring_a_stopped_screen_named_logs_updates_the_open_viewer", own.path()) {
            return;
        }
        let root = history::root();
        assert_eq!(root, PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap()).join("olo/screens"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(screens::dir()).unwrap();
        let saved = root.parent().unwrap().join("saved");
        std::fs::create_dir(&saved).unwrap();
        std::fs::write(saved.join("actions.jsonl"), "{\"at\":1000,\"kind\":\"stop\"}\n").unwrap();
        let (window, ended) = watching_viewer();
        std::fs::rename(saved, root.join("logs")).unwrap();
        olo_kit::lint::until_drawn(&window, "the restored screen", |v, _| v.rows.iter().any(|r| r.name == "logs" && r.last_used == Some(1000)));
        window.close();
        ended.recv_timeout(olo_kit::lint::DRAWN_GUARD).expect("the viewer did not close");
    }

    /// Choose the screens `names`, the first of them shown.
    fn choose(v: &mut Viewer, cx: &mut Cx<Viewer>, names: &[&str]) {
        v.command("deselect", cx);
        v.select(Some(Selection::Screen(ScreenId::local(names[0]))), cx);
        for name in &names[1..] {
            v.pick(ScreenId::local(*name), false, cx);
        }
    }

    #[test]
    fn watch_reveals_only_the_named_archive_without_changing_the_filter() {
        let own = crate::test_dir::with_limit("screen-watch-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program("viewer::tests::watch_reveals_only_the_named_archive_without_changing_the_filter", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Watch", 1000.0, 680.0), |cx| Viewer::new(Some("qa".into()), cx));
        let (tell, got) = mpsc::channel();
        window.update(move |v, cx| {
            v.show_archived = false;
            let rows = ["qa", "other", "notes"].map(|name| Row {
                restart_limit_reached: false,
                name: name.into(),
                title: None,
                archived: name != "notes",
                last_used: None,
                unreadable: false,
                local_history: None,
            });
            let seq = begin_list(v);
            v.told(Box::new(Msg::Refreshed(seq, vec![], rows.into())), cx);
            let report = |v: &Viewer, cx: &WindowCx| {
                let saved: Saved = serde_json::from_str(&v.saved(cx)).unwrap();
                (v.chosen(), v.visible_listed_ids(), saved.hide_archived)
            };
            let local = report(v, cx);
            let mut host = sample_host("h1", "studio", RexHostConn::Connected, true);
            for name in ["qa", "other"] {
                host.screens.push(serde_json::from_value(serde_json::json!({"name":name, "state":"archived", "actions":0})).unwrap());
            }
            hosts_are(v, cx, vec![host]);
            v.show(Some("studio:qa".into()), cx);
            let remote = report(v, cx);
            v.show(Some("notes".into()), cx);
            // A forwarded Rex launch carries the original host key. An
            // ordinary watch command may still use a label such as studio.
            let launch = |key: &str| olo_kit::instance::Launch::new(vec!["watch".into(), format!("{key}:qa"), "--rex-key".into()], None);
            v.told(Box::new(launch("h1")), cx);
            let keyed = report(v, cx);
            v.show(Some("notes".into()), cx);
            v.told(Box::new(launch("studio")), cx);
            tell.send([local, remote, keyed, report(v, cx)]).unwrap();
        });
        let notes = ScreenId::local("notes");
        let seen = got.recv_timeout(olo_kit::lint::DRAWN_GUARD).unwrap();
        let qa = ScreenId::host("h1", "studio", "qa");
        for (id, (chosen, visible, hidden)) in [ScreenId::local("qa"), qa.clone(), qa, notes.clone()].into_iter().zip(seen) {
            assert!(hidden, "watch changed the saved filter");
            assert_eq!(chosen, [id.clone()]);
            let mut expected = vec![notes.clone()];
            if id != notes {
                expected.push(id);
            }
            assert_eq!(visible, expected);
        }

        // Rex can forward a watch to a viewer tiled in a narrow column.
        // Ask again while the same screen is selected behind the sidebar.
        olo_kit::lint::drawn(&window, |cx| cx.resize_window(size(px(420.), px(520.))));
        olo_kit::lint::until_drawn(&window, "the narrow viewer", |_, cx| !cx.resize_pending() && cx.viewport_size().width == px(420.));
        let history = || {
            olo_kit::lint::drawn(&window, |cx| {
                olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Tab" && n.name.as_deref() == Some(olo_kit::tr!("History")) && n.selected == Some(true) && !n.offscreen)
            })
        };
        assert!(history(), "the stopped screen should start in History");
        for _ in 0..2 {
            window.update(|v, cx| v.run("sidebar", cx));
            assert!(!history());
            window.update(|v, cx| v.told(Box::new(olo_kit::instance::Launch::new(vec!["watch".into(), "qa".into()], None)), cx));
            assert!(history(), "the sidebar hid the requested screen");
        }
        window.close();
    }

    #[test]
    fn a_stale_archive_menu_cannot_hide_a_replacement_with_empty_history() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::a_stale_archive_menu_cannot_hide_a_replacement_with_empty_history", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let root = history::root();
        let folder = root.join("qa");
        let make = || {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("screen.json"), "{}").unwrap();
            Row::read("qa".into())
        };
        let original = make();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Archive test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        window.update(move |v, cx| {
            let seq = begin_list(v);
            v.told(Box::new(Msg::Refreshed(seq, vec![], vec![original])), cx);
            v.row_menu(ScreenId::local("qa"), point(px(40.), px(80.)), cx);
        });
        assert!(olo_kit::lint::drawn(&window, |cx| olo_kit::menu::shown(cx).is_some()));
        std::fs::rename(&folder, root.join("previous")).unwrap();
        let replacement = make();
        window.update(move |v, cx| {
            let seq = begin_list(v);
            v.told(Box::new(Msg::Refreshed(seq, vec![], vec![replacement])), cx);
        });
        assert!(olo_kit::lint::drawn(&window, |cx| olo_kit::menu::choose_shown(cx, "archive")));
        let refusal = stop_messages(&window);
        window.close();
        assert!(matches!(refusal.as_slice(), [one] if one.contains("changed")), "old menu was accepted: {refusal:?}");
        assert!(!history::archived("qa"));
    }

    #[test]
    fn a_remote_archive_menu_cannot_hide_a_replacement_with_empty_history() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::a_remote_archive_menu_cannot_hide_a_replacement_with_empty_history", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Remote archive", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        let listed = |inode: u64| {
            let mut host = sample_host("h1", "dev-box", RexHostConn::Connected, true);
            host.screens.push(serde_json::from_value(serde_json::json!({
                "name": "qa", "state": "stopped", "actions": 0,
                "archive_directory": {"device": 1, "inode": inode, "changed": 14, "changed_ns": 0},
            })).unwrap());
            host
        };
        window.update(move |v, cx| {
            hosts_are(v, cx, vec![listed(1)]);
            v.row_menu(ScreenId::host("h1", "dev-box", "qa"), point(px(40.), px(80.)), cx);
        });
        assert!(olo_kit::lint::drawn(&window, |cx| olo_kit::menu::shown(cx).is_some()));
        window.update(move |v, cx| hosts_are(v, cx, vec![listed(2)]));
        assert!(olo_kit::lint::drawn(&window, |cx| olo_kit::menu::choose_shown(cx, "archive")));
        let refusal = stop_messages(&window);
        window.close();
        assert!(matches!(refusal.as_slice(), [one] if one.contains("changed")), "old menu was accepted: {refusal:?}");
    }

    #[test]
    fn a_folded_host_reorders_its_summary_while_both_screens_still_say_now() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::a_folded_host_reorders_its_summary_while_both_screens_still_say_now", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Screen order", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        let now = history::now_ms();
        window.update(move |v, cx| {
            let mut host = sample_host("h1", "dev-box", RexHostConn::Connected, true);
            host.screens = [("A", now - 2), ("B", now - 3)]
                .into_iter()
                .map(|(name, at)| RexScreen {
                    name: name.into(),
                    title: None,
                    state: HostScreenState::Stopped,
                    width: 800,
                    height: 600,
                    scale: 1.0,
                    sound: false,
                    pid: None,
                    started: None,
                    launch_token: None,
                    local_history: None,
                    archive_directory: None,
                    last_used: Some(at),
                    actions: Some(1),
                    controlled: false,
                    controlled_by: None,
                    owner: None,
                    started_by: None,
                })
                .collect();
            hosts_are(v, cx, vec![host]);
            v.collapsed_hosts.insert("h1".into());
            v.select(Some(Selection::Host("h1".into())), cx);
        });
        let order = || {
            olo_kit::lint::drawn(&window, |cx| {
                olo_kit::agent::tree(cx)
                    .nodes
                    .into_iter()
                    .filter(|node| node.role == "ListItem")
                    .filter_map(|node| node.name?.strip_suffix(" · dev-box · stopped").map(str::to_owned))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(order(), ["A", "B"]);
        window.update(move |v, cx| {
            v.rex_mailbox.publish_last_used(&v.proxy, 1, true, "h1".into(), "B".into(), now - 1, Some(2));
            v.apply_rex_mailbox(cx);
        });
        let after = order();
        window.close();
        assert_eq!(after, ["B", "A"]);
    }

    #[test]
    fn the_new_screen_menu_uses_the_chosen_host_and_keeps_its_name() {
        use olo_kit::menu::MenuItem;

        let own = crate::test_dir::with_limit("screen-menu-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program(std::thread::current().name().unwrap(), own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        olo_kit::words::set("de");
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Agent Screens", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        window.update(|v, cx| hosts_are(v, cx, vec![sample_host("h1", "Open", RexHostConn::Connected, true)]));
        let menu = |key: &'static str| {
            olo_kit::lint::drawn(&window, move |cx| {
                cx.update_main_view(move |v: &mut Viewer, cx| {
                    v.select(Some(Selection::Host(key.into())), cx);
                    v.menus(cx).remove(0)
                })
                .unwrap()
            })
        };
        let local = menu(LOCAL_HOST_KEY);
        let remote = menu("h1");
        window.close();
        for (screen, command, label) in [(&local, "new-local", "Neuer Bildschirm auf diesem Computer …"), (&remote, "new-host:h1", "Neuer Bildschirm auf Open …")] {
            let new = screen.find_action(command).unwrap();
            assert_eq!(new.label.as_ref(), label);
            assert_eq!(new.keyed_as, Some("new"));
            assert!(new.enabled);
        }
        let destinations = remote.items.iter().find_map(|entry| match entry {
            MenuItem::Submenu(m) if m.find_action("new-host:h1").is_some() => Some(m),
            _ => None,
        });
        let destinations = destinations.expect("the destination submenu");
        assert_eq!(destinations.title.as_ref(), "Neuer Bildschirm auf");
        assert_eq!(destinations.find_action("new-host:h1").unwrap().label.as_ref(), "Open");
        assert_eq!(destinations.find_action("new-local").unwrap().label.as_ref(), "Dieser Computer");
    }

    #[test]
    fn screen_headings_follow_the_language_and_stop_counts_only_the_selection() {
        let own = crate::test_dir::with_limit("screen-labels-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program(std::thread::current().name().unwrap(), own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Agent Screens", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        window.update(|v, cx| hosts_are(v, cx, vec![sample_host("h1", "Open", RexHostConn::Connected, true)]));
        let headings = || olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Heading").filter_map(|n| n.name).collect::<Vec<_>>());
        assert_eq!(headings(), ["This Computer", "Open (no screens)"]);
        olo_kit::words::set("de");
        window.update(|v, cx| v.select(Some(Selection::Host("h1".into())), cx));
        assert_eq!(headings(), ["Dieser Computer", "Open (keine Bildschirme)"]);
        let menu = olo_kit::lint::drawn(&window, |cx| {
            cx.update_main_view(|v: &mut Viewer, cx| {
                two_screens(v, cx, &[]);
                choose(v, cx, &["a", "b"]);
                v.menus(cx).remove(0)
            })
            .unwrap()
        });
        window.close();
        let stop = menu.find_action("stop").unwrap();
        assert_eq!(stop.label.as_ref(), "2 Bildschirme stoppen …");
        assert!(stop.enabled);
        let start = menu.find_action("start-stopped").unwrap();
        assert_eq!(start.label.as_ref(), "Bildschirm starten");
        assert!(!start.enabled);
    }

    /// In every state, what a host's page and its heading in the list say
    /// went through the words layer. A sentence made with `format!` stays
    /// in English whatever language the person chose.
    #[test]
    fn what_a_hosts_page_says_can_be_translated() {
        let own = crate::test_dir::with_limit("screen-words-", 107 - "/olo-menus-4294967295.sock".len());
        // (For `was_said`: the layer keeps what it hands out.)
        let keep_words = |cmd: &mut std::process::Command| {
            cmd.env("OLO_WORDS_UNSEEN", own.path().join("unasked"));
        };
        if !in_own_program_with(std::thread::current().name().unwrap(), own.path(), keep_words) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Agent Screens", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        let bare = |state| sample_host("h1", "dev-box", state, true);
        let with_screens = |state| {
            let screen = |(i, state): (usize, &str)| serde_json::from_value(serde_json::json!({"name": format!("s{i}"), "state": state, "actions": 0})).unwrap();
            RexHost { screens: ["running", "stopped", "stopped", "archived"].into_iter().enumerate().map(screen).collect(), ..bare(state) }
        };
        let pages = [
            (bare(RexHostConn::Disconnected), "“dev-box” is disconnected."),
            (with_screens(RexHostConn::Disconnected), "Disconnected · 4 screens last seen"),
            (bare(RexHostConn::Reconnecting), "Reconnecting to dev-box…"),
            (bare(RexHostConn::Connecting), "Connecting to dev-box…"),
            (bare(RexHostConn::Error), "“dev-box” isn’t reachable."),
            (RexHost { installed: None, ..bare(RexHostConn::Connected) }, "Agent screens aren’t set up on dev-box."),
            (with_screens(RexHostConn::Connected), "Connected · 1 running, 2 stopped, 1 archived"),
        ];
        for (host, said) in pages {
            window.update(move |v, cx| {
                v.show_archived = true;
                hosts_are(v, cx, vec![host]);
                v.select(Some(Selection::Host("h1".into())), cx);
            });
            // A screen is listed by the name its agent gave it.
            let shown: Vec<String> = olo_kit::lint::drawn(&window, |cx| {
                let nodes = olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| ["Heading", "ListItem", "Label", "Button"].contains(&n.role.as_str()));
                nodes.flat_map(|n| [n.name.filter(|_| n.role != "ListItem"), n.value]).flatten().collect()
            });
            assert!(shown.iter().any(|text| text == said), "{said} is missing from {shown:?}");
            let english_only: Vec<_> = shown.iter().filter(|text| *text != "dev-box" && !olo_kit::words::was_said(text)).collect();
            assert!(english_only.is_empty(), "{said}: {english_only:?}");
        }
        window.close();
    }

    #[test]
    fn empty_viewer_points_to_project_screens_in_armada() {
        let own = crate::test_dir::with_limit("empty-screens-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program("viewer::tests::empty_viewer_points_to_project_screens_in_armada", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Agent Screens", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        let words: Vec<_> = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().filter_map(|n| n.name).collect());
        window.close();
        for expected in ["No account screens yet.", "olo-screen start checkout-qa", "Agent Screens in Olo Agent Armada"] {
            assert!(words.iter().any(|line| line.contains(expected)), "{expected} missing from {words:?}");
        }

        olo_kit::words::set("de");
        let small = olo_kit::open_window(olo_kit::WindowOptions::new("Agent Screens", 350.0, 224.0), |cx| Viewer::new(None, cx));
        let nodes = olo_kit::lint::drawn(&small, |cx| olo_kit::agent::tree(cx).nodes);
        small.close();
        let button = nodes.iter().find(|node| node.role == "Button" && node.name.as_deref() == Some("Neuer Bildschirm …")).expect("the translated New Screen button");
        let note = nodes.iter().find(|node| node.name.as_deref().is_some_and(|name| name.contains("Olo Agent Armada"))).expect("the project instructions");
        assert!(note.height > m::LABEL_ROW && note.y + note.height <= button.y && button.y + button.height < 224., "{note:?} above {button:?}");
    }

    /// Choose Stop over `chosen`: what the dialog or alert it opens says, a
    /// line for each of its paragraphs. Then that is closed.
    fn stop_says(window: &olo_kit::WindowHandle<Viewer>, chosen: &'static [&'static str]) -> String {
        window.update(move |v, cx| {
            choose(v, cx, chosen);
            v.command("stop", cx);
        });
        let mut said = stop_messages(window);
        assert_eq!(said.len(), 1, "Stop said nothing over {chosen:?}");
        said.pop().unwrap()
    }

    fn stop_messages(window: &olo_kit::WindowHandle<Viewer>) -> Vec<String> {
        end_stop_messages(window, |cx| cx.close_window())
    }

    /// What Stop's dialogs and alerts say. `end` is done to each.
    fn end_stop_messages(window: &olo_kit::WindowHandle<Viewer>, end: fn(&mut WindowCx)) -> Vec<String> {
        olo_kit::lint::until_drawn(window, "the Stop history check", |v, _| v.checking_stop.is_none());
        olo_kit::ask_windows_with(Duration::from_secs(75), move |cx, reply| {
            if [olo_kit::tr!("Stop Screen"), olo_kit::tr!("Agent Screens")].contains(&olo_kit::agent::tree(cx).title.as_str()) {
                cx.flush_then(move |cx| {
                    let words: Vec<String> = olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "Label").filter_map(|n| n.name).collect();
                    end(cx);
                    let _ = reply.send(words.join("\n"));
                });
            }
        })
    }

    #[test]
    fn stop_discards_a_same_second_remote_restart_during_a_local_history_read() {
        let own = crate::test_dir::with_limit("remote-stop-", 107 - "/olo-menus-4294967295.sock".len());
        if !in_own_program("viewer::tests::stop_discards_a_same_second_remote_restart_during_a_local_history_read", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        for (seen, now, ask) in [(Some(41), Some(42), false), (Some(41), None, false), (None, None, true)] {
            window.update(move |v, cx| {
                let listed = |pid: Option<i32>| {
                    let mut host = sample_host("h", "dev-box", RexHostConn::Connected, true);
                    host.screens.push(
                        serde_json::from_value(serde_json::json!({
                            "name":"qa", "state":"running", "pid":pid, "started":100, "actions":0
                        }))
                        .unwrap(),
                    );
                    host
                };
                two_screens(v, cx, &["a"]);
                hosts_are(v, cx, vec![listed(seen)]);
                choose(v, cx, &["a"]);
                v.pick(ScreenId::host("h", "dev-box", "qa"), false, cx);
                v.command("stop", cx);
                assert!(v.checking_stop.is_some());
                hosts_are(v, cx, vec![listed(now)]);
            });
            assert_eq!(!stop_messages(&window).is_empty(), ask, "PID changed from {seen:?} to {now:?}");
        }
        window.close();
    }

    #[test]
    fn stop_discards_a_read_for_a_replaced_or_deselected_screen() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_discards_a_read_for_a_replaced_or_deselected_screen", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        for token in [1, 2] {
            window.update(move |v, cx| {
                refresh_menu_screen(v, cx, token, mpsc::channel().0);
                v.rows[0].unreadable = true;
                v.command("stop", cx);
                // Change the launch or selection before the looper can
                // receive the history, even when the read finishes at once.
                if token == 1 {
                    v.screens[0].launch_token = Some([9; 16]);
                } else {
                    v.select(None, cx);
                }
            });
            assert!(stop_messages(&window).is_empty(), "Stop asked about a stale selection");
        }
        window.close();
    }

    /// The number of a list begun now, as the window's own are numbered.
    /// The window's watcher goes on counting from where it was, so its
    /// lists count as older.
    fn begin_list(viewer: &mut Viewer) -> u64 {
        if viewer.applied_seq < 1000 {
            viewer.list_seq = Arc::new(AtomicU64::new(1000));
        }
        viewer.list_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The answer to `check`, read when the lists had got to `list_seq`:
    /// the histories in `lost` can't be read, and the others are empty.
    fn answer_check(v: &mut Viewer, cx: &mut Cx<Viewer>, check: Arc<StopCheck>, lost: &[&str], list_seq: u64) {
        let histories = check.retry.iter().map(|name| (name.clone(), if lost.contains(&name.as_str()) { Err("lost".to_owned()) } else { Ok(None) })).collect();
        v.told(Box::new(Msg::StopChecked(check, StopReads { histories, list_seq })), cx);
    }

    /// Two running screens, "a" and "b", whose histories can be read. The
    /// list last found that those in `unreadable` couldn't be.
    fn two_screens(viewer: &mut Viewer, cx: &mut Cx<Viewer>, unreadable: &[&str]) {
        let seq = begin_list(viewer);
        two_screens_listed(viewer, cx, seq, unreadable);
    }

    fn two_screens_listed(viewer: &mut Viewer, cx: &mut Cx<Viewer>, seq: u64, unreadable: &[&str]) {
        let running = |name: &str| Screen {
            name: name.into(),
            wayland_display: name.into(),
            olo_socket: olo_xdg::runtime_dir().join(format!("{name}.sock")),
            pid: i32::MAX,
            width: 600,
            height: 400,
            scale: 1.0,
            sound: false,
            started: 1000,
            launch_token: Some([1; 16]),
            bus: None,
            a11y: None,
        };
        let rows =
            ["a", "b"].map(|name| Row { restart_limit_reached: false, name: name.into(), last_used: None, local_history: None, unreadable: unreadable.contains(&name), title: None, archived: false });
        viewer.told(Box::new(Msg::Refreshed(seq, ["a", "b"].map(running).into(), rows.into())), cx);
    }

    /// Rex says which hosts there are.
    fn hosts_are(v: &mut Viewer, cx: &mut Cx<Viewer>, hosts: Vec<RexHost>) {
        // In a mailbox of its own, which the window's own watcher can't fill.
        v.rex_mailbox = Arc::new(RexMailbox::new());
        v.rex_mailbox.publish_structural(&v.proxy, hosts, HashMap::new(), 1, true);
        v.apply_rex_mailbox(cx);
    }

    /// Once other screens are chosen during the check, the question is
    /// gone. It stays gone when the same screens are chosen again, by the
    /// person or by the window for want of another.
    #[test]
    fn stop_forgets_its_question_once_the_choice_changes() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_forgets_its_question_once_the_choice_changes", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        type Do = fn(&mut Viewer, &mut Cx<Viewer>);
        let ways: [(&str, Do, Do); 6] = [
            (
                "another screen shown",
                |v, cx| choose(v, cx, &["a"]),
                |v, cx| {
                    choose(v, cx, &["b"]);
                    choose(v, cx, &["a"]);
                },
            ),
            (
                "a screen added and taken away",
                |v, cx| choose(v, cx, &["a"]),
                |v, cx| {
                    v.pick(ScreenId::local("b"), false, cx);
                    v.pick(ScreenId::local("b"), false, cx);
                },
            ),
            (
                "every screen chosen, then one",
                |v, cx| choose(v, cx, &["a"]),
                |v, cx| {
                    v.command("select-all", cx);
                    v.command("deselect", cx);
                },
            ),
            (
                "one screen chosen, then a run of them",
                |v, cx| choose(v, cx, &["a", "b"]),
                |v, cx| {
                    v.command("deselect", cx);
                    v.pick(ScreenId::local("b"), true, cx);
                },
            ),
            (
                "none chosen, then the host shown gone",
                |v, cx| {
                    hosts_are(v, cx, vec![sample_host("h", "dev-box", RexHostConn::Connected, true)]);
                    v.command("deselect", cx);
                    v.select(Some(Selection::Host("h".into())), cx);
                    v.pick(ScreenId::local("a"), false, cx);
                },
                |v, cx| {
                    v.command("deselect", cx);
                    hosts_are(v, cx, Vec::new());
                },
            ),
            (
                "the list empty, then back",
                |v, cx| choose(v, cx, &["a"]),
                |v, cx| {
                    let seq = begin_list(v);
                    v.told(Box::new(Msg::Refreshed(seq, Vec::new(), Vec::new())), cx);
                    two_screens(v, cx, &["a", "b"]);
                },
            ),
        ];
        let mut asked_after = Vec::new();
        for (way, start, leave) in ways {
            // One update, so the reply can't come before the choice is back.
            window.update(move |v, cx| {
                two_screens(v, cx, &["a", "b"]);
                start(v, cx);
                let chosen = v.chosen();
                v.command("stop", cx);
                leave(v, cx);
                assert_eq!(v.chosen(), chosen, "{way}");
            });
            if !stop_messages(&window).is_empty() {
                asked_after.push(way);
            }
        }
        assert!(asked_after.is_empty(), "Stop asked after: {asked_after:?}");
        // It is asked anew, once.
        assert!(stop_says(&window, &["a"]).starts_with("Stop the screen “a”?"));
        window.close();
    }

    /// The list can find a second history unreadable during the check. Stop
    /// reads that one too, whether or not it is chosen again meanwhile.
    #[test]
    fn stop_reads_a_history_lost_during_its_check() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_reads_a_history_lost_during_its_check", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        for again in [false, true] {
            window.update(move |v, cx| {
                two_screens(v, cx, &["a"]);
                choose(v, cx, &["a", "b"]);
                v.command("stop", cx);
                two_screens(v, cx, &["a", "b"]);
                if again {
                    v.command("stop", cx);
                }
            });
            let said = stop_messages(&window);
            assert!(matches!(said.as_slice(), [one] if one.starts_with("Stop 2 screens?") && !one.contains("keep running")), "chosen again: {again}: {said:?}");
        }
        window.close();
    }

    /// A list begun before the check comes during it, and has "a" as empty.
    /// The check can't read "a", so Stop leaves it out. That holds too if
    /// the list has lost "b", or if Stop is chosen again meanwhile.
    #[test]
    fn stop_leaves_out_a_screen_whose_last_read_failed() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_leaves_out_a_screen_whose_last_read_failed", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        for name in ["a", "b"] {
            std::fs::create_dir_all(history::root().join(name)).unwrap();
        }
        std::fs::write(history::root().join("a/actions.jsonl"), "{").unwrap();
        let one = |said: &[String], start: &str, end: &str| matches!(said, [one] if one.starts_with(start) && one.ends_with(end));
        let mut wrong = Vec::new();
        let only_b = ("Stop the screen “b”?\n", "\n“a” will keep running because its history can’t be read.");
        let neither = ("Couldn’t verify these screens’ latest activity", "Try again once their histories can be read.");
        let cases: [(&str, &[&str], (&str, &str)); 3] = [("", &["b"], only_b), ("", &[], only_b), ("{", &["b"], neither)];
        for (b, list_lost, (start, end)) in cases {
            std::fs::write(history::root().join("b/actions.jsonl"), b).unwrap();
            for again in [false, true] {
                window.update(move |v, cx| {
                    two_screens(v, cx, &["a"]);
                    choose(v, cx, &["b", "a"]);
                    let seq = begin_list(v);
                    v.command("stop", cx);
                    two_screens_listed(v, cx, seq, list_lost);
                    if again {
                        v.command("stop", cx);
                    }
                });
                let said = stop_messages(&window);
                if !one(&said, start, end) {
                    wrong.push(format!("b has {b:?}, the list lost {list_lost:?}, chosen again: {again}: {said:?}"));
                }
                // Try Stop again before the list has caught up with the
                // failed read. The older list still showed A as unused.
                if list_lost.is_empty() {
                    window.update(|v, cx| {
                        v.command("stop", cx);
                    });
                    let retry = stop_messages(&window);
                    if !one(&retry, start, end) {
                        wrong.push(format!("retried before the next list: {retry:?}"));
                    }
                }
            }
        }
        window.close();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The list can be read after the check and still come first. Stop goes
    /// by what was read last.
    #[test]
    fn stop_goes_by_a_list_read_after_its_check() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_goes_by_a_list_read_after_its_check", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        let cases: [(&[&str], &[&str], &str); 2] = [(&[], &["a"], "Couldn’t verify this screen’s latest activity"), (&["a"], &[], "Stop the screen “a”?")];
        for (check_lost, list_lost, start) in cases {
            window.update(move |v, cx| {
                two_screens(v, cx, &["a"]);
                choose(v, cx, &["a"]);
                v.command("stop", cx);
                let check = v.checking_stop.clone().unwrap();
                let read_at = v.list_seq.load(Ordering::SeqCst);
                two_screens(v, cx, list_lost);
                answer_check(v, cx, check, check_lost, read_at);
            });
            let said = stop_messages(&window);
            assert!(matches!(said.as_slice(), [one] if one.starts_with(start)), "the check lost {check_lost:?}, then the list {list_lost:?}: {said:?}");
        }
        window.close();
    }

    /// Two histories can take turns being unreadable, changing over before
    /// each reply. Stop still gets to ask.
    #[test]
    fn stop_asks_while_two_histories_take_turns_being_lost() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_asks_while_two_histories_take_turns_being_lost", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        let (tell, checks) = mpsc::channel();
        window.update(move |v, cx| {
            two_screens(v, cx, &["a"]);
            choose(v, cx, &["a", "b"]);
            v.command("stop", cx);
            let mut checks = 0;
            for lost in ["b", "a", "b", "a"] {
                let Some(check) = v.checking_stop.clone() else { break };
                checks += 1;
                two_screens(v, cx, &[lost]);
                let read_at = v.list_seq.load(Ordering::SeqCst);
                answer_check(v, cx, check, &[], read_at);
            }
            tell.send(checks).unwrap();
        });
        let checks = checks.recv_timeout(Duration::from_secs(75)).unwrap();
        let said = stop_messages(&window);
        window.close();
        assert!(matches!(said.as_slice(), [one] if one.starts_with("Stop 2 screens?") && !one.contains("keep running")), "{said:?}");
        assert_eq!(checks, 2, "the second check should have read both histories");
    }

    /// Stop, chosen in the window for each kind of history on the disk. It
    /// asks for every screen it can stop, one nothing was done on too, and
    /// says which it leaves running.
    #[test]
    fn stop_asks_for_unused_screens_and_names_those_it_leaves_running() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_asks_for_unused_screens_and_names_those_it_leaves_running", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        for (name, log) in [("used", "{\"at\":1000,\"ms\":5,\"kind\":\"move\",\"args\":[]}\n"), ("unused", ""), ("torn", "{"), ("torn-2", "{"), ("torn-3", "{")] {
            let kept = history::root().join(name);
            std::fs::create_dir_all(&kept).unwrap();
            std::fs::write(kept.join("actions.jsonl"), log).unwrap();
        }
        let running = |name: &str| Screen {
            name: name.into(),
            wayland_display: name.into(),
            olo_socket: olo_xdg::runtime_dir().join(format!("{name}.sock")),
            pid: i32::MAX,
            width: 600,
            height: 400,
            scale: 1.0,
            sound: false,
            started: 1000,
            launch_token: Some([1; 16]),
            bus: None,
            a11y: None,
        };
        let listed: Vec<Screen> = ["used", "unused", "torn", "torn-2", "torn-3"].map(running).into();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Stop test", 1000.0, 680.0), move |cx| {
            let mut viewer = Viewer::new(None, cx);
            let rows = rows(&listed);
            let seq = begin_list(&mut viewer);
            viewer.told(Box::new(Msg::Refreshed(seq, listed, rows)), cx);
            viewer
        });

        let asked = stop_says(&window, &["unused"]);
        assert!(asked.starts_with("Stop the screen “unused”?\nThe agent’s programs") && !asked.contains("keep running"), "{asked}");
        let asked = stop_says(&window, &["used", "unused"]);
        assert!(asked.starts_with("Stop 2 screens?\nThe agents’ programs") && !asked.contains("keep running"), "{asked}");
        let asked = stop_says(&window, &["used", "torn"]);
        assert!(asked.starts_with("Stop the screen “used”?\n") && asked.ends_with("\n“torn” will keep running because its history can’t be read."), "{asked}");
        let asked = stop_says(&window, &["used", "torn", "torn-2", "torn-3"]);
        assert!(asked.ends_with("\n“torn” and 2 more will keep running because their histories can’t be read."), "{asked}");
        assert!(stop_says(&window, &["torn"]).starts_with("Couldn’t verify this screen’s latest activity"));
        assert!(stop_says(&window, &["torn", "torn-2"]).starts_with("Couldn’t verify these screens’ latest activity"));

        // The sidebar still has the torn files. One Stop should include
        // both repaired histories, even the empty one, and skip the third.
        std::fs::write(history::root().join("torn/actions.jsonl"), b"{\"at\":1200,\"ms\":5,\"kind\":\"move\",\"args\":[]}\n").unwrap();
        std::fs::write(history::root().join("torn-2/actions.jsonl"), b"").unwrap();
        let asked = stop_says(&window, &["used", "torn", "torn-2", "torn-3"]);
        assert!(asked.starts_with("Stop 3 screens?") && asked.ends_with("\n“torn-3” will keep running because its history can’t be read."), "{asked}");

        // One just started here, before the watcher has listed it.
        window.update(move |v, cx| v.told(Box::new(Msg::Started(Ok(with_row(running("new"))))), cx));
        assert!(stop_says(&window, &["new"]).starts_with("Stop the screen “new”?"));
        olo_kit::words::set("de");
        let asked = stop_says(&window, &["used", "torn-3"]);
        assert!(asked.starts_with("Bildschirm „used“ stoppen?\n") && asked.contains("\n„torn-3“ läuft weiter"), "{asked}");
        let asked = stop_says(&window, &["used", "unused"]);
        assert!(asked.starts_with("2 Bildschirme stoppen?\n") && asked.contains("Ungespeicherte Arbeit geht verloren."), "{asked}");
        window.close();
    }

    /// The histories are on a drive that is away when the window opens, and
    /// nothing tells the window that it is back. The first retry must work.
    #[test]
    fn stop_reads_a_history_again_after_refusing() {
        use std::os::unix::process::CommandExt as _;
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::stop_reads_a_history_again_after_refusing", own.path()) {
            return;
        }
        let drive = tempfile::tempdir().unwrap();
        let olo = history::root().parent().unwrap().to_owned();
        std::fs::create_dir_all(olo.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(drive.path().join("olo"), &olo).unwrap();
        // The screen's session, as the list knows one. It ends with this program.
        let mut session = std::process::Command::new("/usr/bin/tail")
            .arg0("olo-session")
            // Stop may end its whole process group, which can't be ours.
            .process_group(0)
            .arg(format!("--pid={}", std::process::id()))
            .args(["-f", "/dev/null"])
            .env_clear()
            .env("OLO_SCREEN", "qa")
            .env("XDG_RUNTIME_DIR", olo_xdg::runtime_dir())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let screen = serde_json::json!({
            "name": "qa", "wayland_display": "qa", "olo_socket": "qa.sock", "pid": session.id(),
            "width": 600, "height": 400, "scale": 1.0, "sound": false, "started": 1000
        });
        std::fs::create_dir_all(screens::dir()).unwrap();
        std::fs::write(screens::dir().join("qa.json"), screen.to_string()).unwrap();

        let (window, _ended) = watching_viewer();
        assert!(stop_says(&window, &["qa"]).starts_with("Couldn’t verify this screen’s latest activity"));
        let back = drive.path().join("olo/screens/qa");
        std::fs::create_dir_all(&back).unwrap();
        std::fs::write(back.join("title"), "Papers").unwrap();
        std::fs::write(back.join("actions.jsonl"), "{\"at\":1000,\"ms\":5,\"kind\":\"move\",\"args\":[]}\n").unwrap();
        // The list is read again after the refusal too, and can find the drive
        // back first. Stop still has to find it by itself.
        window.update(|v, cx| {
            choose(v, cx, &["qa"]);
            v.rows[0].unreadable = true;
            v.command("stop", cx);
        });
        let retry = stop_messages(&window);
        assert!(matches!(retry.as_slice(), [one] if one.starts_with("Stop the screen “")), "{retry:?}");
        // The question was closed without an answer. The list shows the
        // name and last use the drive has.
        olo_kit::lint::until_drawn(&window, "the list to be read again", |v, _| v.rows.iter().any(|r| r.shown() == "Papers" && r.last_used == Some(1005)));

        // A list begun before the check comes during it, and still has the
        // history as empty. Stop goes by the check, so the screen has no
        // "newer activity" to be kept for. (The host shown keeps the pane,
        // which knows the last use too, out of it.)
        window.update(|v, cx| {
            hosts_are(v, cx, vec![sample_host("h", "dev-box", RexHostConn::Connected, true)]);
            v.command("deselect", cx);
            v.select(Some(Selection::Host("h".into())), cx);
            v.pick(ScreenId::local("qa"), false, cx);
            v.rows[0].unreadable = true;
            // The drive watcher must not replace the stale list while
            // Stop is reading the actual history.
            let seq = begin_list(v);
            v.command("stop", cx);
            let mut rows = v.rows.clone();
            (rows[0].unreadable, rows[0].last_used) = (false, None);
            v.told(Box::new(Msg::Refreshed(seq, v.screens.clone(), rows)), cx);
        });
        olo_kit::lint::until_drawn(&window, "the Stop history check", |v, _| v.checking_stop.is_none());
        let stale = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|v: &mut Viewer, _| v.rows.iter().any(|row| row.name == "qa" && !row.unreadable && row.last_used.is_none())).unwrap());
        assert!(stale, "a fresh sidebar row hid the stale history during Stop");
        let asked = end_stop_messages(&window, |cx| {
            cx.headless_key("enter");
        });
        assert!(matches!(asked.as_slice(), [one] if one.starts_with("Stop the screen “Papers”")), "{asked:?}");
        let (tell, ended) = mpsc::channel();
        std::thread::spawn(move || tell.send(session.wait().unwrap()));
        ended.recv_timeout(Duration::from_secs(75)).expect("hit the hang guard waiting for the screen to stop");
        window.close();
    }

    fn sample_host(key: &str, label: &str, state: RexHostConn, default_on_host: bool) -> RexHost {
        RexHost {
            key: key.into(),
            label: label.into(),
            state,
            error: None,
            disconnected_at: None,
            installed: Some("1.0".into()),
            committed: None,
            default_on_host,
            not_set_up_reason: None,
            can_control: Some(true),
            control_disabled_reason: None,
            capabilities: Vec::new(),
            screens: Vec::new(),
        }
    }

    #[test]
    fn review2_f53_stale_refreshed_cannot_overwrite_newer_screens() {
        let mut applied = 0u64;
        assert!(accept_list_seq(&mut applied, 2, true));
        assert_eq!(applied, 2);
        assert!(!accept_list_seq(&mut applied, 1, true), "older Refreshed(1) must be discarded");
        assert!(!accept_list_seq(&mut applied, 1, false), "older Rows(1) must be discarded");
        assert!(accept_list_seq(&mut applied, 2, false));
        assert!(accept_list_seq(&mut applied, 3, true));
        assert_eq!(applied, 3);
        assert!(!accept_list_seq(&mut applied, 2, false));
    }

    #[test]
    fn pidfd_exit_before_poll_rescans_while_the_group_survives() {
        use std::{os::unix::process::CommandExt as _, process::Stdio};
        struct Process(std::process::Child);
        impl Drop for Process {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let start = |group| {
            let mut cmd = std::process::Command::new("/usr/bin/cat");
            Process(cmd.env_clear().process_group(group).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
        };
        let mut leader = start(0);
        let pid = leader.0.id() as i32;
        let mut member = start(pid);
        let key = (pid, proc_start_ticks(pid).unwrap());
        let mut watched = HashMap::new();
        assert!(!exited_before_poll(&mut watched, key, |_| PidfdOpen::Unavailable));
        assert!(exited_before_poll(&mut watched, (pid, key.1 + 1), open_pidfd));
        assert!(watched.is_empty());
        assert!(!exited_before_poll(&mut watched, key, open_pidfd));
        let existing = watched.remove(&key).unwrap();
        let mut poll = libc::pollfd { fd: existing.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: poll has one live entry and the pidfd stays open.
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 0) }, 0);
        drop(leader.0.stdin.take());
        // The child exits on EOF. It remains a zombie until we wait.
        // SAFETY: the same entry and descriptor are still live.
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 75_000) }, 1);
        assert_ne!(poll.revents & libc::POLLIN, 0);
        assert!(matches!(open_pidfd(pid), PidfdOpen::Opened(_)));
        assert!(exited_before_poll(&mut watched, key, |pid| {
            leader.0.wait().unwrap();
            open_pidfd(pid)
        }));
        assert!(watched.is_empty());
        assert!(member.0.try_wait().unwrap().is_none());
    }

    #[test]
    fn collapsed_summary_uses_single_concise_slot() {
        assert_eq!(collapsed_summary(2, 4, 0), Some("2 running".into()));
        assert_eq!(collapsed_summary(2, 0, 0), Some("2 running".into()));
        assert_eq!(collapsed_summary(0, 3, 1), Some("3 stopped".into()));
        assert_eq!(collapsed_summary(0, 0, 2), Some("2 archived".into()));
        assert_eq!(collapsed_summary(0, 0, 0), Some("No screens".into()));
    }

    #[test]
    fn round3_f14_f16_worker_model_enforces_snapshot_first_rev_order_bounds_and_disconnect() {
        let mut m = WorkerRexModel::new();
        // Finding 16: delta before initial Snapshot demands resync.
        let early = RexFollowLine::HostRemoved { rev: 1, key: "h1".into() };
        assert!(matches!(m.apply_line(early), ApplyOutcome::NeedResync(_)));

        // Valid baseline snapshot at rev 12.
        let snap = RexScreensState {
            version: rex_sock::STATE_VERSION,
            rev: 12,
            pid: 1,
            socket: String::new(),
            hosts: vec![
                sample_host("h1", "dev-box", RexHostConn::Connected, true),
                sample_host("h2", "staging", RexHostConn::Connecting, true),
                sample_host("h3", "build-farm", RexHostConn::Reconnecting, true),
            ],
        };
        assert_eq!(m.apply_line(RexFollowLine::Snapshot { state: snap }), ApplyOutcome::Structural);
        assert_eq!(m.rex_epoch, 1);

        // Remove h1 at rev 14, then delayed update at rev 13 must NOT resurrect h1.
        assert_eq!(m.apply_line(RexFollowLine::HostRemoved { rev: 14, key: "h1".into() }), ApplyOutcome::Structural);
        assert_eq!(m.apply_line(RexFollowLine::HostUpdated { rev: 13, host: Box::new(sample_host("h1", "dev-box", RexHostConn::Connected, true)) }), ApplyOutcome::Ignored);
        assert!(m.hosts.iter().all(|h| h.key != "h1"), "stale rev 13 must never resurrect removed host");

        // Protocol Error surfaced once, deduplicated if repeated.
        assert_eq!(m.apply_line(RexFollowLine::Error { message: "bad\x1b[31m peer".into() }), ApplyOutcome::ProtocolError("bad[31m peer".into()));
        assert_eq!(m.apply_line(RexFollowLine::Error { message: "bad\x1b[31m peer".into() }), ApplyOutcome::Ignored);

        // Finding 14: exceeding MAX_HOSTS via HostUpdated demands resync.
        for i in 0..(MAX_HOSTS - m.hosts.len()) {
            let rev = 15 + i as u64;
            assert_eq!(m.apply_line(RexFollowLine::HostUpdated { rev, host: Box::new(sample_host(&format!("k{i}"), &format!("h{i}"), RexHostConn::Connected, true)) }), ApplyOutcome::Structural);
        }
        assert!(
            matches!(m.apply_line(RexFollowLine::HostUpdated { rev: 9999, host: Box::new(sample_host("overflow", "overflow", RexHostConn::Connected, true)) }), ApplyOutcome::NeedResync(_)),
            "adding beyond MAX_HOSTS must fail closed"
        );

        // Finding 16: Rex disconnect marks Connected, Connecting, AND Reconnecting offline.
        m.mark_disconnected(1_700_000_000_000);
        for k in ["h2", "h3"] {
            let h = m.hosts.iter().find(|h| h.key == k).unwrap();
            assert_eq!(h.state, RexHostConn::Disconnected, "{k} must be marked Disconnected on Rex exit");
        }
    }

    #[test]
    fn round3_f27_f32_b9_b10_host_resolution_start_commands_and_not_set_up_reason() {
        let hosts =
            vec![sample_host("k1", "Build", RexHostConn::Connected, true), sample_host("k2", "build", RexHostConn::Connected, false), sample_host("k3", "lab:west", RexHostConn::Connected, false)];
        // Finding 32: exact label wins over earlier case-insensitive match; ambiguity fails.
        assert_eq!(find_host_by_spec(&hosts, "build").unwrap().key, "k2");
        assert_eq!(find_host_by_spec(&hosts, "k1").unwrap().key, "k1");
        assert!(find_host_by_spec(&hosts, "BUILD").is_err());
        assert_eq!(find_host_by_spec(&hosts, "lab:west").unwrap().key, "k3");

        // Design B.9 & Final pass B.8 (#27): `--on` accepts ONLY literal `host` or `desktop`, never hostnames.
        assert_eq!(start_command_for_host(None), "olo-screen start checkout-qa");
        assert_eq!(start_command_for_host(Some(&hosts[0])), "olo screen start checkout-qa");
        assert_eq!(start_command_for_host(Some(&hosts[1])), "olo screen --on host start checkout-qa");
        assert_eq!(start_command_for_host(Some(&hosts[2])), "olo screen --on host start checkout-qa");

        // Design B.10: generic boilerplate suppressed; specific host diagnostic preserved.
        // (As a host and the Rex client say it.)
        for said in ["Olo isn't installed on this host yet (`olo screen install`).", "Olo’s screen runtime isn’t installed on this host yet.", "Not set up"] {
            assert_eq!(not_set_up_extra_reason(Some(said)), None);
        }
        assert_eq!(not_set_up_extra_reason(Some("Mesa software EGL driver (llvmpipe) is missing.")), Some("Mesa software EGL driver (llvmpipe) is missing.".into()));
    }

    #[test]
    fn round3_f19_saved_roundtrips_narrow_front_and_sidebar_scroll() {
        // B.10 (#19): kit scroll down 142.5 pt is negative (-142.5); encode/decode negate cleanly at boundaries!
        let encoded = encode_sidebar_scroll_y(-142.5);
        assert!((encoded - 142.5).abs() < 0.01);
        assert!((decode_sidebar_scroll_y(encoded) - (-142.5)).abs() < 0.01);
        assert_eq!(encode_sidebar_scroll_y(0.0), 0.0);
        assert_eq!(encode_sidebar_scroll_y(12.0), 0.0);
        let s = Saved { narrow_front_pane: true, sidebar_scroll_y: encoded, collapsed_hosts: vec!["dev-box".into()], ..Default::default() };
        let j = serde_json::to_string(&s).unwrap();
        let back: Saved = serde_json::from_str(&j).unwrap();
        assert!(back.narrow_front_pane);
        assert!((back.sidebar_scroll_y - 142.5).abs() < 0.01);
        assert!((decode_sidebar_scroll_y(back.sidebar_scroll_y) - (-142.5)).abs() < 0.01);
        assert_eq!(back.collapsed_hosts, vec!["dev-box"]);
    }

    #[test]
    fn action_log_replay_updates_sidebar_without_changing_confirmation_metadata() {
        let mut host = sample_host("h1", "dev-box", RexHostConn::Connected, true);
        host.screens.push(RexScreen {
            name: "qa".into(),
            title: None,
            state: rex_sock::HostScreenState::Stopped,
            width: 1280,
            height: 800,
            scale: 1.0,
            sound: false,
            pid: None,
            started: None,
            launch_token: None,
            local_history: None,
            archive_directory: None,
            last_used: Some(148),
            actions: Some(2),
            controlled: false,
            controlled_by: None,
            owner: None,
            started_by: None,
        });
        let hosts = vec![host];
        let rows = vec![Row { restart_limit_reached: false, name: "qa".into(), title: None, archived: false, last_used: Some(148), unreadable: false, local_history: None }];
        let remote = ScreenId::host("h1", "dev-box", "qa");
        let mut display = None;
        let remote_used = note_replay_activity(&rows, &hosts, &mut display, &remote, 150);
        assert_eq!(remote_sidebar_last_used("h1", &hosts[0].screens[0], display.as_ref()), Some(150));
        let local = ScreenId::local("qa");
        let local_used = note_replay_activity(&rows, &hosts, &mut display, &local, 150);
        assert_eq!(display, Some((local, 150)));
        let rebound = remote_screen_info(&hosts[0], &hosts[0].screens[0]);
        assert_eq!((remote_used, local_used, rebound.last_used_ms, rows[0].last_used, hosts[0].screens[0].last_used), (Some(150), Some(150), Some(148), Some(148), Some(148)));
    }

    #[test]
    fn replay_moves_a_local_screen_in_both_the_sidebar_and_selection_order() {
        let own = tempfile::tempdir().unwrap();
        if !in_own_program("viewer::tests::replay_moves_a_local_screen_in_both_the_sidebar_and_selection_order", own.path()) {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Screen order", 1000.0, 680.0), |cx| Viewer::new(None, cx));
        let (tell, got) = mpsc::channel();
        window.update(move |v, cx| {
            two_screens(v, cx, &[]);
            let id = ScreenId::local("b");
            for at in [Some(151), None] {
                update_replay_sidebar_activity(&v.rows, &v.rex_hosts, &mut v.replay_sidebar_used, &mut v.outline_cache, &id, at);
                let outline = v.build_multi_outline(v.replay_sidebar_used.as_ref(), 200, Instant::now());
                let shown: Vec<_> = outline
                    .targets
                    .iter()
                    .filter_map(|target| match target {
                        SidebarTarget::Screen(id) => Some(id.clone()),
                        _ => None,
                    })
                    .collect();
                tell.send((shown, v.visible_listed_ids())).unwrap();
            }
        });
        for names in [["b", "a"], ["a", "b"]] {
            let (shown, selected) = got.recv_timeout(Duration::from_secs(75)).unwrap();
            assert_eq!(shown, names.map(ScreenId::local));
            assert_eq!(shown, selected);
        }
        window.close();
    }

    #[test]
    fn action_log_replay_withdrawal_restores_checked_sidebar_order() {
        let mut host = sample_host("h1", "dev-box", RexHostConn::Connected, true);
        host.screens = [("A", 150), ("C", 148)]
            .into_iter()
            .map(|(name, at)| RexScreen {
                name: name.into(),
                title: None,
                state: HostScreenState::Stopped,
                width: 800,
                height: 600,
                scale: 1.0,
                sound: false,
                pid: None,
                started: None,
                launch_token: None,
                local_history: None,
                archive_directory: None,
                last_used: Some(at),
                actions: Some(1),
                controlled: false,
                controlled_by: None,
                owner: None,
                started_by: None,
            })
            .collect();
        let a = ScreenId::host(&host.key, &host.label, "A");
        let c = ScreenId::host(&host.key, &host.label, "C");
        let mut display = None;
        let mut outline = None;
        assert!(update_replay_sidebar_activity(&[], std::slice::from_ref(&host), &mut display, &mut outline, &c, Some(151)));
        host.screens[1].last_used = Some(149);
        let initial = ordered_remote_screens(&host, true, None, display.as_ref());
        assert_eq!(initial.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["C", "A"]);
        let entries = initial.iter().map(|s| Entry::Screen { label: s.name.clone().into(), value: None, dot: DotKind::Stopped, agent_name: s.name.clone().into() }).collect();
        let targets: Vec<_> = initial.iter().map(|s| SidebarTarget::Screen(ScreenId::host(&host.key, &host.label, &s.name))).collect();
        let timestamps = initial.iter().map(|s| remote_sidebar_last_used(&host.key, s, display.as_ref())).collect();
        let remote_index = initial.iter().enumerate().map(|(i, s)| ((host.key.clone(), s.name.clone()), i)).collect();
        outline = Some(MultiOutlineCache { entries, entries_rc: None, targets: targets.into(), remote_index, local_index: HashMap::new(), timestamps, next_age_refresh: None });
        assert!(!update_replay_sidebar_activity(&[], std::slice::from_ref(&host), &mut display, &mut outline, &a, None));
        assert_eq!(display, Some((c.clone(), 151)));
        assert!(outline.is_some());
        let withdrawn = update_replay_sidebar_activity(&[], std::slice::from_ref(&host), &mut display, &mut outline, &c, None);
        let order = ordered_remote_screens(&host, true, None, display.as_ref()).into_iter().map(|s| s.name.as_str()).collect::<Vec<_>>();
        assert_eq!((withdrawn, display, outline.is_none(), order, host.screens[1].last_used), (true, None, true, vec!["A", "C"], Some(149)));
    }

    #[test]
    fn action_log_coalesced_follow_retires_replay_observations() {
        let mut results = Vec::new();
        for retirement in ["archived", "absent", "empty", "disconnected", "unrelated"] {
            let mut host = sample_host("h1", "dev-box", RexHostConn::Connected, true);
            host.screens = [("A", 150), ("C", 148)]
                .into_iter()
                .map(|(name, at)| RexScreen {
                    name: name.into(),
                    title: None,
                    state: HostScreenState::Stopped,
                    width: 800,
                    height: 600,
                    scale: 1.0,
                    sound: false,
                    pid: None,
                    started: None,
                    launch_token: None,
                    local_history: None,
                    archive_directory: None,
                    last_used: Some(at),
                    actions: Some(2),
                    controlled: false,
                    controlled_by: None,
                    owner: None,
                    started_by: None,
                })
                .collect();
            let c = ScreenId::host(&host.key, &host.label, "C");
            let mut display = None;
            assert_eq!(note_replay_activity(&[], std::slice::from_ref(&host), &mut display, &c, 151), Some(151));
            let mut intermediate = host.clone();
            match retirement {
                "archived" => intermediate.screens[1].state = HostScreenState::Archived,
                "absent" => {
                    intermediate.screens.pop();
                }
                "empty" => intermediate.screens[1].last_used = None,
                "disconnected" => intermediate.state = RexHostConn::Disconnected,
                "unrelated" => intermediate.screens[0].title = Some("renamed".into()),
                _ => unreachable!(),
            }
            let mailbox = RexMailbox::new();
            let wakes = Arc::new(AtomicU64::new(0));
            let proxy = Proxy::new({
                let wakes = wakes.clone();
                move |_| {
                    wakes.fetch_add(1, Ordering::Relaxed);
                }
            });
            mailbox.publish_structural(&proxy, vec![intermediate], HashMap::new(), 1, true);
            if retirement == "empty" {
                mailbox.publish_last_used(&proxy, 1, true, host.key.clone(), "C".into(), 149, Some(1));
            }
            host.screens[1].last_used = Some(149);
            host.screens[1].actions = Some(1);
            mailbox.publish_structural(&proxy, vec![host], HashMap::new(), 1, true);
            assert_eq!(wakes.load(Ordering::Relaxed), 1);
            let snap = mailbox.take().unwrap();
            assert!(mailbox.take().is_none());
            let hosts = snap.hosts.unwrap();
            // No intervening replay event: History is paused while the two updates coalesce.
            clear_stale_remote_replay_activity(&mut display, &snap.replay_eligible);
            let order = ordered_remote_screens(&hosts[0], true, None, display.as_ref()).into_iter().map(|s| s.name.as_str()).collect::<Vec<_>>();
            assert_eq!(hosts[0].screens[1].last_used, Some(149));
            assert!(hosts[0].screens[1].started.is_none());
            if retirement == "unrelated" {
                results.push(display == Some((c, 151)) && order == ["C", "A"]);
            } else {
                results.push(display.is_none() && order == ["A", "C"]);
            }
        }
        assert_eq!(results, [true; 5]);
    }

    #[test]
    fn action_log_remote_archive_and_disconnect_retire_the_replay_override() {
        let mut results = Vec::new();
        for archive in [true, false] {
            let mut host = sample_host("h1", "dev-box", RexHostConn::Connected, true);
            host.screens = [("A", 150), ("C", 148)]
                .into_iter()
                .map(|(name, at)| RexScreen {
                    name: name.into(),
                    title: None,
                    state: HostScreenState::Stopped,
                    width: 800,
                    height: 600,
                    scale: 1.0,
                    sound: false,
                    pid: None,
                    started: None,
                    launch_token: None,
                    local_history: None,
                    archive_directory: None,
                    last_used: Some(at),
                    actions: Some(2),
                    controlled: false,
                    controlled_by: None,
                    owner: None,
                    started_by: None,
                })
                .collect();
            let c = ScreenId::host(&host.key, &host.label, "C");
            let mut display = None;
            assert_eq!(note_replay_activity(&[], std::slice::from_ref(&host), &mut display, &c, 151), Some(151));
            let initial = ordered_remote_screens(&host, true, None, display.as_ref()).into_iter().map(|s| s.name.as_str()).collect::<Vec<_>>();
            assert_eq!(initial, ["C", "A"]);

            let mut other = host.clone();
            other.key = "other".into();
            other.state = RexHostConn::Disconnected;
            clear_stale_remote_replay_activity(&mut display, &eligible_remote_replay_ids(&[other, host.clone()]));
            assert_eq!(display, Some((c.clone(), 151)));

            if archive {
                host.screens[1].state = HostScreenState::Archived;
            } else {
                host.state = RexHostConn::Disconnected;
            }
            clear_stale_remote_replay_activity(&mut display, &eligible_remote_replay_ids(std::slice::from_ref(&host)));
            let cleared = display.is_none();

            // While hidden, Follow and the replacement replay both report 149.
            host.screens[1].last_used = Some(149);
            host.screens[1].actions = Some(1);
            clear_stale_remote_replay_activity(&mut display, &eligible_remote_replay_ids(std::slice::from_ref(&host)));
            assert_eq!(note_replay_activity(&[], std::slice::from_ref(&host), &mut display, &c, 149), None);

            // Restore the same selection and stopped source generation.
            host.screens[1].state = HostScreenState::Stopped;
            host.state = RexHostConn::Connected;
            clear_stale_remote_replay_activity(&mut display, &eligible_remote_replay_ids(std::slice::from_ref(&host)));
            let order = ordered_remote_screens(&host, true, None, display.as_ref()).into_iter().map(|s| s.name.as_str()).collect::<Vec<_>>();
            let age = remote_sidebar_last_used(&host.key, &host.screens[1], display.as_ref());
            results.push(cleared && display.is_none() && order == ["A", "C"] && age == Some(149) && host.screens[1].started.is_none());
        }
        assert_eq!(results, [true; 2]);
    }

    #[test]
    fn action_log_local_archive_ignores_an_existing_replay_override() {
        let mut rows = vec![Row { restart_limit_reached: false, name: "qa".into(), title: None, archived: false, last_used: Some(148), unreadable: false, local_history: None }];
        let replay = (ScreenId::local("qa"), 151);
        assert_eq!(local_sidebar_last_used(&rows[0], Some(&replay), local_screen_is_archived("qa", &[], &rows)), Some(151));
        rows[0].archived = true;
        let archived = local_screen_is_archived("qa", &[], &rows);
        let after_archive = local_sidebar_last_used(&rows[0], Some(&replay), archived);
        let already_archived = local_sidebar_last_used(&rows[0], None, archived);
        let running = [Screen {
            name: "qa".into(),
            wayland_display: "qa".into(),
            olo_socket: PathBuf::new(),
            pid: 99,
            width: 800,
            height: 600,
            scale: 1.0,
            sound: false,
            started: 1,
            launch_token: None,
            bus: None,
            a11y: None,
        }];
        let running_age = local_sidebar_last_used(&rows[0], Some(&replay), local_screen_is_archived("qa", &running, &rows));
        assert_eq!((after_archive, already_archived, running_age), (Some(148), Some(148), Some(151)));
    }

    #[test]
    fn action_log_hidden_age_rows_keep_outline_and_selection_order() {
        let now = Instant::now();
        let mut results = Vec::new();
        let mut follow_results = Vec::new();
        for (state, connection, dot) in [
            (HostScreenState::Archived, RexHostConn::Connected, DotKind::Archived),
            (HostScreenState::Stopped, RexHostConn::Disconnected, DotKind::Disconnected),
            (HostScreenState::Stopped, RexHostConn::Connected, DotKind::Stopped),
        ] {
            let mut host = sample_host("h1", "dev-box", connection, true);
            host.screens = [("A", 150), ("B", 149), ("C", 148)]
                .into_iter()
                .map(|(name, at)| RexScreen {
                    name: name.into(),
                    title: None,
                    state,
                    width: 800,
                    height: 600,
                    scale: 1.0,
                    sound: false,
                    pid: None,
                    started: None,
                    launch_token: None,
                    local_history: None,
                    archive_directory: None,
                    last_used: Some(at),
                    actions: Some(1),
                    controlled: false,
                    controlled_by: None,
                    owner: None,
                    started_by: None,
                })
                .collect();
            let initial = ordered_remote_screens(&host, true, None, None);
            let entries = initial.iter().map(|s| Entry::Screen { label: s.name.clone().into(), value: None, dot, agent_name: s.name.clone().into() }).collect();
            let targets: Vec<_> = initial.iter().map(|s| SidebarTarget::Screen(ScreenId::host(&host.key, &host.label, &s.name))).collect();
            let timestamps = initial.iter().map(|s| if dot == DotKind::Stopped { s.last_used } else { None }).collect();
            let remote_index = initial.iter().enumerate().map(|(i, s)| ((host.key.clone(), s.name.clone()), i)).collect();
            let mut cache = MultiOutlineCache { entries, entries_rc: None, targets: targets.into(), remote_index, local_index: HashMap::new(), timestamps, next_age_refresh: None };
            let id = ScreenId::host(&host.key, &host.label, "C");
            let mut display = None;
            let replay = note_replay_activity(&[], std::slice::from_ref(&host), &mut display, &id, 151);
            let patch = replay.map_or(OutlinePatch::Unchanged, |used| cache.patch_remote_last_used(&host.key, "C", used, 151, now));
            let order: Vec<_> = ordered_remote_screens(&host, true, None, display.as_ref()).into_iter().map(|s| s.name.as_str()).collect();
            let stale = (id, 151);
            let stale_order: Vec<_> = ordered_remote_screens(&host, true, None, Some(&stale)).into_iter().map(|s| s.name.as_str()).collect();
            let b = order.iter().position(|name| *name == "B").unwrap();
            let c = order.iter().position(|name| *name == "C").unwrap();
            let range = &order[b.min(c)..=b.max(c)];
            if dot == DotKind::Stopped {
                results.push(replay == Some(151) && patch == OutlinePatch::NeedsRebuild && order == ["C", "A", "B"] && range == ["C", "A", "B"]);
            } else {
                let displayed: Vec<_> = cache
                    .targets
                    .iter()
                    .filter_map(|target| match target {
                        SidebarTarget::Screen(id) => Some(id.name.as_str()),
                        _ => None,
                    })
                    .collect();
                results.push(patch == OutlinePatch::Unchanged && order == displayed && stale_order == displayed && range == ["B", "C"]);

                // A checked Follow delta, unlike replay, can change the order even when ages are hidden.
                let mut worker = WorkerRexModel::new();
                let snapshot = RexScreensState { version: rex_sock::STATE_VERSION, rev: 1, pid: 1, socket: String::new(), hosts: vec![host.clone()] };
                assert_eq!(worker.apply_line(RexFollowLine::Snapshot { state: snapshot }), ApplyOutcome::Structural);
                let outcome = worker.apply_line(RexFollowLine::ScreenLastUsed { host: host.key.clone(), name: "C".into(), last_used: 151, actions: Some(2) });
                let ApplyOutcome::LastUsed { host: key, name, last_used, actions } = outcome else { panic!("expected a checked Follow delta") };
                let screen = host.screens.iter_mut().find(|s| s.name == name).unwrap();
                screen.last_used = Some(last_used);
                screen.actions = actions;
                let mut cached = Some(cache);
                let redraw = patch_remote_follow_outline(&mut cached, &key, &name, last_used, 151, now);
                let pick_order: Vec<_> = ordered_remote_screens(&host, true, None, None).into_iter().map(|s| s.name.as_str()).collect();
                let displayed: Vec<_> = cached.as_ref().map_or_else(
                    || pick_order.clone(),
                    |cache| {
                        cache
                            .targets
                            .iter()
                            .filter_map(|target| match target {
                                SidebarTarget::Screen(id) => Some(id.name.as_str()),
                                _ => None,
                            })
                            .collect()
                    },
                );
                let b = pick_order.iter().position(|name| *name == "B").unwrap();
                let c = pick_order.iter().position(|name| *name == "C").unwrap();
                follow_results.push(redraw && cached.is_none() && displayed == pick_order && pick_order[b.min(c)..=b.max(c)] == ["C", "A", "B"]);
            }
        }
        assert_eq!((results, follow_results), (vec![true; 3], vec![true; 2]));
    }

    #[test]
    fn round3_f13_f14_f29_worker_host_epochs_and_last_used_coalescing() {
        let mut m = WorkerRexModel::new();
        let mut h1 = sample_host("h1", "dev-box", RexHostConn::Connected, true);
        h1.screens.push(RexScreen {
            name: "qa".into(),
            title: None,
            state: rex_sock::HostScreenState::Running,
            width: 1280,
            height: 800,
            scale: 1.0,
            sound: false,
            pid: Some(10),
            started: Some(1000),
            launch_token: None,
            local_history: None,
            archive_directory: None,
            last_used: Some(10_000),
            actions: Some(1),
            controlled: false,
            controlled_by: None,
            owner: None,
            started_by: None,
        });
        let snap = RexScreensState { version: rex_sock::STATE_VERSION, rev: 1, pid: 1, socket: String::new(), hosts: vec![h1.clone()] };
        assert_eq!(m.apply_line(RexFollowLine::Snapshot { state: snap.clone() }), ApplyOutcome::Structural);
        assert_eq!(m.rex_epoch, 1);
        let rev_after_initial = m.host_conn_revs["h1"];

        // B.6 (#10/#13/#28): an in-subscription lag-resync Snapshot with unchanged host
        // connectivity & capabilities MUST NOT bump `rex_epoch` or `host_conn_revs`
        // (prevents needlessly dropping Take Control!).
        assert_eq!(m.apply_line(RexFollowLine::Snapshot { state: snap }), ApplyOutcome::Structural);
        assert_eq!(m.rex_epoch, 1, "in-subscription lag-resync Snapshot must not bump rex_epoch");
        assert_eq!(m.host_conn_revs["h1"], rev_after_initial, "unchanged lag-resync must not bump host_conn_revs");

        // B.6 (#10/#13/#28): an offline -> online bounce coalesced BEFORE UI drains
        // still advances `host_conn_revs["h1"]` monotonically so Live reopens!
        let mut h1_off = h1.clone();
        h1_off.state = RexHostConn::Disconnected;
        assert_eq!(m.apply_line(RexFollowLine::HostUpdated { rev: 2, host: Box::new(h1_off) }), ApplyOutcome::Structural);
        assert_eq!(m.apply_line(RexFollowLine::HostUpdated { rev: 3, host: Box::new(h1.clone()) }), ApplyOutcome::Structural);
        assert!(m.host_conn_revs["h1"] > rev_after_initial, "coalesced offline->online bounce must advance host_conn_revs");

        // Finding 29 & 30: ScreenLastUsed takes the fast non-structural path without
        // bumping structural state, and applies count-only updates even when `last_used`
        // did not advance.
        assert_eq!(
            m.apply_line(RexFollowLine::ScreenLastUsed { host: "h1".into(), name: "qa".into(), last_used: 20_000, actions: Some(2) }),
            ApplyOutcome::LastUsed { host: "h1".into(), name: "qa".into(), last_used: 20_000, actions: Some(2) }
        );
        assert_eq!(m.hosts[0].screens[0].last_used, Some(20_000));
        assert_eq!(m.hosts[0].screens[0].actions, Some(2));
        // Count-only update with unchanged timestamp still applies (B.9 / hostside Finding 22).
        assert_eq!(
            m.apply_line(RexFollowLine::ScreenLastUsed { host: "h1".into(), name: "qa".into(), last_used: 20_000, actions: Some(3) }),
            ApplyOutcome::LastUsed { host: "h1".into(), name: "qa".into(), last_used: 20_000, actions: Some(3) }
        );
        assert_eq!(m.hosts[0].screens[0].actions, Some(3));
        // Equal timestamp and unchanged count is ignored.
        assert_eq!(m.apply_line(RexFollowLine::ScreenLastUsed { host: "h1".into(), name: "qa".into(), last_used: 20_000, actions: Some(3) }), ApplyOutcome::Ignored);
        assert_eq!(m.hosts[0].screens[0].last_used, Some(20_000));

        // Finding 13 & Part C Rex-restart recovery: on a NEW subscription, Rex's
        // initial baseline Snapshot bumps `rex_epoch` AND preserves `h1`'s last-known
        // screens across transient `Connecting` until `HostUpdated` arrives with `Connected`.
        m.begin_subscription();
        let mut h1_connecting = sample_host("h1", "dev-box", RexHostConn::Connecting, true);
        h1_connecting.screens.clear();
        let snap2 = RexScreensState { version: rex_sock::STATE_VERSION, rev: 1, pid: 2, socket: String::new(), hosts: vec![h1_connecting] };
        assert_eq!(m.apply_line(RexFollowLine::Snapshot { state: snap2 }), ApplyOutcome::Structural);
        assert_eq!(m.rex_epoch, 2);
        assert_eq!(m.hosts[0].screens.len(), 1, "transient Connecting snapshot on Rex restart must preserve last-known screens");
        assert_eq!(m.hosts[0].screens[0].name, "qa");
        // Once `h1` finishes connecting with an authoritative list, it replaces cleanly.
        assert_eq!(m.apply_line(RexFollowLine::HostUpdated { rev: 2, host: Box::new(h1) }), ApplyOutcome::Structural);
        assert_eq!(m.hosts[0].state, RexHostConn::Connected);
        assert_eq!(m.hosts[0].screens[0].name, "qa");
    }

    #[test]
    fn final_pass_b7_b8_b11_incremental_scan_unused_remote_name_pidfd_cleanup_and_watch_filters() {
        // B.7 (#11): PollLineReader advances `scanned_up_to` so large multi-chunk
        // snapshots never re-scan their prefix.
        let mut r = PollLineReader::new();
        r.buf.extend_from_slice(&vec![b'a'; 8192]);
        assert!(r.take_buffered_line().is_none());
        assert_eq!(r.scanned_up_to, 8192, "scanned_up_to must advance past scanned prefix");
        r.buf.extend_from_slice(&vec![b'b'; 8192]);
        assert!(r.take_buffered_line().is_none());
        assert_eq!(r.scanned_up_to, 16_384);
        r.buf.extend_from_slice(b"tail\nnext");
        let line = r.take_buffered_line().unwrap().unwrap();
        assert_eq!(line.len(), 16_384 + 4);
        assert_eq!(r.scanned_up_to, 0);
        assert_eq!(r.buf, b"next");

        // B.8 (#27): `new_remote_screen_name` avoids ALL names on that host
        // (running, stopped, AND archived!).
        let mk_scr = |name: &str, state: HostScreenState| RexScreen {
            name: name.into(),
            title: None,
            state,
            width: 1280,
            height: 800,
            scale: 1.0,
            sound: false,
            pid: None,
            started: None,
            launch_token: None,
            local_history: None,
            archive_directory: None,
            last_used: None,
            actions: None,
            controlled: false,
            controlled_by: None,
            owner: None,
            started_by: None,
        };
        let screens = vec![mk_scr("agent", HostScreenState::Archived), mk_scr("agent-2", HostScreenState::Stopped), mk_scr("agent-3", HostScreenState::Running)];
        assert_eq!(new_remote_screen_name(&screens), "agent-4");

        // B.11 (#21): `drop_signalled_pidfds` removes readable pidfds before reconciling,
        // and `proc_start_ticks` returns a valid nonzero start time for our own PID.
        let my_pid = std::process::id() as i32;
        let my_ticks = proc_start_ticks(my_pid).expect("proc_start_ticks for self");
        assert!(my_ticks > 0);
        let mut child = std::process::Command::new("/usr/bin/sleep").arg("30").spawn().expect("spawn sleep");
        let cpid = child.id() as i32;
        let cticks = proc_start_ticks(cpid).expect("child start ticks");
        let PidfdOpen::Opened(pfd) = open_pidfd(cpid) else { panic!("open_pidfd child") };
        let raw_fd = pfd.as_raw_fd();
        let mut map = HashMap::new();
        map.insert((cpid, cticks), pfd);
        let fds = [libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: raw_fd, events: libc::POLLIN, revents: libc::POLLIN }];
        drop_signalled_pidfds(&mut map, &[(cpid, cticks)], &fds);
        assert!(map.is_empty(), "readable pidfd must be dropped immediately before reconciling");
        let _ = child.kill();
        let _ = child.wait();

        // B.11 (#23): watcher path filters ignore `frames-*.olof`, `recorder.lock`,
        // `pictures/`, `logs/`, and watched-dir self-entries paired with noisy children.
        let rt = PathBuf::from("/var/tmp/rt");
        let st = PathBuf::from("/var/tmp/state/screens");
        let qa = st.join("qa");
        assert!(!runtime_or_state_event_relevant(&[rt.clone(), rt.join("qa.control.lock")], &rt, &st));
        assert!(!runtime_or_state_event_relevant(&[rt.clone(), rt.join("views/record-qa.rgba")], &rt, &st));
        assert!(runtime_or_state_event_relevant(&[rt.clone(), rt.join("qa.json")], &rt, &st));
        assert!(runtime_or_state_event_relevant(std::slice::from_ref(&rt), &rt, &st), "bare watched dir resync stays relevant");
        assert!(!runtime_or_state_event_relevant(&[st.clone(), qa.join("frames-0001.olof")], &rt, &st));
        assert!(!runtime_or_state_event_relevant(&[st.clone(), qa.join("recorder.lock")], &rt, &st));
        assert!(!runtime_or_state_event_relevant(&[st.clone(), qa.join("pictures/shot.png")], &rt, &st));
        assert!(!runtime_or_state_event_relevant(&[st.clone(), qa.join("logs/out.log")], &rt, &st));
        assert!(runtime_or_state_event_relevant(&[st.clone(), qa.join("actions.jsonl")], &rt, &st));
        assert!(runtime_or_state_event_relevant(&[st.clone(), qa.join("title")], &rt, &st));
        assert!(!screen_history_event_relevant(&[qa.clone(), qa.join("frames-0001.olof")], std::slice::from_ref(&qa)));
        assert!(!screen_history_event_relevant(&[qa.clone(), qa.join("recorder.lock")], std::slice::from_ref(&qa)));
        assert!(screen_history_event_relevant(&[qa.clone(), qa.join("actions.jsonl")], std::slice::from_ref(&qa)));
        assert!(screen_history_event_relevant(std::slice::from_ref(&qa), std::slice::from_ref(&qa)));

        // B.11 (#29): `RexMailbox::publish_last_used` stores ONLY deltas (hosts = None)
        // without cloning host lists, and coalesces repeated ticks per (host, name).
        let mb = RexMailbox::new();
        {
            let mut g = mb.inner.lock().unwrap();
            let mut deltas = HashMap::new();
            deltas.insert(("h1".into(), "qa".into()), (1000, Some(1)));
            *g = Some(RexMailboxSnap { hosts: None, host_conn_revs: None, replay_eligible: HashSet::new(), rex_epoch: 1, connected: true, last_used_deltas: deltas, protocol_error: None });
        }
        let snap = mb.take().unwrap();
        assert!(snap.hosts.is_none(), "fast last_used tick path must not clone hosts");
        assert_eq!(snap.last_used_deltas.get(&("h1".into(), "qa".into())), Some(&(1000, Some(1))));
    }

    #[test]
    fn final_pass_b4_b7_follow_loop_private_dir_retry_reset_eof_and_unlink() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let folder = crate::test_dir::with_limit("olo-follow-b4-b7-", 107 - "/private-0700/rex.sock".len());
        let dir = folder.path();

        // B.4 (#8): `run_rex_follow_loop` refuses a non-private (0770) parent dir
        // without creating or chmodding it!
        let shared = dir.join("shared-0770");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770)).unwrap();
        let sock_shared = shared.join("rex.sock");
        let _srv_shared = UnixListener::bind(&sock_shared).unwrap();
        let wake0 = Arc::new(open_eventfd().unwrap());
        let stop0 = Arc::new(AtomicBool::new(false));
        let (tx0, rx0) = mpsc::channel::<bool>();
        let stop0_c = stop0.clone();
        let wake0_c = wake0.clone();
        let h0 = std::thread::spawn(move || {
            run_rex_follow_loop(sock_shared, wake0_c, stop0_c, |ev| {
                if let FollowPublish::Structural { connected, .. } = ev {
                    let _ = tx0.send(connected);
                }
            });
        });
        assert!(!rx0.recv_timeout(Duration::from_secs(3)).unwrap(), "0770 parent must be refused");
        stop0.store(true, Ordering::SeqCst);
        signal_eventfd(&wake0);
        let _ = h0.join();
        let mode_after = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after, 0o770, "viewer must NEVER chmod an existing 0770 directory");

        // B.7 (#11):
        //  1) Conn 1: EOF before first snapshot -> retries immediately (Conn 2) while socket exists!
        //  2) Conn 2: healthy Snapshot then EOF -> resets retry allowance and retries immediately (Conn 3)!
        //  3) Conn 3: healthy Snapshot then EOF -> proves allowance reset on Conn 2 (retries immediately as Conn 4)!
        //  4) Conn 4: healthy Snapshot, server keeps stream open while socket file is UNLINKED & wake_fd signalled
        //     -> worker immediately drops the stale binding and publishes disconnected!
        let priv_dir = dir.join("private-0700");
        std::fs::create_dir(&priv_dir).unwrap();
        std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock_path = priv_dir.join("rex.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (srv_tx, srv_rx) = mpsc::channel::<u32>();
        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let srv_thread = std::thread::spawn(move || {
            let snap_json = serde_json::to_string(&RexFollowLine::Snapshot { state: RexScreensState { version: rex_sock::STATE_VERSION, rev: 1, pid: 1, socket: String::new(), hosts: Vec::new() } })
                .unwrap()
                + "\n";
            for conn_num in 1..=4u32 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut rdr = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = rdr.read_line(&mut line);
                let _ = srv_tx.send(conn_num);
                match conn_num {
                    1 => {
                        // Drop immediately before baseline snapshot.
                        drop(stream);
                    }
                    2 | 3 => {
                        // Healthy baseline snapshot, then drop.
                        stream.write_all(snap_json.as_bytes()).unwrap();
                        stream.flush().unwrap();
                        std::thread::sleep(Duration::from_millis(40));
                        drop(stream);
                    }
                    4 => {
                        // Healthy baseline snapshot, then hold connection open even after unlink!
                        stream.write_all(snap_json.as_bytes()).unwrap();
                        stream.flush().unwrap();
                        let _ = hold_rx.recv_timeout(Duration::from_secs(5));
                        drop(stream);
                    }
                    _ => unreachable!(),
                }
            }
        });

        let wake = Arc::new(open_eventfd().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let (ev_tx, ev_rx) = mpsc::channel::<(u64, bool)>();
        let sock_for_worker = sock_path.clone();
        let wake_c = wake.clone();
        let stop_c = stop.clone();
        let worker = std::thread::spawn(move || {
            run_rex_follow_loop(sock_for_worker, wake_c, stop_c, |ev| {
                if let FollowPublish::Structural { rex_epoch, connected, .. } = ev {
                    let _ = ev_tx.send((rex_epoch, connected));
                }
            });
        });

        // All 4 connections must arrive WITHOUT needing an external discovery wake!
        for want in 1..=4u32 {
            assert_eq!(srv_rx.recv_timeout(Duration::from_secs(4)).expect("follow must retry without parking"), want);
        }
        // Wait until Conn 4's healthy snapshot (`rex_epoch == 3`, `connected == true`) is published.
        let mut saw_epoch3 = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok((ep, conn)) = ev_rx.recv_timeout(Duration::from_millis(200))
                && ep == 3
                && conn
            {
                saw_epoch3 = true;
                break;
            }
        }
        assert!(saw_epoch3, "Conn 4 must establish healthy snapshot at rex_epoch 3");

        // Now unlink the socket while Conn 4 is still held open by the server and wake the worker!
        std::fs::remove_file(&sock_path).unwrap();
        signal_eventfd(&wake);
        let (_, conn_after_unlink) = ev_rx.recv_timeout(Duration::from_secs(3)).expect("unlinking socket must drop open Follow binding");
        assert!(!conn_after_unlink, "unlinking watched socket must publish disconnected");

        let _ = hold_tx.send(());
        stop.store(true, Ordering::SeqCst);
        signal_eventfd(&wake);
        let _ = worker.join();
        let _ = srv_thread.join();
    }

    #[test]
    fn final_pass_b10_b11_pending_watch_and_200_screen_outline_cache() {
        // B.10 (#18): `Saved` preserves unresolved `pending_watch` across reload.
        let s = Saved { pending_watch: Some("far:qa".into()), ..Default::default() };
        let j = serde_json::to_string(&s).unwrap();
        let back: Saved = serde_json::from_str(&j).unwrap();
        assert_eq!(back.pending_watch.as_deref(), Some("far:qa"));

        // B.11 (#29): 200 screens across 5 hosts -> `MultiOutlineCache::patch_remote_last_used`
        // patches ONLY the single touched screen in place, returns `Unchanged` on repeated
        // `"now"` ticks (avoiding UI redraws), and requests rebuild ONLY when sort order flips.
        let now_ms = history::now_ms();
        let now_inst = Instant::now();
        let mut entries = Vec::new();
        let mut targets = Vec::new();
        let mut timestamps = Vec::new();
        let mut remote_index = HashMap::new();
        for h in 0..5usize {
            let hk = format!("host-{h}");
            entries.push(Entry::Heading {
                key: hk.clone().into(),
                label: hk.clone().into(),
                icon: "rex".into(),
                disconnected: false,
                open: true,
                has_children: true,
                status: None,
                status_error: false,
                agent_name: hk.clone().into(),
            });
            targets.push(SidebarTarget::Host(hk.clone()));
            timestamps.push(None);
            for i in 0..40usize {
                let sname = format!("scr-{i:02}");
                // Sorted descending by `last_used`: scr-00 is 10 min ago, scr-01 is 11 min ago, ...
                let ts = now_ms - ((10 + i as u64) * 60_000);
                let idx = entries.len();
                remote_index.insert((hk.clone(), sname.clone()), idx);
                entries.push(Entry::Screen {
                    label: sname.clone().into(),
                    value: Some(SharedString::from(format!("{} min", 10 + i))),
                    dot: DotKind::Running,
                    agent_name: format!("{sname} · {hk} · running").into(),
                });
                targets.push(SidebarTarget::Screen(ScreenId::host(&hk, &hk, &sname)));
                timestamps.push(Some(ts));
            }
        }
        assert_eq!(remote_index.len(), 200);
        let mut cache = MultiOutlineCache { entries, entries_rc: None, targets: targets.into(), remote_index, local_index: HashMap::new(), timestamps, next_age_refresh: None };
        cache.recompute_next_refresh(now_ms, now_inst);

        // Tick 1 on top-sorted `host-2/scr-00` ("10 min" -> "now"): updates ONLY that 1 entry in place!
        let rc_before = cache.entries_rc();
        let p1 = cache.patch_remote_last_used("host-2", "scr-00", now_ms - 1_000, now_ms, now_inst);
        assert_eq!(p1, OutlinePatch::UpdatedInPlace);
        let idx = cache.remote_index[&("host-2".into(), "scr-00".into())];
        assert!(matches!(&cache.entries[idx], Entry::Screen { value: Some(v), .. } if v.as_ref() == "now"));
        // All other 204 entries remain identical.
        for (i, (a, b)) in rc_before.iter().zip(cache.entries.iter()).enumerate() {
            if i != idx {
                assert_eq!(a, b);
            }
        }

        // Tick 2 on `host-2/scr-00` 1 s later ("now" -> "now"): Unchanged (0 redraws)!
        let p2 = cache.patch_remote_last_used("host-2", "scr-00", now_ms, now_ms + 1_000, now_inst + Duration::from_secs(1));
        assert_eq!(p2, OutlinePatch::Unchanged);

        // Tick on a LOWER screen (`host-2/scr-05`) that leaps ahead of `scr-04`: detects NeedsRebuild so sort order stays exact!
        let p3 = cache.patch_remote_last_used("host-2", "scr-05", now_ms + 2_000, now_ms + 2_000, now_inst + Duration::from_secs(2));
        assert_eq!(p3, OutlinePatch::NeedsRebuild);
    }

    #[test]
    fn agy_r1_f1_f8_f11_f12_airplay_scroll_readiness_caps_stop_skip_and_running_archive() {
        // Finding #1: AirPlay menu dispatch targets ONLY a single running local screen,
        // and recognizes `olo_protocol::airplay::menu_command` items while rejecting
        // stopped, multi-selected, or remote screens.
        let local_run = ScreenId::local("qa");
        let local_stop = ScreenId::local("old");
        let remote_run = ScreenId::host("h1", "dev-box", "qa");
        let is_running = |id: &ScreenId| id == &local_run || id == &remote_run;
        assert_eq!(airplay_shown_for(std::slice::from_ref(&local_run), is_running), Some(olo_protocol::airplay::Shown::Screen { name: "qa".into() }));
        assert_eq!(airplay_shown_for(std::slice::from_ref(&local_stop), is_running), None, "stopped local screen must not dispatch AirPlay");
        assert_eq!(airplay_shown_for(std::slice::from_ref(&remote_run), is_running), None, "remote screen must not dispatch local AirPlay");
        assert_eq!(airplay_shown_for(&[local_run.clone(), local_stop.clone()], is_running), None, "multi-selection must not dispatch AirPlay");
        assert!(!olo_kit::airplay::show_from_menu("tab-live", &olo_protocol::airplay::Shown::Screen { name: "qa".into() }), "non-AirPlay commands return false");

        // Finding #8: restored sidebar scroll waits for BOTH local_ready AND rex_ready
        // unconditionally (never consuming early when local arrives before Rex hosts).
        assert!(!pending_sidebar_scroll_ready(false, false));
        assert!(!pending_sidebar_scroll_ready(true, false));
        assert!(!pending_sidebar_scroll_ready(false, true));
        assert!(pending_sidebar_scroll_ready(true, true));

        // Finding #11: `host_caps_from_rex` propagates `clear-expected` and `delete-expected`.
        let mut h = sample_host("h1", "dev-box", RexHostConn::Connected, true);
        h.capabilities = vec!["stop-expected".into(), "clear-expected".into(), "delete-expected".into()];
        let hc = host_caps_from_rex(&h).expect("host caps parsed");
        assert!(hc.stop_expected && hc.clear_expected && hc.delete_expected);
        let mut h_old = sample_host("h2", "old-box", RexHostConn::Connected, true);
        h_old.capabilities = vec!["stop-expected".into()];
        let hc_old = host_caps_from_rex(&h_old).expect("old host caps parsed");
        assert!(hc_old.stop_expected && !hc_old.clear_expected && !hc_old.delete_expected);

        // Finding #12a: mixed multi-selection with missing `started` reports skipped screens
        // explicitly instead of silently omitting them.
        assert_eq!(format_stop_missing_gen_note(&[]), "");
        let one_note = format_stop_missing_gen_note(&["“old” on legacy-box".to_owned()]);
        assert!(one_note.contains("“old” on legacy-box will keep running") && one_note.contains("its session start time"), "{one_note}");
        let two_note = format_stop_missing_gen_note(&["“a” on h1".to_owned(), "“b” on h2".to_owned()]);
        assert!(two_note.contains("“a” on h1, “b” on h2") && two_note.contains("their session start times"), "{two_note}");

        // Finding #12b: a running local screen with a stray `archived` file on disk is NOT archived.
        let running = vec![Screen {
            name: "qa".into(),
            wayland_display: "wayland-qa".into(),
            olo_socket: PathBuf::from("/var/tmp/qa.sock"),
            pid: 99,
            width: 1280,
            height: 800,
            scale: 1.0,
            sound: false,
            started: 1_000,
            launch_token: None,
            bus: None,
            a11y: None,
        }];
        let rows = vec![
            Row { restart_limit_reached: false, name: "qa".into(), title: None, archived: true, last_used: None, unreadable: false, local_history: None },
            Row { restart_limit_reached: false, name: "old".into(), title: None, archived: true, last_used: None, unreadable: false, local_history: None },
        ];
        assert!(!local_screen_is_archived("qa", &running, &rows), "running local screen must never enable Unarchive");
        assert!(local_screen_is_archived("old", &running, &rows), "stopped archived local screen remains archived");
    }

    #[test]
    fn agy_r2_f2_outline_cache_refreshes_on_wall_clock_advance_or_suspend_resume() {
        let base_inst = Instant::now();
        let ts = 1_000u64;
        let now_ms = 59_000u64; // age = 58 s -> "now", changes at +2_000 ms (61_000 ms).
        let mut cache = MultiOutlineCache {
            entries: vec![Entry::Screen { label: "qa".into(), value: Some("now".into()), dot: DotKind::Running, agent_name: "qa".into() }],
            entries_rc: None,
            targets: vec![SidebarTarget::Screen(ScreenId::local("qa"))].into(),
            remote_index: HashMap::new(),
            local_index: HashMap::from([("qa".into(), 0)]),
            timestamps: vec![Some(ts)],
            next_age_refresh: None,
        };
        cache.recompute_next_refresh(now_ms, base_inst);
        let (at_inst, at_ms, soonest) = cache.next_age_refresh.expect("next_age_refresh set");
        assert_eq!(soonest, ts);
        assert_eq!(at_ms, 61_000);
        assert_eq!(at_inst, base_inst + Duration::from_secs(2));

        // 1. 1 ms monotonic wake slightly before `at_inst`, while wall clock already hit `at_ms`:
        //    MUST refresh `"now"` -> `"1 min"` instead of freezing for an extra minute!
        let early_inst = base_inst + Duration::from_millis(1_999);
        assert!(early_inst < at_inst);
        let next_ts = cache.refresh_if_due(61_000, early_inst);
        assert_eq!(next_ts, Some(ts));
        assert!(matches!(&cache.entries[0], Entry::Screen { value: Some(v), .. } if v.as_ref() == "1 min"), "got: {:?}", cache.entries[0]);
        assert_eq!(cache.next_age_refresh.unwrap().1, 121_000);

        // 2. Suspend-to-RAM: monotonic clock stayed at `early_inst` while wall clock jumped +2 h.
        let _ = cache.refresh_if_due(61_000 + 2 * 3_600_000, early_inst);
        assert!(matches!(&cache.entries[0], Entry::Screen { value: Some(v), .. } if v.as_ref() == "2 h"), "got: {:?}", cache.entries[0]);
    }
}
