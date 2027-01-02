//! olo-notifications: the session's notification service. Apps'
//! notifications (org.freedesktop.Notifications: notify-send, browsers,
//! chat and mail) appear in the main display's lower right corner,
//! grouped by app under its name as on Haiku: the app's icon or picture,
//! the summary in bold, the body (bold, italics and links kept), a bar
//! for progress, its actions as buttons and, when it can be answered, a
//! reply field. An error's title starts with a stop sign, and it stays.
//! A click on a card is its default action (the app gets an
//! activation token first, so its window comes forward) or brings the
//! app's window forward; the close box dismisses it; it goes by itself
//! after a while, not while the pointer is over it, into the history.
//!
//! The history (Deskbar's bell, or `--history`) keeps what came, across a
//! restart; what is still open at its app can be acted on from there. Do
//! Not Disturb (by hand, for a while, or on a schedule) keeps everything
//! but errors off the screen and quiet. Per-app choices and Do Not
//! Disturb live in `notifications.json` (Preferences ▸ Notifications).
//! `com.olodesktop.Notifications1` and the command line (`--list`, `--invoke`,
//! `--dismiss`, `--read`, `--clear`, `--dnd`) give agents the same.
//!
//! Only the real session runs the service (a test or nested session must
//! not take the user's notifications); `--bus ADDRESS` serves a private
//! bus. On olo-kit: what it keeps (the cards on screen, the history, the
//! settings) is one model the app's looper and its two windows (the
//! banners, the History window, each a view on a looper of its own) share
//! behind a lock; whoever changes it tells the windows.

mod banners;
mod cli;
mod glance;
mod gtk;
mod history;
mod look;
mod markup;
mod pictures;
mod server;
mod sound;
mod startup;
mod store;
mod waiting;
mod web;

#[cfg(test)]
#[allow(dead_code)] // (Shared: each test uses some of it.)
#[path = "../../../crates/rex-manage/src/open/stand_in.rs"]
mod stand_in;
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
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

use olo_sync::Mutex;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use olo_kit::{Bounds, LayerKeyboard, LayerShellLayer, Menu, Painter, Pixels, WindowCx, WindowHandle, WindowOptions};
use olo_kit_base::{metrics as m, watch::Watch};
use olo_protocol::{NotificationSettings, NotificationState};
use olo_rex_manage::open as rex;
use server::{Bus, Control, In, Note, Reason};
use store::{Entry, History};

const APP_ID: &str = "olo.notifications";
/// A card's width (logical): the Deskbar's, so banners line up under
/// it at the screen's right edge, in a column that is usually free.
pub const WIDTH: f32 = m::DESKBAR_WIDTH;
/// Between groups, and from the display's edges: the right as well as
/// the bottom, so a card reads as set on the screen, not slid half off
/// it (flush right, it had one margin below, one between, none beside).
pub const GAP: f32 = 10.0;
/// At most this many at once; the rest wait their turn.
pub const SHOWN: usize = 4;
/// How long a click waits for its activation token before the action
/// goes without one.
const TOKEN_WAIT: Duration = Duration::from_millis(500);

enum Msg {
    In(In),
    Settings {
        saved: bool,
        result: std::io::Result<NotificationSettings>,
    },
    /// Deskbar moved (`follow_deskbar`): the banners leave its corner.
    Deskbar(olo_protocol::deskbar::Spot),
    Outputs(Vec<olo_protocol::OutputInfo>),
    DisplaysChanged,
    Attention(Vec<olo_protocol::notifications::Attention>),
    WaitingResult {
        id: u32,
        clicked: Box<waiting::Waiting>,
        opened: bool,
    },
    /// The person has been at a window of this app for a moment
    /// (`follow_visits`).
    Visited(String),
    /// The window in front changed: the person is in no app for sure
    /// until they've stayed in one (`Visited`).
    Left,
    /// Something may have expired (or Do Not Disturb begun or ended, or
    /// the settings or a share changed).
    Tick,
    /// An action's activation token came (or none could be made).
    Token(u64, Option<String>),
    /// Icons were found: drawn again.
    Refresh,
    /// Look for cards whose time is up (asked for then, `expire_at`).
    Expire(Instant),
    /// Waits for the screen may have gone on too long (frames no longer
    /// coming: the display asleep): those that have are given up, their
    /// askers told so (`away_late`).
    AwayLate,
}

/// How long a put-away waits for the screen to show its banners gone, at
/// most: two frames at 60 Hz are 33 ms.
const AWAY_MOST: Duration = Duration::from_millis(1000);
/// After a put-away, an app's new banners wait this long before they
/// show: whatever asked is taking a picture of the screen (Screenshot's
/// capture takes a frame or two once it's asked), and a picture saved a
/// moment before by another Screenshot would otherwise come up in it.
const HOLD: Duration = Duration::from_millis(400);
/// A stalled client can keep its connection open after a capture fails.
const CAPTURE_MOST: Duration = Duration::from_secs(10);
/// The private bus connection for each frame holds only its app's banners.
type Captures = HashMap<String, (String, Instant)>;

pub struct Card {
    pub note: Note,
    /// The local layer showing this card. None is the main display.
    output: Option<String>,
    /// A transient replacement can share an id with an older history entry.
    saved: bool,
    /// When it goes (None: when dismissed).
    pub until: Option<Instant>,
    /// The picture it was sent with.
    pub picture: Option<pictures::Source>,
    /// A reply has been begun in its field (the banners' view keeps the
    /// field): it stays while one has.
    pub replying: bool,
    /// The drag of this card's picture. A replacement starts with none.
    drag: Option<u64>,
}

impl Card {
    // A transient replacement shares the id but has no pin or snooze of its own.
    fn pin(&self, history: &History) -> Option<bool> {
        if !self.saved {
            return None;
        }
        history.newest(self.note.id).map(|e| e.pinned)
    }

    fn new(note: Note, saved: bool) -> Self {
        Self { note, output: None, saved, until: None, picture: None, replying: false, drag: None }
    }
}

/// An action chosen, waiting for the activation token to send with it.
struct Pending {
    id: u32,
    key: String,
    /// Say it closed, after the action.
    close: bool,
    since: Instant,
    /// What sent the note, and what the action does without it (its
    /// desktop entry, its name and the arguments for its program,
    /// `x-olo-runs`): gone before the action is sent, that is done.
    sender: Option<String>,
    fallback: Option<(Option<String>, String, Vec<String>)>,
    /// The generation of the note the action is on (`Note::generation`): its
    /// close is told only while that's still the note its sender has.
    generation: Option<u64>,
}

pub struct Notifications {
    next_id: Arc<std::sync::atomic::AtomicU32>,
    bus: Arc<Mutex<Option<Bus>>>,
    /// The model itself, for the windows it opens.
    me: std::sync::Weak<Mutex<Notifications>>,
    /// Something the windows show changed: they're told once whoever
    /// holds the lock is done ([`with`]).
    dirty: bool,
    /// A layer per display in use. The main one also takes unknown outputs.
    banners: HashMap<Option<String>, WindowHandle<banners::Banners>>,
    secondary: HashSet<String>,
    /// Where Deskbar is: the banners take the bottom right, or the top
    /// right while Deskbar is in the bottom right corner.
    deskbar: olo_protocol::deskbar::Spot,
    /// Waits for the screen to show the banners as they are now (two
    /// frames: `banners::Told::Shown`) under way, by tag: when each began,
    /// and the put-away's asker that waits on it, if one does. One for
    /// every card that leaves: until its going is on the screen, a
    /// put-away waits too. The surface, its last card gone, closes once
    /// none is. One timer for them all (`away_timer`, `away_late`).
    away: HashMap<u64, (Instant, usize, Option<server::Done>)>,
    next_away: u64,
    away_timer: bool,
    /// Apps whose new banners wait until then (`HOLD`, after a put-away),
    /// and the banners waiting.
    holds: HashMap<String, Instant>,
    captures: Captures,
    held: Vec<Card>,
    /// Oldest first.
    pub cards: Vec<Card>,
    /// How many cards fit on each display, up to SHOWN.
    fits: HashMap<Option<String>, usize>,
    /// The card under the pointer: it stays while it is.
    pub hovered: Option<u32>,
    /// When the cards are next looked at for one whose time is up.
    expiry: Option<Instant>,
    pending: HashMap<u64, Pending>,
    next_tag: u64,
    proxy: olo_kit::Proxy,
    pub settings: NotificationSettings,
    /// Keep local choices on screen until the last queued edit returns.
    settings_pending: usize,
    pub history: History,
    /// What apps say is waiting in them (red): not notifications.
    pub waiting: waiting::WaitingApps,
    /// Who sent each notification still open at its app (its id: the
    /// sender's unique name on the bus), to know when that app has gone
    /// ([`Notifications::sender_gone`]). An upgrade can reconnect to a
    /// sender that still owns its unique name on the same bus.
    senders: HashMap<u32, String>,
    /// The generation of each note its sender has now (`Note::generation`), for
    /// telling its close (`queue_closed`).
    gens: HashMap<u32, u64>,
    /// What has left the history (faded away, dismissed, cleared,
    /// forgotten): the History window's Archived view.
    pub archive: History,
    /// Edit ▸ Undo and Redo in the History window: entries forgotten
    /// (Clear All, Forget) put back.
    pub steps: olo_kit::undo::History<Gone>,
    /// Per-instance 128-bit random prefix for `ClearMany` batch ids so no
    /// batch id is ever issued twice across service restarts.
    batch_prefix: String,
    /// Monotonic per-instance batch counter paired with `batch_prefix`.
    next_batch_seq: u64,
    /// Bounded ring of recent `ClearMany` batches, independent of History's
    /// Undo/Redo stack so unrelated History edits never cancel Deskbar's Undo.
    clear_batches: VecDeque<ClearBatch>,
    /// `NotificationClosed` signals queued while holding the model lock and
    /// emitted only after `Mutex<Notifications>` is released ([`with`]).
    pending_closes: Vec<(u32, Option<u64>, Reason)>,
    /// The History window, and what it shows.
    history_win: Option<WindowHandle<history::HistoryWindow>>,
    pub view: history::HistoryState,
    /// `List`'s answer, shared with the bus thread.
    snapshot: Arc<Mutex<String>>,
    /// `ListArchived`'s.
    archived_snapshot: Arc<Mutex<String>>,
    /// What Deskbar was last told.
    told: Option<NotificationState>,
    /// The screen is being shared (`SharingState`).
    sharing: bool,
    /// A recording is asked for or going on this display (from its
    /// recorder's reservation, through its countdown, to its last frame):
    /// Screenshot's own banners (of a picture taken meanwhile) wait in the
    /// list, whatever Preferences says of others', so that none is in the
    /// recording.
    recording: bool,
    /// What the screen is as last read, off the UI's thread (`ScreenNow`).
    screen: SharedScreen,
    /// The app whose window the person is in (its app id), once they've
    /// stayed there a moment (`follow_visits`); None between windows.
    in_front: Option<String>,
    /// The settings file and the screen shares, watched.
    watches: Vec<Watch>,
}

/// Maximum number of recent `ClearMany` batches retained for receipt Undo.
const MAX_CLEAR_BATCHES: usize = 32;

/// One `ClearMany` batch kept by the service independently of History's Undo
/// stack so unrelated History edits never invalidate Deskbar's receipt Undo.
#[derive(Debug, Clone)]
pub struct ClearBatch {
    pub id: String,
    pub entries: Vec<(usize, store::Entry)>,
}

/// Generate a 128-bit random hex prefix once per service instance so batch ids
/// never repeat across restarts, crashes, or clock jumps.
fn generate_batch_prefix() -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: `bytes` is a valid writable buffer of 16 bytes.
    let n = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if n != bytes.len() as isize {
        static FALLBACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let seq = FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let a = (nanos as u64) ^ (u64::from(std::process::id()) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let b = ((nanos >> 64) as u64).wrapping_add(seq.wrapping_mul(0xBF58_476D_1CE4_E5B9));
        bytes[..8].copy_from_slice(&a.to_le_bytes());
        bytes[8..].copy_from_slice(&b.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// What Undo takes back in the History window (and Deskbar's receipt).
#[derive(Debug, Clone)]
pub enum Gone {
    /// Entries forgotten, each with where it was; `batch` links a ClearMany
    /// step when it is still on top of History's stack; `only_eligible` keeps
    /// Redo from clearing items pinned or snoozed since.
    Forgot { entries: Vec<(usize, store::Entry)>, batch: Option<String>, only_eligible: bool },
    /// Put back (Redo forgets them again): each by its entry key.
    Back { keys: Vec<store::EntryKey>, only_eligible: bool },
    /// Entries deleted from the archive, each with where it was.
    Deleted(Vec<(usize, store::Entry)>),
    /// Put back in the archive (Redo deletes them again).
    Undeleted(Vec<store::EntryKey>),
}

/// The local time of day, in minutes.
fn local_minute() -> u16 {
    // SAFETY: localtime_r writes into the zeroed struct we own.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour * 60 + tm.tm_min) as u16
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Notifications {
    fn load(proxy: olo_kit::Proxy) -> Self {
        let bus = Arc::new(Mutex::new(None));
        let snapshot = Arc::new(Mutex::new(String::new()));
        let (history, mut archive) = History::load_pair(Some(History::path()), Some(History::archive_path()));
        if archive.prune_archive(now_secs()) {
            archive.save();
        }
        History::sweep_pictures(&[&history, &archive]);
        // (Past the archive's too: an id names one notification, there or here.)
        let first = history.entries.iter().chain(archive.entries.iter()).map(|e| e.id).max().unwrap_or(0).wrapping_add(1).max(1);
        let archived_snapshot = Arc::new(Mutex::new(serde_json::json!({ "archived": &*archive.entries }).to_string()));
        let next_id = Arc::new(std::sync::atomic::AtomicU32::new(first));
        Self {
            next_id,
            bus,
            me: Default::default(),
            dirty: false,
            banners: HashMap::new(),
            secondary: HashSet::new(),
            away: HashMap::new(),
            next_away: 0,
            away_timer: false,
            holds: HashMap::new(),
            captures: Captures::new(),
            held: Vec::new(),
            cards: Vec::new(),
            fits: HashMap::from([(None, SHOWN)]),
            hovered: None,
            expiry: None,
            pending: HashMap::new(),
            next_tag: 0,
            proxy,
            settings: NotificationSettings::default(),
            settings_pending: 0,
            deskbar: Default::default(),
            history,
            waiting: waiting::WaitingApps::load(Some(waiting::WaitingApps::path())),
            senders: HashMap::new(),
            gens: HashMap::new(),
            archive,
            history_win: None,
            view: history::HistoryState::default(),
            snapshot,
            archived_snapshot,
            told: None,
            sharing: false,
            recording: false,
            screen: Default::default(),
            in_front: None,
            watches: Vec::new(),
            steps: Default::default(),
            batch_prefix: generate_batch_prefix(),
            next_batch_seq: 0,
            clear_batches: VecDeque::new(),
            pending_closes: Vec::new(),
        }
    }

    fn upgrade_state(&self) -> Option<String> {
        let history = self.history_win.as_ref().is_some_and(|w| w.is_open());
        let mut state = if history { serde_json::json!({ "history": true, "search": self.view.search, "folded": self.view.folded, "selected": self.view.selected }) } else { serde_json::json!({}) };
        // Keep only identities. The note and its actions already live in
        // history. A transient replacement must not revive its predecessor.
        let notes: HashMap<_, _> = self.history.entries.iter().filter(|e| e.live && e.uid != 0).filter_map(|e| Some((e.id, (e.uid, self.senders.get(&e.id)?.clone())))).collect();
        if !notes.is_empty()
            && let Some(bus) = self.bus.lock().unwrap().as_ref()
        {
            state["owners"] = serde_json::json!(server::Handoff { bus: bus.connection().server_guid().to_owned(), notes, next: self.next_id.load(std::sync::atomic::Ordering::Relaxed) });
        }
        (history || state.get("owners").is_some()).then(|| state.to_string())
    }

    fn handoff(&self, state: Option<&serde_json::Value>) -> server::Handoff {
        let mut saved: server::Handoff = state.and_then(|s| s.get("owners")).and_then(|s| serde_json::from_value(s.clone()).ok()).unwrap_or_default();
        saved.notes.retain(|id, (uid, _)| *uid != 0 && self.history.newest(*id).is_some_and(|e| e.uid == *uid));
        saved
    }

    fn reconnect(&mut self, claims: Vec<server::Claim>) {
        for server::Claim { id, uid, sender, generation } in claims {
            let Some(e) = self.history.newest_mut(id).filter(|e| e.uid == uid) else { continue };
            e.live = true;
            if let Some(card) = self.cards.iter_mut().chain(&mut self.held).find(|c| c.saved && c.note.id == id) {
                card.note.sender = Some(sender.clone());
                card.note.generation = generation;
                card.note.actions = e.actions_now();
            }
            self.senders.insert(id, sender);
            self.gens.insert(id, generation);
        }
        self.publish(false);
        self.changed();
    }

    fn bus(&self, f: impl FnOnce(&Bus)) {
        if let Some(b) = self.bus.lock().unwrap().as_ref() {
            f(b);
        }
    }

    /// Queue a `NotificationClosed` signal to be emitted after releasing the
    /// model lock ([`with`]) on the bus signal worker.
    pub fn queue_closed(&mut self, id: u32, reason: Reason) {
        // (Told it's closed, its app no longer has it open: what sent it
        // isn't followed for it now. Kept, a note cleared from the list
        // and put back by Undo was taken to be open at an app that had
        // let it go, and its first click went to nobody.)
        self.senders.remove(&id);
        // (The generation of it that closes: a close queued here for one
        // its sender has sent again since reaches nobody, `Bus::closed`.)
        let generation = self.gens.remove(&id);
        self.pending_closes.push((id, generation, reason));
    }

    /// How long a banner stays (set to Never, 0 seconds, errors still
    /// show, for a while).
    fn banner_time(&self) -> Duration {
        let seconds = if self.settings.seconds == 0 { 10 } else { self.settings.seconds.clamp(2, 60) };
        Duration::from_secs(seconds as u64)
    }

    pub fn quiet(&self) -> bool {
        self.settings.quiet(now_secs(), local_minute()) || self.sharing_quiet()
    }

    /// Quiet because the screen is shared: errors wait too.
    fn sharing_quiet(&self) -> bool {
        self.settings.while_sharing && self.sharing
    }

    fn refresh_sharing(&mut self, was_quiet: bool) {
        let screen = self.screen.lock().unwrap().clone();
        let reserved = screen.reserved && !self.recording;
        self.recording = screen.reserved;
        self.sharing = screen.shared || screen.recording;
        let quiet = !was_quiet && self.sharing_quiet();
        if reserved || quiet {
            // Hide Screenshot banners as soon as the recorder reserves the display.
            let ids: Vec<_> = self.cards.iter().filter(|c| (quiet && !c.note.own) || waits_out_recording(reserved, c.note.desktop_entry.as_deref())).map(|c| c.note.id).collect();
            self.expire_banners(&ids);
        }
    }

    /// Show the archive in the History window (View ▸ Archived), or the
    /// history again.
    pub fn show_archived(&mut self, on: bool) {
        if self.view.archived != on {
            self.view.archived = on;
            self.view.selected = None;
            self.view.held.clear();
            self.changed();
        }
    }

    /// Delete from the archive, for good but for Undo: those at `at`
    /// (None: all of it, Empty Archive).
    pub fn delete_archived(&mut self, at: Option<Vec<usize>>) {
        let gone = self.archive.take_out(|i, _| at.as_ref().is_some_and(|at| !at.contains(&i)));
        if gone.is_empty() {
            return;
        }
        if gone.iter().any(|(_, e)| Some(e.uid) == self.view.selected) {
            self.view.selected = None;
        }
        self.steps.done(if at.is_some() { "Delete" } else { "Delete All" }, Gone::Deleted(gone));
        self.archive.save();
        self.archived_changed();
        self.changed();
    }

    /// One of the Cleared list (at `at`) put back in the list, read, as
    /// it was but for its app (closed there by now): where its time
    /// puts it.
    pub fn put_back(&mut self, at: usize) {
        let gone = self.archive.take_out(|i, _| i != at);
        if gone.is_empty() {
            return;
        }
        for (_, mut e) in gone {
            (e.archived, e.why, e.unread, e.live, e.shown) = (0, None, false, false, false);
            // (Read now: it has its time in the list again before it's tidied away.)
            e.read_at = now_secs();
            if self.view.selected == Some(e.uid) {
                self.view.selected = None;
            }
            let entries = self.history.entries_mut();
            let pos = entries.iter().position(|x| x.time > e.time).unwrap_or(entries.len());
            entries.insert(pos, e);
        }
        // Crash-safe order: put back in history FIRST, shorten cleared archive SECOND.
        store::History::save_pair(&self.history, &self.archive, None);
        self.archived_changed();
        self.publish(false);
        self.changed();
    }

    /// What the History window lists: the history, or the archive
    /// (its Archived view).
    pub fn listed(&self) -> &History {
        if self.view.archived { &self.archive } else { &self.history }
    }

    /// These have left the history, each for its reason: into the
    /// archive (the Cleared list), and kept.
    pub fn to_archive_each(&mut self, gone: Vec<(Entry, store::Why)>) {
        if self.archive.archive(gone, now_secs()) {
            self.archive.save();
            self.archived_changed();
        }
    }

    /// These have left the history for `why`: into the archive.
    pub fn to_archive(&mut self, gone: Vec<Entry>, why: store::Why) {
        if self.archive.archive(gone.into_iter().map(|e| (e, why)), now_secs()) {
            self.archive.save();
            self.archived_changed();
        }
    }

    /// The archive changed: `ListArchived`'s answer with it.
    fn archived_changed(&mut self) {
        *self.archived_snapshot.lock().unwrap() = serde_json::json!({ "archived": &*self.archive.entries }).to_string();
    }

    /// Tell `List`, Deskbar and the disk what changed.
    fn publish(&mut self, history_changed: bool) {
        // (What left by itself, pushed out by newer ones or faded away.)
        let left = self.history.take_left();
        if !left.is_empty() {
            if self.archive.archive(left, now_secs()) {
                self.archived_changed();
            }
            // Archive first, then history, so no crash loses overflowed/tidied entries.
            store::History::save_pair(&self.archive, &self.history, None);
        } else if history_changed {
            self.history.save();
        }
        let quiet = self.quiet();
        let state = NotificationState {
            unread: self.history.unread(),
            quiet,
            apps: self.history.unread_apps(),
            // (What waits in apps first, red; then what's unread, blue.)
            cards: self
                .waiting
                .cards(|w| named_icons(None, Some(&w.app), &w.name))
                .into_iter()
                .chain(self.history.inbox(|e| named_icons(e.icon.as_deref(), e.desktop_entry.as_deref(), &e.app), self.settings.fade.then_some(self.settings.fade_minutes)))
                .collect(),
            fade_minutes: self.settings.fade.then_some(self.settings.fade_minutes),
            badge: self.settings.badge,
        };
        if self.told.as_ref() != Some(&state) {
            olo_kit::store::save_bytes(NotificationState::path(), serde_json::to_vec(&state).unwrap_or_default());
            self.told = Some(state.clone());
        }
        // Each with how faded it is.
        let now = now_secs();
        let notes: Vec<serde_json::Value> = self
            .history
            .entries
            .iter()
            .map(|e| {
                let mut v = serde_json::to_value(e).unwrap_or_default();
                // (How strongly its row shows: an unread one whole, a read
                // one fading by the time since it was read.)
                let strength = if e.pinned || e.unread { 1.0 } else { self.settings.strength(now.saturating_sub(e.since())) };
                v["strength"] = serde_json::json!((strength * 100.0).round() / 100.0);
                // (Where it stands, in a word: what a person sees as a
                // blue dot, or none. One that's cleared is in `ListArchived`.)
                v["state"] = serde_json::json!(if e.unread { "unread" } else { "read" });
                v
            })
            .collect();
        let list = serde_json::json!({
            "quiet": quiet,
            "unread": state.unread,
            "notifications": notes,
            // What apps say is waiting in them: not notifications.
            "waiting": &self.waiting.apps,
        });
        *self.snapshot.lock().unwrap() = list.to_string();
    }

    fn already_in_front(&self, note: &Note) -> bool {
        !note.urgent
            && note.via.is_none()
            && note.show.is_empty()
            && !note.look.live_target
            && self.in_front.as_deref().is_some_and(|front| store::is_app(&store::app_ids(note.desktop_entry.as_deref(), &note.app_name), front))
    }

    /// Check this both when a note arrives and when a hold ends. The
    /// session notice always offers Cancel, even in Do Not Disturb.
    fn allows_banner(&self, note: &Note, banners: bool, quiet: bool, snoozed: bool, in_front: bool) -> bool {
        note.own
            || (banners
                && ((!quiet && self.settings.seconds != 0) || (note.urgent && !self.sharing_quiet()))
                && !snoozed
                && !in_front
                && !waits_out_recording(self.recording, note.desktop_entry.as_deref()))
    }

    fn show(&mut self, mut note: Note) {
        self.refresh_sharing(self.sharing_quiet());
        note.look.live_target &= note.sender.is_some();
        match &note.sender {
            Some(s) => {
                self.senders.insert(note.id, s.clone());
                self.gens.insert(note.id, note.generation);
            }
            None => {
                self.senders.remove(&note.id);
                self.gens.remove(&note.id);
            }
        }
        // One of each (Preferences ▸ Notifications): the same again from
        // the same app takes the earlier one's place.
        if self.settings.one_of_each && !note.replaces {
            let text = markup::plain(&note.body);
            let mut earlier = self.history.replace_repeats(&note.app_name, &note.summary, &text, note.id);
            // A transient replacement can share a number with a pinned
            // or unrelated history entry. Compare its own text separately.
            earlier.retain(|id| !self.unsaved_banner(*id));
            for c in self.cards.iter().chain(&self.held).filter(|c| !c.saved) {
                let old = &c.note;
                if old.id != note.id && old.app_name == note.app_name && old.summary == note.summary && markup::plain(&old.body) == text {
                    earlier.push(old.id);
                }
            }
            for id in earlier {
                self.take(id);
                self.queue_closed(id, Reason::Expired);
            }
        }
        let app = self.settings.app_via(&note.app_name, note.via.as_deref());
        let quiet = self.quiet();
        if note.timeout == Some(server::DEFAULT_TIMEOUT) {
            note.timeout = Some(self.banner_time());
        }
        // Do Not Disturb keeps all but what's urgent off the screen and
        // quiet (not while the screen is shared); a snoozed one's news
        // waits with it.
        let snoozed = self.history.get_mut(note.id).is_some_and(|e| e.snoozed());
        let there = self.already_in_front(&note);
        let banner = self.allows_banner(&note, app.banners, quiet, snoozed, there);
        if sound::allowed(app, quiet, snoozed, note.replaces)
            && let Some(cue) = note.sound.as_ref()
        {
            sound::play(cue.clone(), note.kind);
        }
        // Even a replacement with no banner supersedes the held copy.
        self.held.retain(|c| c.note.id != note.id);
        let kept = app.history && !note.transient;
        let mut save = kept;
        if kept {
            let mut e = Entry::from_note(&note, !there);
            if there {
                e.read_at = now_secs();
            }
            e.shown = banner;
            self.history.put(e);
            if let Some(p) = &note.picture {
                self.history.keep_picture(note.id, p);
            }
        } else if let Some(e) = self.history.newest_mut(note.id) {
            // The previous entry stays in the list. Its banner and actions
            // belong to a generation the sender has already replaced.
            save = e.shown || e.live;
            e.shown = false;
            e.live = false;
        }
        if banner {
            self.add_card(Card::new(note, kept));
        } else {
            if self.cards.iter().any(|c| c.note.id == note.id) {
                self.take(note.id);
            }
            if !kept {
                self.queue_closed(note.id, Reason::Dismissed);
            }
        }
        self.publish(save);
        self.changed();
    }

    fn restore_banners(&mut self) {
        let cards = self.history.entries.iter().filter(|e| e.shown).map(|e| Card::new(e.to_note((!e.stays).then(|| self.banner_time())), true)).collect();
        self.resume_banners(cards);
    }

    /// The sender keeps a saved note open after its banner expires.
    /// Return whether the history needs writing.
    fn expire_card(&mut self, card: Card) -> bool {
        if card.saved
            && let Some(e) = self.history.newest_mut(card.note.id)
        {
            e.shown = false;
            true
        } else {
            self.queue_closed(card.note.id, Reason::Expired);
            false
        }
    }

    fn expire_banners(&mut self, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        let mut save = false;
        for &id in ids {
            if let Some(card) = self.take_card(id) {
                save |= self.expire_card(card);
            }
        }
        self.publish(save);
    }

    /// A share or recording can start during a restart or a PutAway hold.
    fn resume_banners(&mut self, cards: Vec<Card>) {
        let mut save = false;
        if cards.is_empty() {
            return;
        }
        let quiet = self.quiet();
        for card in cards {
            let note = &card.note;
            let app = self.settings.app_via(&note.app_name, note.via.as_deref());
            let snoozed = card.saved && self.history.newest(note.id).is_some_and(|e| e.snoozed());
            if self.allows_banner(note, app.banners, quiet, snoozed, self.already_in_front(note)) {
                self.add_card(card);
            } else {
                save |= self.expire_card(card);
            }
        }
        if save {
            self.history.save();
        }
    }

    fn add_card(&mut self, mut card: Card) {
        let note = &card.note;
        let on_screen = self.cards.iter().any(|c| c.note.id == note.id);
        let app = note.desktop_entry.as_deref().map(|e| e.trim_end_matches(".desktop"));
        if !on_screen && app.is_some_and(|a| held_for(a, &self.holds, &self.captures, Instant::now())) {
            self.held.push(card);
            return;
        }
        let pinned = card.pin(&self.history) == Some(true);
        card.until = note.timeout.filter(|_| !pinned).map(|t| Instant::now() + t);
        if let Some(at) = card.until {
            self.expire_at(at);
        }
        card.picture = note.picture.as_ref().map(|p| pictures::Source::Note(note.id, Arc::new(pictures::Raw::from_unmultiplied(p.width, p.height, &p.rgba))));
        put_card(&mut self.cards, card);
        self.open_banners();
        self.changed();
    }

    /// Something the windows show changed.
    pub fn changed(&mut self) {
        self.dirty = true;
    }

    /// The windows told that what they show changed (once the lock is
    /// about to be let go: [`with`]).
    fn tell(&mut self) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        for w in self.banners.values() {
            w.messenger().send(banners::Told::Changed);
        }
        if let Some(w) = &self.history_win {
            w.messenger().send(history::Told::Changed);
        }
    }

    /// Use only connectors app_server and this Wayland connection both
    /// know. A new stack leaves existing reply fields and drags alone.
    fn open_banners(&mut self) {
        let Some(shared) = self.me.upgrade() else { return };
        let names = olo_kit::display_names();
        let mut needed = HashSet::new();
        for card in &mut self.cards {
            let output = card.note.output.as_ref().filter(|name| self.secondary.contains(*name) && names.iter().flatten().any(|n| n == *name));
            if card.output.as_ref() != output {
                card.output = output.cloned();
                // The old surface may disappear before the drag ends.
                card.drag = None;
                if self.hovered == Some(card.note.id) {
                    self.hovered = None;
                }
            }
            needed.insert(card.output.clone());
        }
        for output in needed {
            if self.banners.get(&output).is_some_and(|w| w.is_open()) {
                continue;
            }
            let up = self.deskbar == olo_protocol::deskbar::Spot::BottomRight;
            let options = WindowOptions::new("Notifications", WIDTH, 1.0).layer("notifications", LayerShellLayer::Top, banners::anchor(up)).layer_options(|l| {
                l.margin = banners::margin(up);
                l.output = output.clone();
                l.keyboard = LayerKeyboard::None;
            });
            let shared = shared.clone();
            self.fits.insert(output.clone(), SHOWN);
            self.banners.insert(output.clone(), olo_kit::open_window(options.no_panel(), move |cx| banners::Banners::new(shared, cx).on_output(output)));
        }
        self.close_if_empty();
        self.changed();
    }

    /// Check again after `after` (a card's time, a snooze, a token).
    fn tick_after(&self, after: Duration) {
        later(&self.proxy, after + Duration::from_millis(20), Msg::Tick);
    }

    /// The connection `sender` (a unique name on the bus) has gone: the app
    /// quit, or started again (an upgrade re-executes Olo's apps), and
    /// knows nothing of what it sent. Those notes are no longer open at
    /// their app: a click on one shows what it's about the way a closed
    /// one's does (`x-olo-show`, else the app), instead of an action
    /// nobody hears (Ben, 2026-11-18: a click on a waiting tab's note
    /// "only took me to the last active window/tab in terminal").
    fn sender_gone(&mut self, sender: &str) {
        // An action still waiting for its token, to a program that has
        // gone meanwhile: done as it would be for one no longer open, if
        // the note says how (it was chosen; nobody would hear it now).
        let orphaned: Vec<u64> = self.pending.iter().filter(|(_, p)| p.sender.as_deref() == Some(sender)).map(|(t, _)| *t).collect();
        for tag in orphaned {
            if let Some(Pending { fallback: Some((entry, app, args)), key, .. }) = self.pending.remove(&tag) {
                act_or_raise(entry.as_deref(), &app, &key, &args);
            }
        }
        let ids: Vec<u32> = self.senders.iter().filter(|(_, s)| s.as_str() == sender).map(|(id, _)| *id).collect();
        if ids.is_empty() {
            return;
        }
        let mut kept = false;
        for id in &ids {
            self.senders.remove(id);
            if let Some(e) = self.history.get_mut(*id)
                && e.live
            {
                e.live = false;
                kept = true;
            }
        }
        // (`Note::unfinished`: a progress note, one with no close box.)
        let unfinished = |n: &Note| ids.contains(&n.id) && n.unfinished();
        let gone: Vec<u32> = self.cards.iter().map(|c| &c.note).filter(|n| unfinished(n)).map(|n| n.id).collect();
        for id in gone {
            self.take(id);
        }
        // (On screen still: `Note::no_longer_open`.)
        for c in self.cards.iter_mut().filter(|c| ids.contains(&c.note.id)) {
            c.note.no_longer_open();
            c.replying = false;
        }
        // (And those waiting out their app's hold: `left_by_sender`.)
        left_by_sender(&mut self.held, &ids);
        tracing::info!(sender, notes = ids.len(), "notifications: their sender left the bus: no longer open at their app");
        self.publish(kept);
        self.changed();
    }

    /// Open the named item, the app's window or its own tray icon.
    /// Leave the card in the Inbox if none of those worked.
    pub fn open_waiting(&mut self, id: u32) {
        let Some(w) = self.waiting.get(id).cloned() else { return };
        let conn = self.bus.lock().unwrap().as_ref().map(Bus::connection);
        let wait = w.waits.iter().find(|x| x.id == id).or(w.waits.first());
        let id = wait.map_or(w.id, |x| x.id);
        let show = match wait {
            Some(x) => Some((Some(w.app.clone()), x.waits.shows.clone())),
            None => match waiting::about(&self.history.entries, &w.app).cloned() {
                Some(e) if e.live && w.owner.as_ref().is_none_or(|o| self.senders.get(&e.id) == Some(&o.sender) && conn.as_ref().is_some_and(|c| c.server_guid() == o.bus)) => {
                    // A notification action has no reply. Visiting the app
                    // will put the card off when the window comes forward.
                    self.invoke(None, e.id, "default".into());
                    return;
                }
                Some(e) if !e.live => {
                    self.set_read(e.id, true);
                    Some((e.desktop_entry, e.show))
                }
                _ => None,
            },
        };
        let tray = self.waiting.trays.get(&w.app).cloned();
        let proxy = self.proxy.clone();
        let _ = std::thread::Builder::new().name("notes-open-waiting".into()).spawn(move || {
            let opened = show.as_ref().is_some_and(|(entry, args)| show_what(entry.as_deref(), args))
                || raise_window(&store::app_ids(Some(&w.app), &w.name))
                || match (conn, &w.owner, tray) {
                    (Some(c), Some(owner), Some(tray)) if c.server_guid() == owner.bus && owner.sender.starts_with(':') => c
                        .call_method(Some(owner.sender.as_str()), tray.path.as_str(), Some("org.kde.StatusNotifierItem"), "Activate", &tray.at)
                        .is_ok_and(|reply| reply.header().sender().is_some_and(|s| s.as_str() == owner.sender)),
                    _ => false,
                };
            proxy.send(Msg::WaitingResult { id, clicked: Box::new(w), opened });
        });
    }

    /// History may still have the previous note with this id.
    fn unsaved_banner(&self, id: u32) -> bool {
        self.cards.iter().chain(&self.held).any(|c| c.note.id == id && !c.saved)
    }

    /// A notification cleared by the person (its ×, on a banner, in the
    /// Inbox or in the list; `Dismiss` to an agent): off the screen, out
    /// of the list and into the Cleared one, and Edit ▸ Undo brings it
    /// back. × means this everywhere. A pinned one stays put, as it does
    /// through everything (its banner goes; it's read).
    pub fn clear(&mut self, id: u32) {
        // (One with no close box is its sender's to take down: its
        // buttons are the way out.)
        if self.cards.iter().any(|c| c.note.id == id && c.note.no_close) {
            return;
        }
        let saved = !self.unsaved_banner(id);
        self.remove(id, Reason::Dismissed);
        if saved {
            self.clear_entry(id);
        }
    }

    fn clear_entry(&mut self, id: u32) {
        self.set_read(id, true);
        let gone = self.history.take_out(|_, e| e.id != id || e.pinned);
        if !gone.is_empty() {
            if self.archive.archive(gone.iter().map(|(_, e)| (e.clone(), store::Why::Cleared)), now_secs()) {
                self.archived_changed();
            }
            store::History::save_pair(&self.archive, &self.history, None);
            self.steps.done("Clear", Gone::Forgot { entries: gone, batch: None, only_eligible: true });
            if self.selected_is(id) {
                self.view.selected = None;
            }
            self.publish(false);
        }
    }

    /// A dismissal or withdrawal closes the note at its app.
    /// Banner timeouts go through `expire_banners` instead.
    pub fn remove(&mut self, id: u32, reason: Reason) {
        if reason == Reason::Expired {
            self.expire_banners(&[id]);
            return;
        }
        let card = self.take_card(id);
        if card.as_ref().is_some_and(|c| !c.saved) {
            self.queue_closed(id, reason);
            self.publish(false);
            return;
        }
        let kept = self.history.newest(id).is_some();
        self.senders.remove(&id);
        if reason == Reason::Closed && self.history.newest(id).is_some_and(|e| e.live && !e.pinned) {
            let gone: Vec<Entry> = self.history.take_out(|_, e| e.id != id || !e.live).into_iter().map(|(_, e)| e).collect();
            if self.archive.archive(gone.into_iter().map(|e| (e, store::Why::Withdrawn)), now_secs()) {
                self.archived_changed();
            }
            store::History::save_pair(&self.archive, &self.history, None);
            if self.selected_is(id) {
                self.view.selected = None;
            }
            self.queue_closed(id, reason);
            self.publish(false);
            return;
        }
        if let Some(e) = self.history.newest_mut(id) {
            e.live = false;
            e.shown = false;
            if reason == Reason::Dismissed && e.unread {
                e.set_unread(false, now_secs());
            }
        }
        if card.is_some() || kept {
            self.queue_closed(id, reason);
        }
        self.publish(kept);
    }

    /// Take down a banner or cancel its hold without telling the sender.
    fn take(&mut self, id: u32) -> bool {
        self.take_card(id).is_some()
    }

    fn take_card(&mut self, id: u32) -> Option<Card> {
        let shown = self.cards.iter().position(|c| c.note.id == id);
        let card = match shown {
            Some(at) => Some(self.cards.remove(at)),
            None => self.held.iter().position(|c| c.note.id == id).map(|at| self.held.remove(at)),
        };
        if self.hovered == Some(id) {
            self.hovered = None;
        }
        if let Some(card) = &card {
            self.wake(&card.output, 0..self.fits.get(&card.output).copied().unwrap_or_default());
        }
        // (Gone from the model, it may still be on the screen until the
        // banners are drawn without it and that drawing is shown: waited
        // for, so that a put-away asked meanwhile waits too; and the
        // surface, if it was the last, closes only then, `shown`.)
        if shown.is_some() {
            self.wait_for_screen(None);
        } else if self.cards.is_empty() {
            self.close_if_empty();
        }
        self.changed();
        card
    }

    /// Wait for the screen to show the banners as they are now, then
    /// tell `done` (a put-away's asker); with no banners' surface,
    /// there's nothing to wait for. (`AWAY_MOST` at most: frames that no
    /// longer come, the display asleep, keep nobody waiting for good: one
    /// timer for all the waits, `away_late`.)
    fn wait_for_screen(&mut self, done: Option<server::Done>) {
        let windows = self.banners.values().filter(|w| w.is_open());
        let count = windows.clone().count();
        if count == 0 {
            if let Some(d) = done {
                let _ = d.send(());
            }
            return;
        }
        let tag = self.next_away;
        self.next_away += 1;
        self.away.insert(tag, (Instant::now(), count, done));
        if !self.away_timer {
            self.away_timer = true;
            later(&self.proxy, AWAY_MOST, Msg::AwayLate);
        }
        for win in windows {
            win.messenger().send(banners::Told::Shown(tag));
        }
    }

    /// The screen has shown the banners as they were when `tag`'s wait
    /// began (two frames): its asker is told; and the surface, if
    /// nothing is on it and nothing else waits, closes.
    pub fn shown(&mut self, tag: u64) {
        let Some((_, left, _)) = self.away.get_mut(&tag) else { return };
        *left -= 1;
        if *left != 0 {
            return;
        }
        if let Some((_, _, Some(done))) = self.away.remove(&tag) {
            let _ = done.send(());
        }
        self.close_if_empty();
    }

    /// The waits that have gone on `AWAY_MOST` given up on, their askers
    /// told they weren't seen (the answers dropped); the timer set again
    /// for the next of those left.
    fn away_late(&mut self) {
        self.away_timer = false;
        let (late, next) = give_up_late(&mut self.away, Instant::now());
        if late > 0 {
            tracing::info!("notifications: {late} put-away's banners weren't seen off the screen within {AWAY_MOST:?}");
        }
        if let Some(after) = next {
            self.away_timer = true;
            later(&self.proxy, after, Msg::AwayLate);
        }
        self.close_if_empty();
    }

    /// The ones waiting have their time from when they appear (a little,
    /// if theirs ran out while they waited).
    pub fn wake(&mut self, output: &Option<String>, cards: std::ops::Range<usize>) {
        let now = Instant::now();
        let mut next = None;
        for c in self.cards.iter_mut().filter(|c| &c.output == output).take(cards.end).skip(cards.start) {
            if let (Some(t), Some(until)) = (c.note.timeout, c.until)
                && until < now + Duration::from_secs(1)
            {
                c.until = Some(now + t.min(Duration::from_secs(3)).max(Duration::from_secs(1)));
            }
            next = next.into_iter().chain(c.until).min();
        }
        if let Some(at) = next {
            self.expire_at(at);
        }
    }

    fn on_screen(&self) -> impl Iterator<Item = &Card> {
        self.fits.iter().flat_map(|(output, count)| self.cards.iter().filter(move |c| &c.output == output).take(*count))
    }

    /// A card stays up while the pointer is over it, while it has a
    /// draft reply or while its picture is being dragged.
    fn held(&self, c: &Card) -> bool {
        Some(c.note.id) == self.hovered || c.replying || c.drag.is_some()
    }

    /// Cards whose time is up go (not one being used).
    fn expire(&mut self) {
        let now = Instant::now();
        let gone: Vec<u32> = self.on_screen().filter(|c| c.until.is_some_and(|u| u <= now) && !self.held(c)).map(|c| c.note.id).collect();
        self.expire_banners(&gone);
        // The next to go, checked for then. (Not one being used: its time
        // past, it was looked for again every 20 ms while the pointer
        // rested on it.)
        let next = self.on_screen().filter(|c| !self.held(c)).filter_map(|c| c.until).min();
        if let Some(next) = next {
            self.expire_at(next);
        }
    }

    /// A reply typed in note `id`'s card changed: emptied, the card has
    /// its time again (a moment, as when the pointer leaves it).
    pub fn typed(&mut self, id: u32, empty: bool) {
        let Some(card) = self.cards.iter_mut().find(|c| c.note.id == id && c.note.reply.is_some()) else { return };
        card.replying = !empty;
        if empty && card.until.is_some_and(|u| u < Instant::now() + Duration::from_secs(2)) {
            let at = Instant::now() + Duration::from_secs(2);
            card.until = Some(at);
            self.expire_at(at);
        }
    }

    /// Look for cards whose time is up at `at` (one timer for them all:
    /// a later one waits for the earlier, which asks again).
    fn expire_at(&mut self, at: Instant) {
        if self.expiry.is_some_and(|e| e <= at && e > Instant::now()) {
            return;
        }
        self.expiry = Some(at);
        later(&self.proxy, at.saturating_duration_since(Instant::now()) + Duration::from_millis(20), Msg::Expire(at));
    }

    /// The pointer went over a card (or off them): one under it stays,
    /// and goes a moment after it leaves.
    pub fn hover(&mut self, id: Option<u32>) {
        if self.hovered == id {
            return;
        }
        if let Some(left) = self.hovered {
            self.a_moment_more(left);
        }
        self.hovered = id;
        self.changed();
    }

    /// Card `id`, let go of, has a moment yet before it goes (if its time
    /// is nearly up).
    fn a_moment_more(&mut self, id: u32) {
        if let Some(card) = self.cards.iter_mut().find(|c| c.note.id == id)
            && card.until.is_some_and(|u| u < Instant::now() + Duration::from_secs(2))
        {
            let at = Instant::now() + Duration::from_secs(2);
            card.until = Some(at);
            self.expire_at(at);
        }
    }

    /// Hold the card only while its own picture is being dragged.
    pub fn begin_drag(&mut self, id: u32, generation: u64) -> Option<u64> {
        let card = self.cards.iter_mut().find(|c| c.note.id == id && c.note.generation == generation)?;
        let tag = self.next_tag;
        self.next_tag += 1;
        card.drag = Some(tag);
        self.changed();
        Some(tag)
    }

    pub fn finish_drag(&mut self, id: u32, tag: u64, dropped: bool) {
        let Some(card) = self.cards.iter_mut().find(|c| c.note.id == id && c.drag == Some(tag)) else { return };
        card.drag = None;
        self.hovered = None;
        if dropped {
            self.dropped(id);
        } else {
            self.a_moment_more(id);
            self.changed();
        }
    }

    /// Card `id`'s picture was dropped somewhere as its file: it has
    /// been used, so it's read, and its card leaves the screen, saying
    /// nothing to its app (still open there: its actions run from the
    /// list).
    pub fn dropped(&mut self, id: u32) {
        self.hovered = None;
        if self.unsaved_banner(id) {
            self.remove(id, Reason::Dismissed);
        } else {
            self.history.set_read(id, true);
            self.seen(&[id]);
        }
    }

    /// Whether note `id` is open at its app: what it sent is still on
    /// the bus, and it hasn't closed it. Its entry says, where it has one
    /// (put back by Undo after it was closed, it isn't, whatever sent
    /// it); one that isn't kept, while what sent it is followed.
    fn open_at_app(&self, id: u32) -> bool {
        let gtk = || self.bus.lock().unwrap().as_ref().is_some_and(|b| b.has_gtk(id));
        let entry = if self.unsaved_banner(id) { None } else { self.history.newest(id) };
        open_at(entry.map(|e| e.live), self.senders.contains_key(&id), gtk)
    }

    /// What note `id`'s action `key` runs of its own, whatever its app
    /// (`x-olo-runs`, never a click's `x-olo-show`): its desktop entry and
    /// name, and the arguments for its program.
    fn runs_own(&self, id: u32, key: &str) -> Option<(Option<String>, String, Vec<String>)> {
        if key == "default" {
            return None;
        }
        let action = self.runs_of(id, key)?;
        // A running reminder service handles its own Show button.
        if key == "show" && matches!(own_program(action.0.as_deref()), Some("olo-calendar" | "olo-todo")) && self.open_at_app(id) {
            return None;
        }
        Some(action)
    }

    /// What note `id`'s action `key` does now that it isn't open at its
    /// app (`x-olo-runs`; a click, `x-olo-show`): its desktop entry and
    /// name, and the arguments for its program.
    fn runs_of(&self, id: u32, key: &str) -> Option<(Option<String>, String, Vec<String>)> {
        // (Checked again here, where it's run from, against its key and its
        // note's file and receipt: a note or an entry from an older build
        // never runs what its key doesn't say, an Open never a Delete.)
        let checked = |entry: &Option<String>, look: &olo_protocol::NoteLook, args: &[String]| relaunch_for(entry.as_deref(), key, args, look.file.as_deref(), look.file_id);
        if let Some(c) = self.cards.iter().find(|c| c.note.id == id) {
            return c.note.runs_for(key).filter(|a| checked(&c.note.desktop_entry, &c.note.look, a)).map(|a| (c.note.desktop_entry.clone(), c.note.app_name.clone(), a.to_vec()));
        }
        let e = self.history.newest(id)?;
        e.runs_for(key).filter(|a| checked(&e.desktop_entry, &e.look, a)).map(|a| (e.desktop_entry.clone(), e.app.clone(), a.to_vec()))
    }

    /// The banners of the app whose desktop entry is `app` off the
    /// screen, as if their time had run out (`PutAway`: whatever is
    /// about to take a picture of the screen asks it, so that its own
    /// banner isn't in it, as Screenshot's of the picture before would
    /// be); `done` once the screen no longer shows them: the banners
    /// drawn again without them, and that drawing on the screen (its
    /// surface, if they were the last, closed only after; closed at once,
    /// it went as its looper and then the display came to it, and a
    /// picture taken at once had the banner in it, one in eight). One
    /// that asks while another's wait is under way, or as one of its
    /// banners has just gone, waits for the screen too: it may still show
    /// it. Each kept in the list as one whose time ran out, and the list
    /// saved once for all of them.
    fn put_away(&mut self, app: &str, sender: Option<String>, done: server::Done) {
        let app = app.trim_end_matches(".desktop");
        let of_app = |e: Option<&str>| e.is_some_and(|e| e.trim_end_matches(".desktop") == app);
        // (Those waiting already go as if shown and put away. One with no
        // close box stays, held or shown: only its sender takes it down,
        // and the session's notice holds the act's Cancel.)
        let ids: Vec<_> = self.cards.iter().chain(&self.held).filter(|c| of_app(c.note.desktop_entry.as_deref()) && !c.note.no_close).map(|c| c.note.id).collect();
        self.expire_banners(&ids);
        let immediate = ids.is_empty() && self.away.is_empty();
        let now = Instant::now();
        if let Some(sender) = sender {
            self.captures.insert(sender, (app.to_owned(), now + CAPTURE_MOST));
        } else {
            // Older clients cannot tell us when they have their frame.
            // Allow for the screen wait before their capture interval.
            let until = now + HOLD + if immediate { Duration::ZERO } else { AWAY_MOST };
            let at = self.holds.entry(app.to_owned()).or_insert(until);
            *at = (*at).max(until);
        }
        if immediate {
            let _ = done.send(());
            return;
        }
        self.wait_for_screen(Some(done));
    }

    /// Banners held after a put-away (`HOLD`) whose time has come, shown;
    /// holds that are over, let go of.
    fn release_held(&mut self, now: Instant) {
        let ready = release(&mut self.holds, &mut self.captures, &mut self.held, now);
        self.resume_banners(ready);
    }

    /// The banners' surface closed if nothing is on it and nothing waits
    /// for the screen to show it as it is (`shown`).
    pub fn close_if_empty(&mut self) {
        if self.away.is_empty() {
            self.banners.retain(|output, w| {
                if self.cards.iter().any(|c| &c.output == output) {
                    return true;
                }
                w.close();
                self.fits.remove(output);
                false
            });
        }
    }

    /// Run action `key` of notification `id` (`from`: the window clicked
    /// in, which makes the activation token): the app gets the token
    /// first, so it may bring its window forward. The card goes at once;
    /// the app hears it closed after the action.
    pub fn invoke(&mut self, from: Option<&WindowCx>, id: u32, key: String) {
        let saved = !self.unsaved_banner(id);
        let resident = self.cards.iter().any(|c| c.note.id == id && c.note.resident);
        match dispatch(self.open_at_app(id), self.runs_own(id, &key).is_some()) {
            // An action that runs something of its own (`x-olo-runs`: a
            // saved screenshot's Copy and Delete) is done that way, chosen
            // now, its app open or not: sent to the app, a program about to
            // end (a recording's, as its note goes out) left it unheard. Its
            // note's life goes on as an action's would: read; and, but for
            // a resident one, closed at its app (told so) and off the screen.
            Dispatch::RunHere => {
                // (With its key, as a note no longer open is run: what the
                // centre does itself for one action is never done for another.)
                if let Some((entry, app, args)) = self.runs_own(id, &key) {
                    act_or_raise(entry.as_deref(), &app, &key, &args);
                }
                let live = self.open_at_app(id);
                if saved && let Some(e) = self.history.newest_mut(id) {
                    if e.unread {
                        e.set_unread(false, now_secs());
                    }
                    if !resident {
                        e.live = false;
                        e.shown = false;
                    }
                }
                if !resident {
                    if live {
                        self.queue_closed(id, Reason::Dismissed);
                    }
                    self.take(id);
                }
                self.publish(saved);
                self.changed();
                return;
            }
            // No longer open at its app (it quit, or either of them started
            // again since): what shows it (`x-olo-show`), else its app,
            // never an action sent to nobody. Read, and off the screen.
            Dispatch::Gone => {
                match self.runs_of(id, &key) {
                    Some((entry, app, args)) => act_or_raise(entry.as_deref(), &app, &key, &args),
                    None if key == "default" => {
                        let whose = self.cards.iter().find(|c| c.note.id == id).map(|c| (c.note.desktop_entry.clone(), c.note.app_name.clone()));
                        if let Some((entry, app)) = whose.or_else(|| self.history.newest(id).map(|e| (e.desktop_entry.clone(), e.app.clone()))) {
                            raise_app(entry.as_deref(), &app);
                        }
                    }
                    None => {}
                }
                if saved && let Some(e) = self.history.newest_mut(id) {
                    if e.unread {
                        e.set_unread(false, now_secs());
                    }
                    e.shown = false;
                }
                self.take(id);
                self.publish(saved);
                self.changed();
                return;
            }
            // Open at its app: to the app, as the spec has it, its click
            // too (`x-olo-show` is for after: Rex, Calendar, To-Do and
            // Terminal raise their window with the token, and let go of the
            // note as they're told it closed), below.
            Dispatch::ToApp => {}
        }
        // What sent it, and what the action does if that has gone by the
        // time it's sent (a recording's program ends as its note goes
        // out): the action is sent then the way of one no longer open.
        let sender = self.senders.get(&id).cloned();
        let generation = self.gens.get(&id).copied();
        let fallback = self.runs_of(id, &key);
        if !resident {
            // (Closed at its app once the action has gone: it hears so.)
            self.senders.remove(&id);
            self.gens.remove(&id);
        }
        let pending = Pending { id, key, close: !resident, since: Instant::now(), sender, fallback, generation };
        match from {
            Some(window) => {
                let tag = self.next_tag;
                self.next_tag += 1;
                self.pending.insert(tag, pending);
                let proxy = self.proxy.clone();
                window.activation_token(move |token| proxy.send(Msg::Token(tag, token)));
                self.tick_after(TOKEN_WAIT);
            }
            None => self.send(pending, None),
        }
        if saved && let Some(e) = self.history.newest_mut(id) {
            if e.unread {
                e.set_unread(false, now_secs());
            }
            if !resident {
                e.live = false;
                e.shown = false;
            }
        }
        if !resident {
            self.take(id);
        }
        self.publish(saved);
        self.changed();
    }

    /// The reply typed into note `id`'s card: sent, and the card goes.
    pub fn reply(&mut self, id: u32, text: &str) {
        if !self.cards.iter().any(|c| c.note.id == id && c.note.reply.is_some()) {
            return;
        }
        self.bus(|b| b.replied(id, text));
        self.remove(id, Reason::Dismissed);
    }

    /// Token (when there is one), action, then closed, in the spec's order.
    fn send(&self, p: Pending, token: Option<&str>) {
        self.bus(|b| {
            if let Some(t) = token {
                b.activation_token(p.id, t);
            }
            b.action(p.id, &p.key);
            if p.close {
                b.closed(p.id, p.generation, Reason::Dismissed);
            }
        });
    }

    /// Actions whose token never came go without one.
    fn flush_pending(&mut self) {
        let late: Vec<u64> = self.pending.iter().filter(|(_, p)| p.since.elapsed() >= TOKEN_WAIT).map(|(t, _)| *t).collect();
        for tag in late {
            if let Some(p) = self.pending.remove(&tag) {
                self.send(p, None);
            }
        }
    }

    /// The History window, opened (or brought forward).
    pub fn open_history(&mut self) {
        let Some(shared) = self.me.upgrade() else { return };
        let options = WindowOptions::new("Notifications", 400.0, 560.0).min_size(360.0, 240.0).keep_size("history");
        olo_kit::open_or_raise(&mut self.history_win, options, move |cx| history::HistoryWindow::new(shared, cx));
    }

    /// The History window closed: what was read while it was open moves.
    pub fn history_closed(&mut self) {
        self.history_win = None;
        self.set_selected(None);
        self.view.held.clear();
        self.changed();
    }

    pub fn close_history(&mut self) {
        if let Some(w) = self.history_win.take() {
            self.history_closed();
            w.close();
        }
    }

    /// Mark notification `id` read (or unread again).
    pub fn set_read(&mut self, id: u32, read: bool) {
        if self.history.set_read(id, read) {
            self.publish(true);
            self.changed();
        }
    }

    /// These were read by going to what they are about: their cards
    /// leave the screen (saying nothing to their apps: they are still
    /// open there), and everyone showing counts hears.
    fn seen(&mut self, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        for &id in ids {
            // (Open at its app or not: a dropped screenshot's, its
            // program gone, leaves the screen as well.)
            if !self.unsaved_banner(id)
                && self.take(id)
                && let Some(e) = self.history.newest_mut(id)
            {
                e.shown = false;
            }
        }
        self.publish(true);
        self.changed();
    }

    /// The person is looking at a page of `host` in a browser: that
    /// site's notifications are read.
    pub fn visited_site(&mut self, host: &str) {
        let read = self.history.visited_site(host);
        self.seen(&read);
    }

    pub fn mark_all_read(&mut self) {
        if self.history.mark_read() {
            self.publish(true);
        }
        self.changed();
    }

    /// Forget what has faded away; tell the apps of those still open.
    fn fade_out(&mut self) {
        let Some(live) = self.history.fade_out(&self.settings, now_secs()) else { return };
        for id in live {
            self.queue_closed(id, Reason::Expired);
        }
        self.publish(true);
        self.changed();
    }

    /// Do Not Disturb on for `minutes` (0: until turned off), or off.
    pub fn set_quiet(&mut self, on: bool, minutes: u32) {
        self.refresh_sharing(self.sharing_quiet());
        let until = (on && minutes > 0).then(|| now_secs() + minutes as u64 * 60);
        self.save_settings(move |s| {
            s.dnd = on;
            s.dnd_until = until;
        });
        if let Some(until) = self.settings.dnd_until {
            self.tick_after(Duration::from_secs(until.saturating_sub(now_secs())));
        }
        self.publish(false);
        self.changed();
    }

    fn save_settings(&mut self, change: impl Fn(&mut NotificationSettings) + Send + 'static) {
        change(&mut self.settings);
        self.settings_pending += 1;
        let proxy = self.proxy.clone();
        olo_kit_base::notify::settings::edit(change, move |result| {
            let result = result.or_else(|_| NotificationSettings::try_load());
            proxy.send(Msg::Settings { saved: true, result });
        });
    }

    fn control(&mut self, c: Control) {
        match c {
            // What waits in an app (a card of the Inbox's): opening it
            // goes to the app; Later (the card's clock, `Snooze`, or
            // `Dismiss` from an agent) puts it off until more waits.
            Control::Invoke(id, _) if self.waiting.get(id).is_some() => self.open_waiting(id),
            Control::Dismiss(id) | Control::Snooze(id, _) if self.waiting.get(id).is_some() => {
                if self.waiting.later(id) {
                    self.publish(false);
                }
            }
            Control::Invoke(id, key) => {
                // From a program, not a click (Deskbar's Inbox, the command
                // line, an agent): no token to hand on. One in the history
                // as a click on it there (open at its app or not), by its
                // id, whichever list the window last showed (by its place
                // in that list it opened another's, 2026-11-18); one only
                // on screen, its action; one in the Cleared list, what
                // it's about, else its app.
                if let Some(e) = self.history.newest(id).cloned() {
                    self.open_note(None, e, Some(key));
                } else if self.cards.iter().any(|c| c.note.id == id) {
                    self.invoke(None, id, key);
                } else if let Some(e) = self.archive.newest(id) {
                    act_or_raise(e.desktop_entry.as_deref(), &e.app, "default", &e.show);
                }
            }
            Control::Dismiss(id) if self.unsaved_banner(id) && self.history.newest(id).is_some() => self.clear_entry(id),
            Control::Dismiss(id) => self.clear(id),
            Control::ClearHistory => self.clear_history(),
            Control::ShowHistory => self.open_history(),
            Control::DoNotDisturb(on, minutes) => self.set_quiet(on, minutes),
            Control::SetRead(id, read) => self.set_read(id, read),
            Control::MarkAllRead => self.mark_all_read(),
            Control::Pin(id, on) => self.set_pinned(id, on),
            Control::Snooze(id, minutes) => self.snooze(id, now_secs() + minutes as u64 * 60),
            Control::VisitedSite(host) => return self.visited_site(&host),
        }
        self.changed();
    }

    /// Pin a note (it stays put: no fading, no going with Clear All, and
    /// on screen until closed), or unpin it.
    pub fn set_pinned(&mut self, id: u32, on: bool) {
        if let Some(e) = self.history.newest(id) {
            self.pin_entry(store::EntryKey::of(e), on);
        }
    }

    fn pin_entry(&mut self, key: store::EntryKey, on: bool) {
        let Some(at) = self.history.entries.iter().position(|e| key.matches(e)) else { return };
        self.history.entries_mut()[at].pinned = on;
        let mut again = None;
        if self.history.newest(key.id).is_some_and(|e| key.matches(e))
            && let Some(c) = self.cards.iter_mut().find(|c| c.note.id == key.id && c.saved)
        {
            c.until = if on { None } else { c.note.timeout.map(|t| Instant::now() + t) };
            again = c.until;
        }
        if let Some(at) = again {
            self.expire_at(at);
        }
        self.publish(true);
        self.changed();
    }

    /// Put a note away until `until` (seconds since the epoch): out of
    /// sight (off the screen too) and not counted, then back as new
    /// (`wake_snoozed`).
    pub fn snooze(&mut self, id: u32, until: u64) {
        if let Some(e) = self.history.newest(id) {
            self.snooze_entry(store::EntryKey::of(e), until);
        }
    }

    fn snooze_entry(&mut self, key: store::EntryKey, until: u64) {
        let Some(at) = self.history.entries.iter().position(|e| key.matches(e)) else { return };
        let e = &mut self.history.entries_mut()[at];
        e.snoozed_until = Some(until);
        e.shown = false;
        self.view.held.remove(&key);
        if !self.unsaved_banner(key.id) && self.history.newest(key.id).is_some_and(|e| key.matches(e)) {
            self.take(key.id);
        }
        if self.selected_entry().is_some_and(|e| key.matches(e)) {
            self.view.selected = None;
        }
        self.tick_after(Duration::from_secs(until.saturating_sub(now_secs())));
        self.publish(true);
        self.changed();
    }

    /// `note_menu`'s command for the note `id`.
    pub fn note_command(&mut self, id: u32, command: &str) {
        if let Some(e) = self.history.newest(id) {
            self.entry_command(store::EntryKey::of(e), command);
        }
    }

    fn entry_command(&mut self, key: store::EntryKey, command: &str) {
        if command == "pin" {
            if let Some(e) = self.history.entries.iter().find(|e| key.matches(e)) {
                self.pin_entry(key, !e.pinned);
            }
        } else if let Some((minutes, _)) = command.strip_prefix("snooze:").and_then(|i| i.parse::<usize>().ok()).and_then(|i| SNOOZES.get(i)) {
            self.snooze_entry(key, minutes.map_or_else(tomorrow_morning, |m| now_secs() + m as u64 * 60));
        }
    }

    /// Snoozed notes whose time has come: back as new, unread and (unless
    /// banners are off or it is quiet) on screen again.
    fn wake_snoozed(&mut self) {
        let now = now_secs();
        let due: Vec<_> = self.history.entries.iter().filter(|e| e.snoozed_until.is_some_and(|t| t <= now)).map(store::EntryKey::of).collect();
        if due.is_empty() {
            return;
        }
        self.refresh_sharing(self.sharing_quiet());
        let quiet = self.quiet();
        let (never, time) = (self.settings.seconds == 0, self.banner_time());
        for key in due {
            let replaced = self.unsaved_banner(key.id) || self.history.newest(key.id).is_some_and(|e| !key.matches(e));
            let Some(at) = self.history.entries.iter().position(|e| key.matches(e)) else { continue };
            let e = &mut self.history.entries_mut()[at];
            e.snoozed_until = None;
            e.set_unread(true, now);
            e.time = now;
            let banner = !replaced && self.settings.app_via(&e.app, e.via.as_deref()).banners && !quiet && !never && !waits_out_recording(self.recording, e.desktop_entry.as_deref());
            e.shown = banner;
            let note = e.to_note(Some(time));
            if banner {
                self.add_card(Card::new(note, true));
            }
        }
        self.publish(true);
        self.changed();
    }

    /// Forget the history (but what is pinned or snoozed); what is still
    /// open at its app closes.
    pub fn clear_history(&mut self) {
        let kept = |e: &Entry| e.shown || e.pinned || e.snoozed();
        let live: Vec<u32> = self.history.entries.iter().filter(|e| e.live && !kept(e)).map(|e| e.id).collect();
        for id in live {
            self.queue_closed(id, Reason::Dismissed);
        }
        let gone = self.history.take_out(|_, e| kept(e));
        if !gone.is_empty() {
            if self.archive.archive(gone.iter().map(|(_, e)| (e.clone(), store::Why::Cleared)), now_secs()) {
                self.archived_changed();
            }
            store::History::save_pair(&self.archive, &self.history, None);
            self.steps.done("Clear All", Gone::Forgot { entries: gone, batch: None, only_eligible: true });
        }
        self.publish(false);
        self.changed();
    }

    /// Clear matching `(id, instance)` targets in one batch and one Undo step
    /// (Deskbar's Clear All with `unread_only = true`, and
    /// `olo-notifications --clear ID1 ID2…` with `unread_only = false`). Never
    /// touches pinned notifications (their banner and unread state stay),
    /// snoozed notifications, or waiting cards (`self.waiting`). Saves archive
    /// strictly before history, queues close signals to be emitted outside the
    /// model lock, and returns `(cleared_ids, batch_id, persisted)`.
    pub fn clear_many(&mut self, targets: &[(u32, u64)], unread_only: bool) -> (Vec<u32>, String, Option<futures_channel::oneshot::Receiver<()>>) {
        let Some((cleared, batch, live_ids, archive_changed)) =
            clear_many_entries(&mut self.history, &mut self.archive, &mut self.steps, &mut self.clear_batches, &self.batch_prefix, &mut self.next_batch_seq, targets, unread_only, now_secs())
        else {
            return (Vec::new(), String::new(), None);
        };
        for &id in &cleared {
            if !self.unsaved_banner(id) {
                self.senders.remove(&id);
                if self.take(id) || live_ids.contains(&id) {
                    self.queue_closed(id, Reason::Dismissed);
                }
            }
            if self.selected_is(id) {
                self.view.selected = None;
            }
        }
        if archive_changed {
            self.archived_changed();
        }
        // Crash-safe order: write cleared archive FIRST, then shortened history SECOND.
        let (tx, rx) = futures_channel::oneshot::channel();
        store::History::save_pair(&self.archive, &self.history, Some(tx));
        self.publish(false);
        self.changed();
        (cleared, batch, Some(rx))
    }

    /// Undo the ClearMany batch identified by `batch`: restores exactly those
    /// entries of that batch that are still in the cleared archive and not
    /// already back in history (independent of History's Undo stack). Writes
    /// history strictly before shortening the archive, returning `(restored_ids,
    /// persisted)`.
    pub fn undo_clear(&mut self, batch: &str) -> (Vec<u32>, Option<futures_channel::oneshot::Receiver<()>>) {
        let (restored, archive_changed) = undo_clear_batch(&mut self.history, &mut self.archive, &mut self.steps, &mut self.clear_batches, batch);
        if restored.is_empty() {
            return (Vec::new(), None);
        }
        if archive_changed {
            self.archived_changed();
        }
        // Crash-safe order: put back in history FIRST, shorten cleared archive SECOND.
        let (tx, rx) = futures_channel::oneshot::channel();
        store::History::save_pair(&self.history, &self.archive, Some(tx));
        self.publish(false);
        self.changed();
        (restored, Some(rx))
    }

    /// Edit ▸ Undo (`redo` false) or Redo in the History window: entries
    /// forgotten put back (closed at their apps by now), or forgotten again.
    pub fn undo_redo(&mut self, redo: bool) {
        use olo_kit::undo::Purpose;
        let Some(step) = (if redo { self.steps.take_redo() } else { self.steps.take_undo() }) else { return };
        let purpose = if redo { Purpose::Redo } else { Purpose::Undo };
        let order = apply_undo_step(&mut self.history, &mut self.archive, &mut self.steps, step, purpose, now_secs());
        match order {
            SaveOrder::HistoryThenArchive => {
                store::History::save_pair(&self.history, &self.archive, None);
                self.archived_changed();
            }
            SaveOrder::ArchiveThenHistory => {
                store::History::save_pair(&self.archive, &self.history, None);
                self.archived_changed();
            }
            SaveOrder::ArchiveOnly => {
                self.archive.save();
                self.archived_changed();
            }
            SaveOrder::None => {}
        }
        self.publish(false);
        self.changed();
    }

    /// Time passed, or something it depends on changed.
    fn tick(&mut self) {
        self.flush_pending();
        // Do Not Disturb may have begun or ended (a share or a recording
        // too): known before anything comes up.
        self.refresh_sharing(self.sharing_quiet());
        // (Banners held after a put-away, their hold over: on the screen.)
        self.release_held(Instant::now());
        self.wake_snoozed();
        self.fade_out();
        self.publish(false);
        self.expire();
        // The history fades on, its times say so.
        self.changed();
    }

    fn message(&mut self, msg: Msg) {
        match msg {
            Msg::WaitingResult { id, clicked, opened } => {
                // A slow app can answer after its count or sender changed.
                if opened
                    && self.waiting.get(id).is_some_and(|now| match clicked.waits.iter().find(|x| x.id == id) {
                        Some(item) => now.waits.contains(item),
                        None => now == clicked.as_ref(),
                    })
                    && self.waiting.later(id)
                {
                    self.publish(false);
                    self.changed();
                }
            }
            Msg::Attention(badges) => {
                // (An app's name: Olo's own by its program, another's by its desktop entry.)
                let name = |id: &str| olo_xdg::apps::OUR_APPS.iter().find(|(bin, ..)| *bin == id).map_or_else(|| gtk::app_name(id), |(_, name, _)| (*name).to_owned());
                if self.waiting.update(&badges, now_secs(), name, || self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    self.publish(false);
                    self.changed();
                }
            }
            Msg::Left => self.in_front = None,
            Msg::Deskbar(spot) => {
                if spot != self.deskbar {
                    self.deskbar = spot;
                    for w in self.banners.values() {
                        w.messenger().send(banners::Told::Corner(spot == olo_protocol::deskbar::Spot::BottomRight));
                    }
                }
            }
            Msg::Outputs(outputs) => {
                self.secondary = outputs.into_iter().filter(|o| o.in_desktop() && !o.main).map(|o| o.name).collect();
                self.open_banners();
            }
            Msg::DisplaysChanged => self.open_banners(),
            Msg::Visited(app_id) => {
                self.in_front = Some(app_id.clone());
                let read = self.history.visited_app(&app_id);
                // (And what waits in it has been seen, as much as there is.)
                if self.waiting.visited_app(&app_id) && read.is_empty() {
                    self.publish(false);
                    self.changed();
                }
                self.seen(&read);
            }
            Msg::In(In::Reconnected(claims)) => self.reconnect(claims),
            Msg::In(In::Show(note)) => self.show(*note),
            Msg::In(In::Close(id)) => self.remove(id, Reason::Closed),
            Msg::In(In::PutAway(app, sender, done)) => self.put_away(&app, sender, done),
            Msg::In(In::BeforeSharing(done)) => {
                self.refresh_sharing(self.sharing_quiet());
                // The bus worker checked the producer's published state.
                // A request alone cannot switch on quiet for other apps.
                if !self.settings.while_sharing || (self.sharing && self.away.is_empty()) {
                    let _ = done.send(());
                } else if self.sharing {
                    self.wait_for_screen(Some(done));
                }
            }
            Msg::In(In::Cue(app, cue)) => {
                self.refresh_sharing(self.sharing_quiet());
                if sound::allowed(self.settings.app(&app), self.quiet(), false, false) {
                    sound::play(cue, server::Kind::Information);
                }
                return;
            }
            Msg::In(In::SenderGone(sender)) => {
                self.sender_gone(&sender);
                if self.captures.remove(&sender).is_some() {
                    self.refresh_sharing(self.sharing_quiet());
                    self.release_held(Instant::now());
                }
            }
            Msg::In(In::Control(c, done)) => {
                self.control(c);
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            Msg::In(In::ClearMany { targets, unread_only, reply }) => {
                let out = self.clear_many(&targets, unread_only);
                let _ = reply.send(out);
            }
            Msg::In(In::UndoClear { batch, reply }) => {
                let out = self.undo_clear(&batch);
                let _ = reply.send(out);
            }
            Msg::Settings { saved, result } => {
                if saved {
                    self.settings_pending -= 1;
                }
                if self.settings_pending == 0 {
                    match result {
                        Ok(settings) if settings != self.settings => {
                            // Quiet can be enabled while a share is in progress.
                            let was_quiet = self.sharing_quiet();
                            self.settings = settings;
                            self.refresh_sharing(was_quiet);
                            self.tick();
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("cannot read notification settings: {e}"),
                    }
                }
            }
            Msg::Tick => self.tick(),
            Msg::Token(tag, token) => {
                if let Some(p) = self.pending.remove(&tag) {
                    self.send(p, token.as_deref());
                }
            }
            Msg::AwayLate => self.away_late(),
            // (What each note's mark is drawn from is in its key: `icons_made`.)
            Msg::Refresh => {
                ICONS_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // (The inbox's cards name their icons: told again with them.)
                self.publish(false);
            }
            Msg::Expire(at) => {
                if self.expiry == Some(at) {
                    self.expiry = None;
                }
                self.expire();
            }
        }
        self.changed();
    }
}

/// The model, as the app's looper and the windows hold it.
pub type Shared = Arc<Mutex<Notifications>>;

/// Does `f` with the model, tells the windows if what they show changed, and
/// emits any queued `NotificationClosed` signals strictly AFTER releasing the
/// model lock (so a backpressured bus never blocks banners or History).
pub fn with<R>(shared: &Shared, f: impl FnOnce(&mut Notifications) -> R) -> R {
    let (out, bus, closes) = {
        let mut n = shared.lock().unwrap();
        let out = f(&mut n);
        n.tell();
        let closes = std::mem::take(&mut n.pending_closes);
        let bus = (!closes.is_empty()).then(|| n.bus.clone());
        (out, bus, closes)
    };
    if let Some(bus) = bus
        && let Some(b) = bus.lock().unwrap().as_ref()
    {
        for (id, generation, reason) in closes {
            b.closed(id, generation, reason);
        }
    }
    out
}

/// Sends the app's looper `msg` after `after` (a sleeping thread: nothing
/// runs till then).
fn later(proxy: &olo_kit::Proxy, after: Duration, msg: Msg) {
    let proxy = proxy.clone();
    let _ = std::thread::Builder::new().name("notifications-timer".into()).stack_size(64 * 1024).spawn(move || {
        std::thread::sleep(after);
        proxy.send(msg);
    });
}

/// How many times icons have been found since the program began: in the
/// key of whatever draws a note's mark, so it's drawn again when its
/// app's icon comes.
static ICONS_MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn icons_made() -> u64 {
    ICONS_MADE.load(std::sync::atomic::Ordering::Relaxed)
}

/// The program a notification's own app is, if it's one of Olo's: by its
/// desktop entry ("olo-terminal", "olo-terminal.desktop"). Preferences is
/// one too, though the menus' list of apps doesn't have it (Remote
/// Desktop's notices and Keyboard's layout notice).
pub fn own_program(desktop_entry: Option<&str>) -> Option<&'static str> {
    let entry = desktop_entry?.trim_end_matches(".desktop");
    olo_xdg::apps::OUR_APPS.iter().map(|(bin, ..)| *bin).chain(["olo-preferences"]).find(|bin| *bin == entry)
}

/// The Rex client a notification is from: `olo-rex`, or the Rex app that
/// ships with OTalk. No other OTalk app is started for a note, nor a
/// preview of that one or its copy in another profile.
fn rex_client(desktop_entry: Option<&str>) -> Option<rex::Client> {
    rex::entry_client(desktop_entry?)
}

/// What each of Olo's apps may be started again with for a notification
/// (`x-olo-show`, `x-olo-runs`, a waiting thing's `shows`): the option it
/// shows, or does, a note's thing with, and how many words follow it.
/// Nothing else, and none of those words another option: anyone on the
/// bus may say a note is Terminal's or Screenshot's, and what a click on
/// it starts is what that app does for a note, never another of its
/// modes (a recording, a command run).
const RELAUNCHES: &[(&str, &str, usize)] = &[
    ("olo-calendar", "--show", 2),
    ("olo-todo", "--show", 1),
    ("olo-mail", "--show", 1),
    ("olo-terminal", "--show-shell", 1),
    // `--show updates`: what OS Updates' check in the background found.
    ("olo-updates", "--show", 1),
    // OTalk's Rex client is opened with these as well, and no others.
    ("olo-rex", "--focus-block", 3),
    ("olo-rex", "--session", 2),
    ("olo-rex", "--focus-host", 1),
    // `--saved ACTION PATH RECEIPT` (Screenshot makes sure of the file).
    ("olo-screenshot", "--saved", 3),
    ("olo-styled-edit", olo_protocol::notifications::SHOW_SAVED, 0),
    // Viewer's Save All, as StyledEdit's: `--show-saved=RECEIPT`.
    ("olo-viewer", olo_protocol::notifications::SHOW_SAVED, 0),
    // Remote Desktop's notices (a session while the person was away,
    // failed sign-ins): its panel, and no other.
    ("olo-preferences", "remote-desktop", 0),
    // Keyboard, on Typing: the notice about the computer's own layout.
    ("olo-preferences", "keyboard", 0),
];

/// Whether `program` shows a Save All receipt for a note
/// (`--show-saved=RECEIPT`), and does nothing else for one: StyledEdit
/// and Viewer, each of which reveals only files it wrote.
fn shows_saved(program: Option<&str>) -> bool {
    matches!(program, Some("olo-styled-edit" | "olo-viewer"))
}

/// Whether `args` are what action `key` (`default`: a click) of a note
/// from `desktop_entry`, about `file` (known as `file_id` as it came), may
/// start its program with ([`relaunch_allowed`]), and for Screenshot,
/// what that very action does to that very file: `--saved VERB PATH
/// RECEIPT`, the verb its action's own (a click opens; Copy copies;
/// Delete deletes), the path the note's file, the receipt what that file
/// was as it came. A note that says it's Screenshot's can't have its Open
/// run a Delete, nor any action act on another file than the one it
/// shows.
pub fn relaunch_for(desktop_entry: Option<&str>, key: &str, args: &[String], file: Option<&str>, file_id: Option<olo_protocol::notifications::FileId>) -> bool {
    if reveals(desktop_entry, key, args).is_some() {
        return true;
    }
    if !relaunch_allowed(desktop_entry, args) {
        return false;
    }
    if shows_saved(own_program(desktop_entry)) {
        return matches!(key, "default" | "show");
    }
    if own_program(desktop_entry) == Some("olo-doctor") {
        return matches!(key, "default" | "open");
    }
    if own_program(desktop_entry) != Some("olo-screenshot") {
        return true;
    }
    let verb = match key {
        "default" => "open",
        "copy" | "show" | "delete" | "edit" => key,
        _ => return false,
    };
    let (Some(file), Some(id)) = (file, file_id) else { return false };
    args[1] == verb && args[2] == file && olo_protocol::notifications::FileId::parse(&args[3]) == Some(id)
}

/// The file that a Browser download notice's Show in Tracker action
/// names (`x-olo-runs`: `--reveal` and the file's whole path), which
/// Notifications shows in Tracker itself ([`act_what`]). No program of
/// Browser's is started with the path, because an older Browser would
/// open it as a page. This holds for that app and that action alone, so
/// a click never does it and no other app's note can. The path has to be
/// written out whole: absolute, with no `.` or `..`, no doubled or
/// closing `/` and no NUL. Tracker is then asked for the file the notice
/// names and never for another.
pub fn reveals<'a>(desktop_entry: Option<&str>, key: &str, args: &'a [String]) -> Option<&'a std::path::Path> {
    use olo_protocol::notifications::{REVEAL, REVEAL_ACTION};
    use std::path::{Component, Path, PathBuf};
    let [option, path] = args else { return None };
    if own_program(desktop_entry) != Some("olo-browser") || key != REVEAL_ACTION || option != REVEAL || path.contains('\0') {
        return None;
    }
    let path = Path::new(path);
    let whole = path.is_absolute()
        && path.file_name().is_some()
        && path.components().all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str();
    whole.then_some(path)
}

/// Shows `path` in Tracker from a thread of its own. A Tracker that is
/// already running can take seconds to answer, and the windows' thread
/// does not wait for it.
fn reveal(path: std::path::PathBuf) {
    let started = std::thread::Builder::new().name("notifications-reveal".into()).spawn(move || {
        if let Err(e) = olo_kit::tracker::open(&path) {
            tracing::warn!("notifications: can't show a download in Tracker: {e}");
        }
    });
    if let Err(e) = started {
        tracing::warn!("notifications: can't show a download in Tracker: {e}");
    }
}

/// What Screenshot's action `key` is called, whatever a note calls it
/// (`relaunch_for` binds each to its own verb).
pub fn screenshot_label(key: &str) -> Option<&'static str> {
    Some(match key {
        "default" => "Open",
        "copy" => "Copy",
        "show" => "Show in Tracker",
        "delete" => "Delete",
        "edit" => "Edit",
        _ => return None,
    })
}

/// Whether `args` are what `desktop_entry`'s program is started again
/// with for a note ([`RELAUNCHES`]).
pub fn relaunch_allowed(desktop_entry: Option<&str>, args: &[String]) -> bool {
    let Some((first, rest)) = args.split_first() else { return false };
    let Some(program) = own_program(desktop_entry).or_else(|| rex_client(desktop_entry).map(|_| "olo-rex")) else { return false };
    let value = |word: &str| !word.is_empty() && !word.starts_with('-') && !word.contains('\0');
    // Deskbar can reopen the Network finding. A notification cannot
    // request a repair, a reconnect or any other Doctor command.
    if program == "olo-doctor" {
        return first == "--network" && matches!(rest, [id] if olo_protocol::doctor::network_id(id));
    }
    // An older reminder carries only the UID. A list-qualified one can
    // open that same view in a named list, with no other option.
    if let ("olo-todo", "--show", [uid, option, list]) = (program, first.as_str(), rest) {
        return option == "--list" && value(uid) && value(list) && !list.starts_with('.') && !list.contains('/');
    }
    RELAUNCHES.iter().any(|&(app, option, words)| {
        if app != program || rest.len() != words {
            return false;
        }
        if shows_saved(Some(app)) {
            return olo_protocol::notifications::saved_receipt(args).is_some();
        }
        first == option && rest.iter().all(|w| value(w))
    })
}

/// Keep the action the user chose, even if another note takes its
/// number while the worker finds and starts the program.
fn act_or_raise(entry: Option<&str>, app: &str, key: &str, args: &[String]) {
    let ids = store::app_ids(entry, app);
    let (entry, key, args) = (entry.map(str::to_owned), key.to_owned(), args.to_vec());
    olo_kit::app_kit::pool::run(move || {
        if !act_what(entry.as_deref(), &key, &args) {
            raise_window(&ids);
        }
    })
    .detach();
}

/// Shows what a notification is about (`x-olo-show`): its app's own
/// program started with those arguments, which hands them to the copy
/// that runs. Only for Olo's own programs (anything else could have the
/// centre run what it liked), only arguments (never a shell's words),
/// and only those it takes for a note ([`relaunch_allowed`]). False if it
/// didn't say how, or isn't ours.
pub fn show_what(desktop_entry: Option<&str>, show: &[String]) -> bool {
    // (A click opens, whatever a note, an old History's entry or a waiting
    // thing says: Screenshot's is `--saved open` alone, never its Delete.)
    if own_program(desktop_entry) == Some("olo-screenshot") && show.get(1).is_some_and(|verb| verb != "open") {
        tracing::warn!("notifications: not starting {desktop_entry:?} with {show:?} for a click: a click opens");
        return false;
    }
    run_what(desktop_entry, show)
}

/// Action `key`'s `args` started: a click's as a click (`show_what`), any
/// other's as an action (`run_what`). A Browser download notice's Show
/// in Tracker is done here instead ([`reveals`]).
pub fn act_what(desktop_entry: Option<&str>, key: &str, args: &[String]) -> bool {
    if let Some(path) = reveals(desktop_entry, key, args) {
        reveal(path.to_owned());
        return true;
    }
    if shows_saved(own_program(desktop_entry)) && !matches!(key, "default" | "show") {
        return false;
    }
    if key == "default" { show_what(desktop_entry, args) } else { run_what(desktop_entry, args) }
}

/// What an action runs of its own (`x-olo-runs`, checked against its key,
/// its note's file and receipt as it's found, `runs_of`): `desktop_entry`'s
/// own program started with `args`, if they're what it's started with for
/// a note. On a worker: a Rex client is given a moment to take them. If
/// none does, an alert says why.
pub fn run_what(desktop_entry: Option<&str>, show: &[String]) -> bool {
    if !show.is_empty() && !relaunch_allowed(desktop_entry, show) {
        tracing::warn!("notifications: not starting {desktop_entry:?} with {show:?}: not what it's started with for a note");
        return false;
    }
    // The client that runs now, whichever one sent the note. Only one of
    // them runs at a time, and both know a host by the same key.
    if let Some((client, place)) = rex_client(desktop_entry).zip(rex::Request::from_args(show)) {
        let opened = rex::open(&place);
        if let Err(e) = &opened {
            tracing::warn!("notifications: can't show what a note of {client:?} is about in Rex ({show:?}): {e}");
            olo_kit::widgets::open_app_alert("Olo Rex Client", "warning", olo_kit::words::tr(e.message()), &["OK"], |_| {});
        }
        return opened.is_ok();
    }
    let Some(program) = own_program(desktop_entry).filter(|_| !show.is_empty()) else { return false };
    #[cfg(test)]
    if let Some(started) = tests::STARTED.get() {
        let (finish, wait) = std::sync::mpsc::channel();
        started.send((program, show.to_vec(), finish)).unwrap();
        return wait.recv_timeout(Duration::from_secs(5)).is_ok();
    }
    let program = olo_xdg::find_program(program).map_or_else(|| program.into(), std::path::PathBuf::into_os_string);
    let argv: Vec<std::ffi::OsString> = std::iter::once(program).chain(show.iter().map(Into::into)).collect();
    match olo_xdg::open::spawn(&argv) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("notifications: can't show what a note is about ({argv:?}): {e}");
            false
        }
    }
}

/// The waits for the screen (`Notifications::away`) that have gone on
/// `AWAY_MOST` at `now`, given up on (their askers' answers dropped: told
/// they weren't seen): how many askers there were, and when the next of
/// those left is due (one timer for them all).
fn give_up_late<T>(away: &mut HashMap<u64, (Instant, usize, Option<T>)>, now: Instant) -> (usize, Option<Duration>) {
    let mut askers = 0;
    away.retain(|_, (at, _, done)| {
        let late = now.duration_since(*at) >= AWAY_MOST;
        askers += usize::from(late && done.is_some());
        !late
    });
    (askers, away.values().map(|(at, _, _)| AWAY_MOST.saturating_sub(now.duration_since(*at))).min())
}

/// How an action chosen on a note is done (`Notifications::invoke`).
#[derive(Debug, PartialEq, Eq)]
enum Dispatch {
    /// What it runs of its own (`x-olo-runs`), started by the centre.
    RunHere,
    /// To its app, open there: the activation token, the action, its close.
    ToApp,
    /// Its app has gone: what shows it (`x-olo-show`), else its app.
    Gone,
}

fn dispatch(open_at_app: bool, runs_own: bool) -> Dispatch {
    if runs_own {
        Dispatch::RunHere
    } else if open_at_app {
        Dispatch::ToApp
    } else {
        Dispatch::Gone
    }
}

/// Whether a note is open at its app: as its entry says, where it has
/// one; else while what sent it is followed, or it's a GTK app's note
/// still live (GLib's interface reaches the app by its id: no connection
/// to follow; with no History kept, its buttons did nothing).
fn open_at(entry_live: Option<bool>, followed: bool, gtk_live: impl FnOnce() -> bool) -> bool {
    match entry_live {
        Some(live) => live,
        None => followed || gtk_live(),
    }
}

/// `card` put in the list: in place of its note's card, what was typed
/// there kept and the picture made again; Olo's own (the session's notice
/// with its Cancel) ahead of every card but its own kind, as the banners
/// show only the first that fit, and four notes with no close box kept it
/// off the screen. A card that becomes Olo's own in place moves there.
fn put_card(cards: &mut Vec<Card>, card: Card) {
    let Some(at) = cards.iter().position(|c| c.note.id == card.note.id) else {
        let at = if card.note.own { cards.iter().take_while(|c| c.note.own).count() } else { cards.len() };
        return cards.insert(at, card);
    };
    let old = &mut cards[at];
    let moves = card.note.own && !old.note.own;
    let replying = old.replying && card.note.reply.is_some();
    *old = Card { replying, ..card };
    if moves {
        let card = cards.remove(at);
        let to = cards.iter().take_while(|c| c.note.own).count();
        cards.insert(to, card);
    }
}

/// Whether a banner of `desktop_entry`'s waits in the list while the
/// screen is recorded (`recording`: from the recorder's asking on):
/// Screenshot's alone, whatever Preferences says of others' (a picture
/// taken meanwhile would be in the recording).
fn waits_out_recording(recording: bool, desktop_entry: Option<&str>) -> bool {
    recording && own_program(desktop_entry) == Some("olo-screenshot")
}

/// The notes waiting out their app's hold (`release`) whose sender has
/// left the bus (`ids`: its notes). One that goes with its sender
/// (`Note::unfinished`) goes now: it would come up after the hold with
/// nobody to take it down. The rest come up no longer open at their app
/// (`Note::no_longer_open`).
fn left_by_sender(held: &mut Vec<Card>, ids: &[u32]) {
    held.retain(|c| !(ids.contains(&c.note.id) && c.note.unfinished()));
    for card in held.iter_mut().filter(|c| ids.contains(&c.note.id)) {
        card.note.no_longer_open();
    }
}

fn held_for(app: &str, holds: &HashMap<String, Instant>, captures: &Captures, now: Instant) -> bool {
    holds.get(app).is_some_and(|until| *until > now) || captures.values().any(|(name, until)| name == app && *until > now)
}

/// Return the cards whose PutAway holds and capture waits have ended.
fn release(holds: &mut HashMap<String, Instant>, captures: &mut Captures, held: &mut Vec<Card>, now: Instant) -> Vec<Card> {
    holds.retain(|_, until| *until > now);
    captures.retain(|_, (_, until)| *until > now);
    let (still, ready) = std::mem::take(held).into_iter().partition(|c| c.note.desktop_entry.as_deref().is_some_and(|e| held_for(e.trim_end_matches(".desktop"), holds, captures, now)));
    *held = still;
    ready
}

/// Whether the screen is shared, and whether a recording is going on
/// this display, or asked for (its recorder's status there from its
/// countdown on). Read off the UI's thread, by the bus's as a note comes
/// and by a watcher's as one of the files changes, and kept for the UI
/// (`SharedScreen`): files read on it held banners, History and PutAway
/// up while a disk was slow.
#[derive(Clone, Default)]
pub struct ScreenNow {
    pub shared: bool,
    pub recording: bool,
    pub reserved: bool,
    exits: Option<Arc<SenderExits>>,
}

impl ScreenNow {
    /// The screen counts as shared while the portal shares any of it,
    /// while anything is shown live on an AirPlay receiver or a Chromecast
    /// (Show on TV): a display shown on a room's TV has the banners in it,
    /// and while a talk is given from it (Viewer's Present), whose slides
    /// are on a projector. As with the portal's shares, a window shown
    /// alone counts too. A film played on a receiver doesn't.
    pub fn read(mut self) -> ScreenNow {
        let mut active = Vec::new();
        let mut alive = |pid| {
            let live = self.exits.as_ref().is_none_or(|exits| exits.follow(pid));
            if live {
                active.push(pid);
            }
            live
        };
        // A failed read doesn't end a countdown or a recording. Keep the
        // last answer for each while still picking up changes to shares.
        if let Ok(going) = olo_protocol::recording::try_going() {
            let going = going.filter(|g| alive(g.pid));
            self.recording = going.as_ref().is_some_and(|g| g.recording);
            self.reserved = going.is_some();
        }
        let portal = olo_protocol::sharing::SharingState::load();
        self.shared = !portal.shares.is_empty() && alive(portal.pid);
        for play in olo_protocol::airplay::all().into_iter().filter(|p| p.shares_desktop()) {
            self.shared |= alive(play.pid);
        }
        self.shared |= olo_protocol::presenting::now().is_some_and(|talk| alive(talk.pid));
        if let Some(exits) = &self.exits {
            exits.owners.lock().unwrap().retain(|pid, _| active.contains(pid));
        }
        self
    }
}

/// A killed sender leaves its status file behind. Wake the existing
/// minute thread at exit so even a snooze due this minute can show.
struct SenderExits {
    queue: OwnedFd,
    owners: Mutex<HashMap<u32, OwnedFd>>,
}

impl SenderExits {
    fn new() -> Option<Self> {
        // SAFETY: take ownership of the new epoll descriptor on success.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        (fd >= 0).then(|| Self { queue: unsafe { OwnedFd::from_raw_fd(fd) }, owners: Default::default() })
    }

    fn follow(&self, pid: u32) -> bool {
        let mut owners = self.owners.lock().unwrap();
        let fd = match owners.entry(pid) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                // SAFETY: pidfd_open takes a PID and flags and returns a fresh descriptor.
                let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as i32, 0) } as i32;
                if raw < 0 {
                    // Retain the minute check if this kernel has no pidfds.
                    return std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
                }
                let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                let mut event = libc::epoll_event { events: (libc::EPOLLIN | libc::EPOLLONESHOT) as u32, u64: 0 };
                // SAFETY: both descriptors are open and event lives through the call.
                if unsafe { libc::epoll_ctl(self.queue.as_raw_fd(), libc::EPOLL_CTL_ADD, raw, &mut event) } < 0 {
                    return true;
                }
                entry.insert(fd)
            }
        };
        // A zombie still has its /proc entry but has stopped sharing.
        let mut event = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one initialized, writable pollfd, no wait.
        unsafe { libc::poll(&mut event, 1, 0) <= 0 }
    }
}

pub type SharedScreen = Arc<Mutex<ScreenNow>>;

struct ScreenWatch {
    watch: Option<Watch>,
    paths: [std::path::PathBuf; 4],
    proxy: olo_kit::Proxy,
    current: SharedScreen,
    refresh: Arc<dyn Fn() + Send + Sync>,
    warned: bool,
}

impl ScreenWatch {
    // Hand off the watch only after the minute thread has started.
    // If the system refuses the thread, the looper keeps it until retry.
    fn start(self, spawn: impl FnOnce(std::sync::mpsc::Receiver<Self>) -> std::io::Result<()>, retry: impl FnOnce(Self)) {
        let (send, receive) = std::sync::mpsc::channel();
        match spawn(receive) {
            Ok(()) => {
                let _ = send.send(self);
            }
            Err(error) => {
                tracing::warn!("notifications: cannot start the minute thread, retrying in five seconds: {error}");
                retry(self);
            }
        }
    }

    fn covered(&self) -> bool {
        self.watch.as_ref().is_some_and(|w| self.paths.iter().all(|p| w.covers(p)))
    }

    fn install(&mut self) {
        let refresh = self.refresh.clone();
        let proxy = self.proxy.clone();
        self.watch = olo_kit_base::watch::watch(self.paths.clone(), move |_| {
            refresh();
            proxy.send(Msg::Tick);
        });
        let incomplete = !self.covered();
        if incomplete && !self.warned {
            tracing::warn!("notifications: cannot watch all screen sharing and recording files, checking again each minute");
        }
        self.warned = incomplete;
    }

    // Run on the minute thread. Install before reading so a change during
    // the read reaches us as soon as the watch works again.
    fn minute(&mut self) {
        let missed = !self.covered();
        if missed {
            self.install();
        }
        // A sender can exit without removing its file. Recheck active
        // shares and recordings before this tick releases due banners.
        let now = self.current.lock().unwrap().clone();
        if missed || now.shared || now.reserved {
            (self.refresh)();
        }
        self.proxy.send(Msg::Tick);
    }

    fn wait_until(&self, until: Instant) {
        let exits = self.current.lock().unwrap().exits.clone();
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            let Some(exits) = &exits else { return std::thread::sleep(left) };
            let mut event = libc::epoll_event { events: 0, u64: 0 };
            let ms = (left.as_millis() + 1).min(i32::MAX as u128) as i32;
            // SAFETY: the queue is live and there is space for one event.
            match unsafe { libc::epoll_wait(exits.queue.as_raw_fd(), &mut event, 1, ms) } {
                0 => return,
                -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
                -1 => return std::thread::sleep(until.saturating_duration_since(Instant::now())),
                _ => {
                    (self.refresh)();
                    self.proxy.send(Msg::Tick);
                }
            }
        }
    }
}

fn start_minutes(screen: ScreenWatch, looper: &mut olo_kit::app_kit::Looper) {
    screen.start(
        |receive| {
            std::thread::Builder::new()
                .name("notifications-minute".into())
                .spawn(move || {
                    let Ok(mut screen) = receive.recv() else { return };
                    loop {
                        screen.wait_until(Instant::now() + to_next_minute());
                        screen.minute();
                    }
                })
                .map(drop)
        },
        |screen| {
            looper.after(Duration::from_secs(5), move |looper| start_minutes(screen, looper));
        },
    );
}

/// The watcher and the bus read and publish in order. The UI only takes the
/// snapshot lock, so it never waits for either thread to read the files.
fn watch_screen(screen: SharedScreen, proxy: olo_kit::Proxy, read: impl FnMut(ScreenNow) -> ScreenNow + Send + 'static) -> ScreenWatch {
    screen.lock().unwrap().exits = SenderExits::new().map(Arc::new);
    let reader = Mutex::new(read);
    let current = screen.clone();
    let refresh = Arc::new(move || {
        let mut read = reader.lock().unwrap();
        let previous = screen.lock().unwrap().clone();
        let now = read(previous);
        *screen.lock().unwrap() = now;
    });
    let display = olo_protocol::recording::this_display();
    let paths = [olo_protocol::sharing::SharingState::path(), olo_protocol::recording::path_for(&display), olo_protocol::airplay::dir(), olo_protocol::presenting::path_for(&display)];
    let mut screen = ScreenWatch { watch: None, paths, proxy, current, refresh, warned: false };
    screen.install();
    (screen.refresh)();
    screen
}

/// How long a window is in front before the person is taken to have
/// gone to it: passing over it on the way to another (the window
/// switcher, a pointer crossing it where focus follows the pointer)
/// reads nothing.
const VISIT_DWELL: Duration = Duration::from_millis(900);

/// Tell the UI of each window the person goes to (`Msg::Visited`, its
/// app): from app_server's focus events, one a change of focus, asleep
/// between them. A notification is read by going to what it is about,
/// however one gets there.
fn follow_visits(proxy: olo_kit::Proxy) {
    use olo_protocol::{Client, Event, EventKind};
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let outputs = proxy.clone();
    let _ = std::thread::Builder::new().name("notes-focus".into()).spawn(move || {
        loop {
            if let Ok(client) = Client::connect()
                && let Ok(events) = client.into_events_of(&[EventKind::Focus, EventKind::Outputs])
            {
                // Subscribe before the snapshot so a display unplugged
                // during startup cannot leave a banner on a vanished layer.
                if let Ok(mut current) = Client::connect() {
                    if let Ok(olo_protocol::Reply::Outputs { outputs: seen }) = current.request(&olo_protocol::Request::Outputs) {
                        outputs.send(Msg::Outputs(seen));
                    }
                    if let Ok(olo_protocol::Reply::Windows { windows }) = current.request(&olo_protocol::Request::ListWindows)
                        && tx.send(windows.iter().find(|w| w.focused).map(|w| w.app_id.clone())).is_err()
                    {
                        return;
                    }
                }
                for e in events {
                    let Ok(e) = e else { break };
                    if let Event::OutputsChanged { outputs: seen } = e {
                        outputs.send(Msg::Outputs(seen));
                    } else if let Event::WindowsChanged { windows } = e
                        && tx.send(windows.iter().find(|w| w.focused).map(|w| w.app_id.clone())).is_err()
                    {
                        return;
                    }
                }
            }
            // app_server restarting: again shortly.
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    let _ = std::thread::Builder::new().name("notes-visits".into()).spawn(move || {
        while let Ok(mut at) = rx.recv() {
            // (Out of where they were, as of now.)
            proxy.send(Msg::Left);
            // Still there after a moment: gone to. (Another window in
            // front meanwhile starts the moment again, for that one.)
            loop {
                match rx.recv_timeout(VISIT_DWELL) {
                    Ok(next) => at = next,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            if let Some(app_id) = at.filter(|a| !a.is_empty()) {
                proxy.send(Msg::Visited(app_id));
            }
        }
    });
}

/// Where Deskbar is, as app_server's settings say and as they change
/// (`Msg::Deskbar`).
fn follow_deskbar(proxy: olo_kit::Proxy) {
    olo_kit_base::settings::watch(move |settings| proxy.send(Msg::Deskbar(settings.deskbar.spot())));
}

/// Bring forward a window of the app with this desktop entry or name (a
/// click on a note with no default action), off the UI thread.
pub fn raise_app(desktop_entry: Option<&str>, app_name: &str) {
    let ids = store::app_ids(desktop_entry, app_name);
    std::thread::spawn(move || {
        raise_window(&ids);
    });
}

fn raise_window(ids: &[String]) -> bool {
    use olo_protocol::{Client, Reply, Request};
    let Ok(mut client) = Client::connect_until(Instant::now() + Duration::from_secs(5)) else { return false };
    let Ok(Reply::Windows { windows }) = client.request(&Request::ListWindows) else { return false };
    windows.iter().find(|w| store::is_app(ids, &w.app_id)).is_some_and(|w| matches!(client.request(&Request::Activate { id: w.id }), Ok(Reply::Ok)))
}

/// Icons to try for what a note names, best first: its icon, ours for
/// the common theme names, then its app's (from its desktop entry and
/// name).
pub fn named_icons(icon: Option<&str>, desktop_entry: Option<&str>, app: &str) -> Vec<String> {
    let mut names: Vec<String> = icon.iter().map(|i| i.to_string()).collect();
    if let Some(icon) = icon {
        let ours = [
            ("mail", "mail"),
            ("utilities-terminal", "terminal"),
            ("dialog-warning", "warning"),
            ("dialog-error", "stop"),
            ("dialog-information", "info"),
            ("battery", "power"),
            ("network", "network"),
            ("bluetooth", "bluetooth"),
            ("audio", "sound"),
            ("software-update", "software-update"),
            ("system-software-install", "installer"),
            ("camera", "camera"),
            ("printer", "printer"),
            ("drive", "disk"),
            ("media-removable", "usb"),
        ];
        names.extend(ours.iter().filter(|(theme, _)| icon.starts_with(theme)).map(|(_, o)| o.to_string()));
    }
    names.extend(app_icons(desktop_entry, app));
    names
}

/// The mark of who a note is from, filling `r`: a website's tile; else
/// the first of `names` there is; else, for an app that gave its colour
/// but has no icon, its initial on that colour; else the generic app's.
pub fn paint_mark(g: &mut Painter, r: Bounds<Pixels>, app: &str, accent: Option<[u8; 3]>, via: bool, names: &[String]) {
    // (One named by its file's path is read as a note's picture is, by
    // the bounded decoder, never the icon theme's loader: `paint_file_icon`.)
    let paint = |g: &mut Painter, n: &str| if n.starts_with('/') { pictures::paint_file_icon(g, r, n) } else { olo_kit::icons::paint(g, r, n) };
    if !via && names.iter().any(|n| paint(g, n)) {
        return;
    }
    if via || (accent.is_some() && !app.trim().is_empty()) {
        let (letter, fill) = web::tile(app, accent);
        return olo_kit::style::monogram(g, r, &letter, fill);
    }
    let _ = olo_kit::icons::paint(g, r, "application");
}

/// An app as notes name it: (its desktop entry, its name).
type AppKey = (Option<String>, String);

/// Each app's own icon names, once looked up (None: being looked up).
static APP_ICONS: Mutex<Option<HashMap<AppKey, Option<Vec<String>>>>> = Mutex::new(None);

/// Where to say that icons were found (the windows are drawn again).
static REFRESH: std::sync::OnceLock<olo_kit::Proxy> = std::sync::OnceLock::new();

/// The sending app's own icon names. Finding them can read every desktop
/// entry on the system, milliseconds a time, so a worker looks each app
/// up once ([`warm_app_icons`]) and they are kept; until then there are
/// none, and the windows are drawn again when they come.
fn app_icons(desktop_entry: Option<&str>, app: &str) -> Vec<String> {
    let key = (desktop_entry.map(str::to_owned), app.to_owned());
    if let Some(known) = APP_ICONS.lock().unwrap().get_or_insert_with(HashMap::new).get(&key) {
        return known.clone().unwrap_or_default();
    }
    warm_app_icons(vec![key]);
    Vec::new()
}

/// A lookup started by the bus or by restored history can finish after
/// Deskbar and the banners have already shown the generic icon.
fn warm_app_icons(apps: Vec<AppKey>) {
    let apps: Vec<AppKey> = {
        let mut known = APP_ICONS.lock().unwrap();
        let known = known.get_or_insert_with(HashMap::new);
        apps.into_iter()
            .filter(|key| {
                let std::collections::hash_map::Entry::Vacant(slot) = known.entry(key.clone()) else { return false };
                slot.insert(None);
                true
            })
            .collect()
    };
    if apps.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let mut found = false;
        for key in apps {
            let names = look_up_app_icons(key.0.as_deref(), &key.1);
            found |= !names.is_empty();
            APP_ICONS.lock().unwrap().get_or_insert_with(HashMap::new).insert(key, Some(names));
        }
        if found && let Some(p) = REFRESH.get() {
            p.send(Msg::Refresh);
        }
    });
}

fn look_up_app_icons(desktop_entry: Option<&str>, app: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(e) = desktop_entry {
        let e = e.trim_end_matches(".desktop");
        names.extend(olo_xdg::icon_for_app(e));
        // (Olo's own by its program's name, entry or none.)
        names.extend(olo_xdg::apps::OUR_APPS.iter().find(|(bin, ..)| *bin == e).map(|(_, _, icon)| (*icon).to_owned()));
    }
    // (One of Olo's own by its name as people see it, "StyledEdit":
    // sent with no desktop entry, it had the generic app's cube.)
    names.extend(olo_xdg::apps::OUR_APPS.iter().find(|(_, name, _)| name.eq_ignore_ascii_case(app.trim())).map(|(_, _, icon)| (*icon).to_owned()));
    let app = app.to_lowercase().replace(' ', "-");
    if !app.is_empty() {
        names.extend(olo_xdg::icon_for_app(&app));
        names.extend(olo_xdg::apps::our_app(&app).map(|(_, icon)| icon.to_owned()));
    }
    names
}

pub fn when(secs: u64) -> String {
    olo_kit::when::date_and_time(secs as i64, now_secs() as i64, olo_kit::when::twenty_four_hour())
}

/// Snoozing for so many minutes (None: until nine tomorrow morning,
/// `tomorrow_morning`).
pub const SNOOZES: [(Option<u32>, &str); 4] = [(Some(15), "15 Minutes"), (Some(60), "1 Hour"), (Some(180), "3 Hours"), (None, "Tomorrow Morning")];

/// Nine tomorrow morning, local time (seconds since the epoch).
fn tomorrow_morning() -> u64 {
    // SAFETY: localtime_r and mktime use only the struct we own.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (tm.tm_mday + 1, 9, 0, 0, -1);
        libc::mktime(&mut tm).max(0) as u64
    }
}

/// A note's Pin (or Unpin) and Snooze ▸ items, after `menu`'s (`pinned`:
/// None with no note to act on).
pub fn note_menu(menu: Menu, pinned: Option<bool>) -> Menu {
    let mut snooze = Menu::new("Snooze");
    for (i, (_, label)) in SNOOZES.iter().enumerate() {
        snooze = snooze.item(*label, format!("snooze:{i}")).enabled(pinned.is_some());
    }
    menu.item(if pinned == Some(true) { "Unpin" } else { "Pin" }, "pin").enabled(pinned.is_some()).submenu(snooze)
}

/// The next minute's start, from now.
fn to_next_minute() -> Duration {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Duration::from_secs(60) - Duration::from_millis((now.as_millis() % 60_000) as u64) + Duration::from_millis(50)
}

fn main() -> std::process::ExitCode {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let address = match args.iter().position(|a| a == "--bus") {
        Some(i) if i + 1 < args.len() => {
            let a = args.remove(i + 1);
            args.remove(i);
            Some(a)
        }
        Some(_) => return cli::usage(),
        None => None,
    };
    // The start-up sound, played now (Preferences ▸ Sound's Play).
    if args.first().map(String::as_str) == Some("--startup-sound") {
        let chime = args.get(1).map_or(Some(olo_protocol::StartupChime::default()), |c| olo_protocol::StartupChime::parse(c));
        let Some(chime) = chime else {
            eprintln!("olo-notifications: --startup-sound takes olo or swell");
            return std::process::ExitCode::FAILURE;
        };
        return std::process::ExitCode::from(startup::play_now(chime) as u8);
    }
    // How the start-up sound would play now, said (nothing played).
    if args.first().map(String::as_str) == Some("--startup-level") {
        return std::process::ExitCode::from(startup::say_level() as u8);
    }
    // Anything else is a command for the running service.
    if args.first().is_some_and(|arg| arg == "--glance") {
        return glance::serve();
    }
    if !args.is_empty() {
        return cli::run(address.as_deref(), &args);
    }
    if address.is_none() && !olo_xdg::session::real() {
        eprintln!("olo-notifications: not in a real Olo session (use --bus ADDRESS to try it)");
        return std::process::ExitCode::FAILURE;
    }
    olo_preview::audio::set_identity("Notifications", "olo-notifications");
    // Apply the current privacy choices before restoring any banners.
    let settings = NotificationSettings::load();
    olo_kit::run(APP_ID, move |app| {
        olo_kit::background_app();
        // Olo's start-up sound, once a session.
        startup::at_start();
        let proxy = olo_kit::proxy();
        let _ = REFRESH.set(proxy.clone());
        let mut n = Notifications::load(proxy.clone());
        n.settings = settings;
        let restored = olo_kit::restored_state().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
        let handoff = n.handoff(restored.as_ref());
        warm_app_icons(n.history.entries.iter().map(|e| (e.desktop_entry.clone(), e.app.clone())).collect());
        let screen = watch_screen(n.screen.clone(), proxy.clone(), ScreenNow::read);
        let refresh_screen = screen.refresh.clone();
        let (slot, to_ui, snapshots) = (n.bus.clone(), proxy.clone(), (n.snapshot.clone(), n.archived_snapshot.clone()));
        let bus_ids = n.next_id.clone();
        let path = olo_protocol::notifications::Attention::path();
        let attention = {
            let proxy = proxy.clone();
            let path = path.clone();
            move || {
                if let Some(badges) = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()) {
                    proxy.send(Msg::Attention(badges));
                }
            }
        };
        let initial = attention.clone();
        n.watches.extend(olo_kit_base::watch::watch([path], move |_| attention()));
        initial();
        follow_visits(proxy.clone());
        let displays = proxy.clone();
        olo_kit::on_displays_changed(move || displays.send(Msg::DisplaysChanged));
        follow_deskbar(proxy.clone());
        let ticker = proxy.clone();
        n.watches.extend(olo_kit_base::notify::settings::follow(move |result| ticker.send(Msg::Settings { saved: false, result })));
        let shared: Shared = Arc::new_cyclic(|me| {
            n.me = me.clone();
            Mutex::new(n)
        });
        with(&shared, |n| {
            n.refresh_sharing(n.sharing_quiet());
            n.fade_out();
            n.wake_snoozed();
            n.restore_banners();
            let now = now_secs();
            for until in n.history.entries.iter().filter_map(|e| e.snoozed_until).collect::<Vec<_>>() {
                n.tick_after(Duration::from_secs(until.saturating_sub(now)));
            }
            n.publish(false);
        });
        // List must have the restored snapshot the moment we own the name.
        // Another notification service may have the name (a desktop
        // started before ours): wait for it to go rather than take it.
        std::thread::Builder::new()
            .name("notifications-bus".into())
            .spawn(move || {
                let mut said = false;
                loop {
                    let (to_ui, refresh_screen) = (to_ui.clone(), refresh_screen.clone());
                    let before_banner = refresh_screen.clone();
                    let prepare = move |n: &Note| {
                        warm_app_icons(vec![(n.desktop_entry.clone(), n.app_name.clone())]);
                        // A new or finished recording can beat the file watch.
                        before_banner();
                    };
                    match Bus::serve(address.as_deref(), bus_ids.clone(), snapshots.clone(), &handoff, &slot, prepare, move |m| {
                        if matches!(&m, In::BeforeSharing(_)) {
                            refresh_screen();
                        }
                        to_ui.send(Msg::In(m))
                    }) {
                        Ok(()) => return,
                        Err(e) if !said => {
                            eprintln!("olo-notifications: can't serve {} yet ({e}); trying every 30 s", server::NAME);
                            said = true;
                        }
                        Err(_) => {}
                    }
                    std::thread::sleep(Duration::from_secs(30));
                }
            })
            .expect("spawn");
        // A scheduled Do Not Disturb begins and ends on the minute, and
        // the history's times and fading move on: a tick each minute.
        start_minutes(screen, app.looper());
        let messages = shared.clone();
        // An earlier deadline or a disconnect can change the next
        // wake. Keep one timer for all apps and captures.
        let mut hold_timer = None;
        olo_kit::message_handler(app, move |message, app| {
            let Ok(msg) = message.downcast::<Msg>() else { return };
            let (next, proxy) = with(&messages, |n| {
                n.message(*msg);
                let next = n.holds.values().chain(n.captures.values().map(|(_, at)| at)).min().copied();
                (next, n.proxy.clone())
            });
            if next != hold_timer.as_ref().map(|(at, _)| *at) {
                if let Some((_, timer)) = hold_timer.take() {
                    app.looper().cancel(timer);
                }
                hold_timer = next.map(|at| (at, app.looper().after(at.saturating_duration_since(Instant::now()), move |_| proxy.send(Msg::Tick))));
            }
        });
        // After an upgrade: flush pending ordered writes and keep the History window as it was.
        let saving = shared.clone();
        olo_kit::on_upgrade(move |_| {
            store::flush_writes();
            saving.lock().unwrap().upgrade_state()
        });
        if let Some(state) = restored
            && state["history"] == true
        {
            with(&shared, |n| {
                n.view.search = state["search"].as_str().unwrap_or_default().to_owned();
                n.view.folded = serde_json::from_value(state["folded"].clone()).unwrap_or_default();
                n.view.selected = state["selected"].as_u64();
                n.open_history();
            });
        }
    });
    store::flush_writes();
    std::process::ExitCode::SUCCESS
}

/// Which crash-safe file-write order an Undo/Redo step requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveOrder {
    None,
    HistoryThenArchive,
    ArchiveThenHistory,
    ArchiveOnly,
}

/// Pure core of [`Notifications::clear_many`]: removes matching unpinned,
/// unsnoozed history entries while preserving their original `unread`/`read_at`
/// state for one `"Clear All"` Undo step and an independent [`ClearBatch`]
/// record. When `unread_only` is true (Deskbar's Inbox), entries must still be
/// unread and match any non-zero `instance` (`Entry::uid`). Returns
/// `(cleared_ids, batch_id, live_ids, archive_changed)`.
#[allow(clippy::too_many_arguments)]
fn clear_many_entries(
    history: &mut History,
    archive: &mut History,
    steps: &mut olo_kit::undo::History<Gone>,
    clear_batches: &mut VecDeque<ClearBatch>,
    batch_prefix: &str,
    next_seq: &mut u64,
    targets: &[(u32, u64)],
    unread_only: bool,
    now: u64,
) -> Option<(Vec<u32>, String, Vec<u32>, bool)> {
    if targets.is_empty() {
        return None;
    }
    let mut any_instance = std::collections::HashSet::new();
    let mut exact = std::collections::HashSet::new();
    for &(id, instance) in targets {
        if instance == 0 {
            any_instance.insert(id);
        } else {
            exact.insert((id, instance));
        }
    }
    let matches_target = |e: &Entry| exact.contains(&(e.id, e.uid)) || (!unread_only && any_instance.contains(&e.id)) || (unread_only && any_instance.contains(&e.id) && e.uid == 0);
    let gone = history.take_out(|_, e| !(matches_target(e) && !e.pinned && !e.snoozed() && (!unread_only || e.unread)));
    if gone.is_empty() {
        return None;
    }
    let cleared: Vec<u32> = gone.iter().map(|(_, e)| e.id).collect();
    let live: Vec<u32> = gone.iter().filter(|(_, e)| e.live).map(|(_, e)| e.id).collect();
    let archive_changed = archive.archive(gone.iter().map(|(_, e)| (e.clone(), store::Why::Cleared)), now);
    *next_seq = next_seq.wrapping_add(1).max(1);
    let batch_id = format!("{batch_prefix}-{}", *next_seq);
    clear_batches.push_back(ClearBatch { id: batch_id.clone(), entries: gone.clone() });
    while clear_batches.len() > MAX_CLEAR_BATCHES {
        clear_batches.pop_front();
    }
    steps.done("Clear All", Gone::Forgot { entries: gone, batch: Some(batch_id.clone()), only_eligible: true });
    Some((cleared, batch_id, live, archive_changed))
}

/// Reconcile saved `entries` against current `archive` and `history`: restores
/// ONLY those entries still present in `archive` and NOT already present in
/// `history` (preventing duplicates when History's Put Back already restored
/// one of them, Astra 6). Returns `(restored_ids, restored_keys, archive_changed)`.
fn reconcile_restore(history: &mut History, archive: &mut History, entries: Vec<(usize, store::Entry)>) -> (Vec<u32>, Vec<store::EntryKey>, bool) {
    let mut to_restore = Vec::new();
    let mut restored_ids = Vec::new();
    let mut restored_keys = Vec::new();
    for (idx, e) in entries {
        let key = store::EntryKey::of(&e);
        let in_archive = archive.entries.iter().any(|a| key.matches(a));
        let in_history = history.entries.iter().any(|h| key.matches(h) || h.id == e.id);
        if in_archive && !in_history {
            restored_ids.push(e.id);
            restored_keys.push(key);
            to_restore.push((idx, e));
        }
    }
    if to_restore.is_empty() {
        return (Vec::new(), Vec::new(), false);
    }
    history.put_back(to_restore);
    let archive_changed = archive.unarchive(&restored_keys);
    (restored_ids, restored_keys, archive_changed)
}

/// Pure core of [`Notifications::undo_clear`]: looks up `batch` in the
/// service's independent `clear_batches` registry (so unrelated History Undo
/// steps never cancel a live Deskbar receipt's Undo, Astra 11), consumes it
/// once, and puts back only entries still in `archive` and absent from
/// `history` (Astra 6). If History's top undo step is this exact batch, also
/// advances it to Redo with only the actually-restored entries.
fn undo_clear_batch(history: &mut History, archive: &mut History, steps: &mut olo_kit::undo::History<Gone>, clear_batches: &mut VecDeque<ClearBatch>, batch: &str) -> (Vec<u32>, bool) {
    use olo_kit::undo::Purpose;
    if batch.is_empty() {
        return (Vec::new(), false);
    }
    let Some(pos) = clear_batches.iter().position(|b| b.id == batch) else {
        return (Vec::new(), false);
    };
    let found = clear_batches.remove(pos).unwrap();
    let (restored_ids, restored_keys, archive_changed) = reconcile_restore(history, archive, found.entries);
    // Keep History's Undo/Redo stack in sync when this batch is still its top step;
    // leave unrelated History edits completely undisturbed.
    if let Some(top) = steps.take_undo() {
        let is_this = matches!(&top.change, Gone::Forgot { batch: Some(b), .. } if b == batch);
        if is_this {
            if !restored_keys.is_empty() {
                steps.record(Purpose::Undo, top.name, Gone::Back { keys: restored_keys, only_eligible: true });
            }
        } else {
            steps.record(Purpose::Redo, top.name, top.change);
        }
    }
    (restored_ids, archive_changed)
}

/// Applies one History Undo or Redo step to `history` and `archive`, recording
/// the inverse step on `steps` (with only the entries actually moved) and
/// returning the crash-safe save order.
fn apply_undo_step(history: &mut History, archive: &mut History, steps: &mut olo_kit::undo::History<Gone>, step: olo_kit::undo::Step<Gone>, purpose: olo_kit::undo::Purpose, now: u64) -> SaveOrder {
    match step.change {
        Gone::Forgot { entries: gone, only_eligible, .. } => {
            let (restored_ids, restored_keys, _) = reconcile_restore(history, archive, gone);
            if restored_ids.is_empty() {
                return SaveOrder::None;
            }
            steps.record(purpose, step.name, Gone::Back { keys: restored_keys, only_eligible });
            SaveOrder::HistoryThenArchive
        }
        Gone::Back { keys, only_eligible } => {
            // Recheck eligibility (pinned/snoozed) on Redo so a notification
            // pinned after Undo is never cleared or stripped of its pin (Astra 7).
            let gone = history.take_out(|_, e| !(keys.iter().any(|k| k.matches(e)) && (!only_eligible || (!e.pinned && !e.snoozed()))));
            if gone.is_empty() {
                return SaveOrder::None;
            }
            archive.archive(gone.iter().map(|(_, e)| (e.clone(), store::Why::Cleared)), now);
            steps.record(purpose, step.name, Gone::Forgot { entries: gone, batch: None, only_eligible });
            SaveOrder::ArchiveThenHistory
        }
        Gone::Deleted(gone) => {
            let back = gone.iter().map(|(_, e)| store::EntryKey::of(e)).collect();
            archive.put_back(gone);
            steps.record(purpose, step.name, Gone::Undeleted(back));
            SaveOrder::ArchiveOnly
        }
        Gone::Undeleted(which) => {
            let gone = archive.take_out(|_, e| !which.iter().any(|k| k.matches(e)));
            steps.record(purpose, step.name, Gone::Deleted(gone));
            SaveOrder::ArchiveOnly
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unread(id: u32, time: u64) -> Entry {
        Entry { id, app: "Rex".into(), summary: format!("Note {id}"), unread: true, live: true, shown: true, time, ..Default::default() }
    }

    // The service reads settings and writes Deskbar's state in the session's folders.
    pub(super) fn with_banners(test: impl FnOnce(&mut Notifications)) {
        with_banners_in("en", test);
    }

    pub(super) fn with_banners_in(language: &str, test: impl FnOnce(&mut Notifications)) {
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        let invocation = test_invocation::Invocation { marker: "OLO_TEST_BANNERS", test: name, args: &["--exact", name, "--nocapture"] };
        if !invocation.is_child() {
            let dir = test_dir::new("banners-");
            let mut child = invocation
                .prepare(std::process::Command::new(std::env::current_exe().unwrap()).env_clear())
                .env("OLO_DATA", concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"))
                .env("OLO_LANGUAGE", language)
                .env("HOME", dir.path())
                // (A test finds the programs it puts there and no others.)
                .env("PATH", dir.path().join("bin"))
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("TMPDIR", dir.path())
                .spawn()
                .unwrap();
            assert!(test_child::wait(&mut child, Instant::now() + Duration::from_secs(75)).success());
            return;
        }
        let mut n = Notifications::load(olo_kit::Proxy::new(|_| {}));
        test(&mut n);
        olo_kit::store::flush();
    }

    #[test]
    fn inbox_icons_found_while_the_first_note_is_being_delivered() {
        check_inbox_icons(true);
    }

    #[test]
    fn inbox_icons_survive_a_second_note_from_the_same_app() {
        check_inbox_icons(false);
    }

    fn check_inbox_icons(prepared: bool) {
        with_banners(|n| {
            let (tx, rx) = std::sync::mpsc::channel();
            let proxy = olo_kit::Proxy::new(move |message| {
                let _ = tx.send(message);
            });
            assert!(REFRESH.set(proxy).is_ok());
            let note = |id, app: &str| Entry { app: app.into(), ..unread(id, now_secs()) }.to_note(None);
            let app = "DeskCalc";
            let unknown = "Sender without a desktop entry";
            if prepared {
                // The bus starts looking up the sender before the window sees the note.
                warm_app_icons(vec![(None, app.into()), (None, unknown.into())]);
                n.show(note(1, unknown));
            }
            n.show(note(2, app));
            let refresh = rx.recv_timeout(Duration::from_secs(10)).expect("Deskbar was never told the icons were ready");
            n.message(*refresh.downcast::<Msg>().unwrap());
            let check = |count| {
                olo_kit::store::flush();
                let cards = NotificationState::load().unwrap().cards;
                assert_eq!(cards.iter().filter(|c| c.app == app && c.icons.iter().any(|i| i == "calculator")).count(), count, "{cards:?}");
                if prepared {
                    assert!(cards.iter().any(|c| c.app == unknown && c.icons.is_empty()), "{cards:?}");
                }
            };
            check(1);
            warm_app_icons(vec![(None, app.into())]);
            n.show(note(3, app));
            check(2);
        });
    }

    #[test]
    fn notification_settings_leave_a_pipe_and_a_symlink_alone() {
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        with_banners(|_| {
            let path = NotificationSettings::path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: name is a C string in this child's private directory.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let held = std::fs::File::options().read(true).write(true).open(&path).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut n = Notifications::load(olo_kit::Proxy::new(|_| {}));
                n.settings = NotificationSettings::load();
                n.show(unread(1, now_secs()).to_note(None));
                let _ = tx.send(n.history.unread());
            });
            let count = rx.recv_timeout(Duration::from_secs(3));
            drop(held);
            assert_eq!(count.expect("delivery waited for a settings pipe"), 1);
            worker.join().unwrap();
            assert!(NotificationSettings::default().save().is_err());
            assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
            std::fs::remove_file(&path).unwrap();
            let elsewhere = path.with_extension("elsewhere");
            std::fs::write(&elsewhere, br#"{"dnd":true}"#).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
            assert!(!NotificationSettings::load().dnd);
            assert!(NotificationSettings::default().save().is_err());
            assert!(path.is_symlink());
            assert_eq!(std::fs::read(&elsewhere).unwrap(), br#"{"dnd":true}"#);
        });
    }

    #[test]
    fn notification_settings_keep_another_writers_edit_while_the_folder_is_locked() {
        with_banners(|n| {
            let mut preferences = NotificationSettings::default();
            preferences.save().unwrap();
            let path = NotificationSettings::path();
            let lock = std::fs::File::open(path.parent().unwrap()).unwrap();
            lock.lock().unwrap();
            n.set_quiet(true, 0);
            n.set_view(olo_protocol::HistoryView::Cards);
            assert!(n.quiet());
            assert_eq!(n.settings.view, olo_protocol::HistoryView::Cards);
            assert_eq!(NotificationSettings::load(), preferences, "the window wrote through another writer's lock");
            preferences.seconds = 23;
            preferences.apps.entry("Mail".into()).or_default().banners = false;
            preferences.save().unwrap();
            drop(lock);
            olo_kit::store::flush();
            preferences.dnd = true;
            preferences.view = olo_protocol::HistoryView::Cards;
            assert_eq!(NotificationSettings::load(), preferences);
        });
    }

    #[test]
    fn an_unreadable_recording_status_keeps_banners_out_of_the_recording() {
        with_banners(|n| {
            let path = olo_protocol::recording::path_for(&olo_protocol::recording::this_display());
            let screen = watch_screen(n.screen.clone(), olo_kit::Proxy::new(|_| {}), ScreenNow::read);
            for recording in [false, true] {
                let status = serde_json::json!({"pid": std::process::id(), "path": "clip.mp4", "started": 1, "what": "display", "recording": recording});
                std::fs::write(&path, status.to_string()).unwrap();
                (screen.refresh)();
                n.tick();
                assert_eq!(n.quiet(), recording);
                std::fs::write(&path, b"{").unwrap();
                (screen.refresh)();
                n.tick();
                if recording {
                    n.show(unread(2, 1).to_note(None));
                } else {
                    n.show(Entry { desktop_entry: Some("olo-screenshot".into()), ..unread(1, 1) }.to_note(None));
                }
                assert!(n.cards.is_empty(), "a read error released a banner during the countdown or recording");
            }
            std::fs::remove_file(path).unwrap();
            (screen.refresh)();
            n.show(unread(3, 1).to_note(None));
            assert_eq!(n.cards.len(), 1, "banners return after recording ends");
        });
    }

    #[test]
    fn sharing_quiet_follows_a_share_started_during_the_initial_read() {
        use olo_protocol::sharing::{Share, SharingState};
        with_banners(|n| {
            let (tx, rx) = std::sync::mpsc::channel();
            let proxy = olo_kit::Proxy::new(move |_| {
                let _ = tx.send(());
            });
            let mut first = true;
            let screen = watch_screen(n.screen.clone(), proxy, move |previous| {
                let now = previous.read();
                if std::mem::take(&mut first) {
                    SharingState { pid: std::process::id(), shares: vec![Share::default()] }.save().unwrap();
                }
                now
            });
            rx.recv_timeout(Duration::from_secs(30)).expect("the share started during the first read");
            n.tick();
            assert!(n.quiet());
            SharingState::default().save().unwrap();
            (screen.refresh)();
            n.show(unread(1, 1).to_note(None));
            assert_eq!(n.cards.len(), 1, "the share ended before the next note arrived");
        });
    }

    #[test]
    fn a_failed_minute_spawn_keeps_the_watch_until_retry() {
        use olo_protocol::sharing::{Share, SharingState};
        with_banners(|n| {
            let (tx, rx) = std::sync::mpsc::channel();
            let proxy = olo_kit::Proxy::new(move |_| {
                let _ = tx.send(());
            });
            let screen = watch_screen(n.screen.clone(), proxy, ScreenNow::read);
            let mut retry = None;
            screen.start(|_| Err(std::io::Error::other("no thread available")), |screen| retry = Some(screen));
            SharingState { pid: std::process::id(), shares: vec![Share::default()] }.save().unwrap();
            rx.recv_timeout(Duration::from_secs(30)).expect("watch during retry");
            n.tick();
            assert!(n.quiet());
            let mut worker = None;
            retry.unwrap().start(
                |rx| {
                    worker = Some(rx);
                    Ok(())
                },
                |_| panic!("retry failed"),
            );
            assert!(worker.unwrap().recv_timeout(Duration::from_secs(30)).unwrap().covered());
        });
    }

    #[test]
    fn an_exited_sender_releases_quiet_without_a_folder_change() {
        with_banners(|n| {
            let program = std::env::temp_dir().join("olo-airplay");
            std::os::unix::fs::symlink("/bin/sleep", &program).unwrap();
            let mut sender = std::process::Command::new(program).arg("60").spawn().unwrap();
            let play: olo_protocol::airplay::Playing = serde_json::from_value(serde_json::json!({
                "pid": sender.id(), "receiver": "Studio", "title": "Display 1", "state": "showing", "started": 0, "live": true
            }))
            .unwrap();
            play.write().unwrap();
            let (done, changed) = std::sync::mpsc::channel();
            let proxy = olo_kit::Proxy::new(move |_| {
                let _ = done.send(());
            });
            let screen = watch_screen(n.screen.clone(), proxy, ScreenNow::read);
            n.tick();
            let quiet = n.quiet();
            sender.kill().unwrap();
            test_child::wait(&mut sender, Instant::now() + Duration::from_secs(10));
            assert!(quiet && screen.covered());
            assert!(olo_protocol::airplay::path_of(play.pid).exists());
            let until = Instant::now() + Duration::from_secs(5);
            std::thread::spawn(move || screen.wait_until(until));
            while n.quiet() {
                changed.recv_timeout(until.saturating_duration_since(Instant::now())).expect("a killed share left quiet on until the next minute");
                n.tick();
            }
        });
    }

    #[test]
    fn a_minute_tick_recovers_screen_changes_without_a_working_watch() {
        use olo_protocol::sharing::{Share, SharingState};
        with_banners(|n| {
            let (tx, rx) = std::sync::mpsc::channel();
            let proxy = olo_kit::Proxy::new(move |m| {
                let _ = tx.send(m);
            });
            let mut screen = watch_screen(n.screen.clone(), proxy, ScreenNow::read);
            let path = SharingState::path();
            for shared in [true, false] {
                if shared {
                    screen.watch.take();
                } else {
                    screen.watch.as_ref().unwrap().remove([path.clone()]);
                }
                SharingState { pid: std::process::id(), shares: if shared { vec![Share::default()] } else { vec![] } }.save().unwrap();
                screen.minute();
                n.message(*rx.recv_timeout(Duration::from_secs(30)).expect("minute tick").downcast::<Msg>().unwrap());
                assert_eq!(n.quiet(), shared, "the minute tick used stale sharing state");
                assert!(screen.covered(), "the share has no watch after recovery");
            }
        });
    }

    #[test]
    fn visiting_a_different_pane_leaves_a_live_target_unread() {
        use zbus::zvariant::{OwnedValue, Value};
        with_banners(|n| {
            let app = "olo.otalk.private";
            let message = |id: u32, targeted: bool, action: bool, live: bool| {
                let hints = std::collections::HashMap::from([
                    ("desktop-entry".to_owned(), OwnedValue::try_from(Value::from(app.to_owned())).unwrap()),
                    ("suppress-sound".to_owned(), OwnedValue::from(true)),
                    ("x-olo-live-target".to_owned(), OwnedValue::from(targeted)),
                ]);
                let actions = if action { vec!["default".into(), "Show Pane".into()] } else { vec![] };
                let mut note = server::note(id, false, "Studio".into(), String::new(), format!("Job {id}"), String::new(), actions, &hints, -1);
                note.sender = live.then(|| ":1.41".into());
                note
            };
            n.in_front = Some(app.into());
            n.show(message(1, true, true, true));
            let job = n.history.newest(1).unwrap();
            assert!(job.live && job.unread && job.shown);
            assert!(job.show.is_empty() && job.runs.is_empty());
            assert!(n.history.visited_app(app).is_empty());
            for (id, request, action, live) in [(2, false, true, true), (3, true, false, true), (4, true, true, false)] {
                n.show(message(id, request, action, live));
                let other = n.history.newest(id).unwrap();
                assert!(!other.unread && !other.shown);
            }
            n.set_quiet(true, 0);
            n.show(message(5, true, true, true));
            let quiet = n.history.newest(5).unwrap();
            assert!(quiet.unread && !quiet.shown);
            n.sender_gone(":1.41");
            assert!(!n.open_at_app(1) && n.runs_of(1, "default").is_none());
            assert_eq!(n.history.visited_app(app).len(), 2);
        });
    }

    #[test]
    fn sharing_quiet_keeps_restored_pins_and_sticky_notes_in_history() {
        with_banners(|n| {
            n.history.put(Entry { pinned: true, ..unread(1, 1) });
            n.history.put(Entry { stays: true, urgent: true, ..unread(2, 2) });
            n.history.save();
            store::flush_writes();
            n.history = History::load(Some(History::path()));
            n.screen.lock().unwrap().shared = true;
            n.tick();
            assert_eq!(n.history.entries.iter().filter(|e| e.shown).count(), 2);
            n.restore_banners();
            n.publish(false);
            assert!(n.cards.is_empty(), "a banner came back over a shared screen");
            store::flush_writes();
            let saved = History::load(Some(History::path()));
            assert_eq!(saved.unread(), 2);
            assert!(saved.newest(1).unwrap().pinned);
            assert!(saved.entries.iter().all(|e| !e.shown), "a later restart would bring a banner back");
        });
    }

    #[test]
    fn put_away_honors_do_not_disturb_turned_on_while_a_banner_waits() {
        with_banners(|n| {
            let note = |id| Entry { desktop_entry: Some("notes".into()), ..unread(id, 1) }.to_note(None);
            n.holds.insert("notes".into(), Instant::now() + Duration::from_secs(3600));
            n.show(note(1));
            n.show(Note { urgent: true, ..note(2) });
            assert_eq!(n.held.len(), 2);
            n.set_quiet(true, 0);
            n.holds.insert("notes".into(), Instant::now());
            n.tick();
            assert_eq!(n.cards.iter().map(|b| b.note.id).collect::<Vec<_>>(), [2]);
            assert!(n.history.newest(1).is_some_and(|e| e.unread && !e.shown));
        });
    }

    #[test]
    fn sharing_quiet_applies_when_put_away_releases_a_banner() {
        with_banners(|n| {
            let note = |id| Entry { desktop_entry: Some("notes".into()), ..unread(id, 1) }.to_note(None);
            n.holds.insert("notes".into(), Instant::now() + Duration::from_secs(3600));
            n.show(note(1));
            n.show(Note { transient: true, ..note(2) });
            assert_eq!(n.held.len(), 2);
            n.screen.lock().unwrap().recording = true;
            n.holds.insert("notes".into(), Instant::now());
            n.tick();
            assert!(n.cards.is_empty() && n.held.is_empty(), "a held banner appeared in the recording");
            assert_eq!(n.pending_closes, [(2, None, Reason::Expired)]);
            store::flush_writes();
            let saved = History::load(Some(History::path()));
            assert!(saved.newest(1).is_some_and(|e| e.unread && !e.shown));
        });
    }

    #[test]
    fn one_of_each_keeps_pins_and_separates_transient_replacements_from_history() {
        with_banners(|n| {
            let note = |id, title: &str| {
                let entry = Entry { summary: title.into(), ..unread(id, 1) };
                Note { sender: Some(":1.4".into()), generation: 1, ..entry.to_note(None) }
            };
            n.show(note(1, "Report"));
            n.control(Control::Pin(1, true));
            n.show(note(2, "Report"));
            assert!(n.history.newest(1).is_some_and(|e| e.pinned));
            assert!(n.cards.iter().any(|c| c.note.id == 1));

            n.show(Note { replaces: true, transient: true, generation: 2, ..note(1, "Exporting") });
            n.show(note(3, "Exporting"));
            assert!(!n.cards.iter().any(|c| c.note.id == 1));
            assert!(n.history.newest(1).is_some_and(|e| e.pinned && e.summary == "Report"));
            assert_eq!(n.pending_closes, [(1, Some(2), Reason::Expired)]);

            n.show(Note { replaces: true, transient: true, generation: 3, ..note(2, "Printing") });
            n.show(Note { transient: true, ..note(4, "Report") });
            assert!(n.cards.iter().any(|c| c.note.id == 2 && c.note.summary == "Printing"));
            assert!(n.history.newest(2).is_none());
            store::flush_writes();
            let saved = History::load(Some(History::path()));
            assert!(saved.newest(1).is_some_and(|e| e.pinned));
            assert!(saved.newest(2).is_none(), "a repeated entry came back at restart");
        });
    }

    #[test]
    fn a_replacement_without_a_reply_field_can_expire() {
        with_banners(|n| {
            n.show(Note { reply: Some("Reply".into()), ..unread(1, 1).to_note(None) });
            n.typed(1, false);
            n.show(Note { replaces: true, ..unread(1, 2).to_note(Some(Duration::ZERO)) });
            n.fits.insert(None, 1);
            n.expire();
            assert!(n.cards.is_empty(), "the previous reply kept the new card on screen");
        });
    }

    #[test]
    fn dropping_a_picture_does_not_read_the_replacement_note() {
        with_banners(|n| {
            n.show(Note { generation: 1, ..unread(1, 1).to_note(None) });
            let first = n.begin_drag(1, 1).unwrap();
            n.show(Note { generation: 2, replaces: true, ..unread(1, 2).to_note(None) });
            assert!(n.begin_drag(1, 1).is_none());
            let second = n.begin_drag(1, 2).unwrap();
            n.finish_drag(1, first, true);
            assert!(n.history.newest(1).is_some_and(|e| e.unread && e.shown));
            assert_eq!(n.cards.len(), 1);
            n.finish_drag(1, second, true);
            assert!(n.history.newest(1).is_some_and(|e| !e.unread && !e.shown));
        });
    }

    #[test]
    fn reminder_show_still_opens_the_record_after_its_service_restarts() {
        with_banners(|n| {
            for (id, entry, show) in
                [(1, "olo-todo", vec!["--show", "todo-1"]), (2, "olo-calendar", vec!["--show", "work.ics", "2026-11-18T14:00:00"]), (3, "olo-todo", vec!["--show", "todo-1", "--list", "Home office"])]
            {
                let show: Vec<String> = show.into_iter().map(str::to_owned).collect();
                let reminder = Entry { desktop_entry: Some(entry.into()), show: show.clone(), actions: vec![("show".into(), "Show".into()), ("done".into(), "Done".into())], ..unread(id, 1) };
                n.show(Note { sender: Some(":1.7".into()), ..reminder.to_note(None) });
                assert!(n.runs_own(id, "show").is_none(), "a live action goes to its sender");
                n.sender_gone(":1.7");
                let card = n.cards.iter().find(|c| c.note.id == id).unwrap();
                assert_eq!(card.note.actions, [("show".to_owned(), "Show".to_owned())]);
                assert_eq!(n.runs_of(id, "show").unwrap().2, show);
                store::flush_writes();
                let history = History::load(Some(History::path()));
                let saved = history.newest(id).unwrap();
                assert_eq!(saved.actions_now(), card.note.actions);
                assert_eq!(saved.runs_for("show"), Some(show.as_slice()));
            }
        });
    }

    fn replace_saved_banner(n: &mut Notifications, held: bool) {
        let note = Entry { desktop_entry: Some("notes".into()), actions: vec![("default".into(), String::new())], ..unread(1, 1) }.to_note(None);
        if held {
            n.holds.insert("notes".into(), Instant::now() + Duration::from_secs(3600));
        }
        n.show(Note { sender: Some(":1.2".into()), generation: 1, ..note });
        n.show(Note { transient: true, generation: 2, sender: Some(":1.2".into()), replaces: true, desktop_entry: Some("notes".into()), ..unread(1, 2).to_note(Some(Duration::from_secs(20))) });
    }

    fn expire_replacement(n: &mut Notifications) {
        n.holds.clear();
        n.release_held(Instant::now());
        assert_eq!(n.cards.len(), 1, "the history operation took the replacement");
        let card = &mut n.cards[0];
        assert!(!card.saved && card.until.is_some());
        assert_eq!(card.note.generation, 2);
        card.until = Some(Instant::now());
        n.fits.insert(None, 1);
        n.expire();
        assert_eq!(n.pending_closes, [(1, Some(2), Reason::Expired)]);
        n.pending_closes.clear();
    }

    #[test]
    fn opening_history_leaves_a_transient_replacement_to_expire() {
        with_banners(|n| {
            for held in [false, true] {
                replace_saved_banner(n, held);
                if held {
                    n.open_entry(None, 0, None);
                } else {
                    n.control(Control::Invoke(1, "default".into()));
                }
                assert!(!n.history.newest(1).unwrap().unread);
                expire_replacement(n);
            }
        });
    }

    #[test]
    fn history_pin_read_and_snooze_follow_the_selected_restored_entry() {
        use olo_kit::View as _;
        use olo_kit::lint::{Lint, drawn};
        with_banners(|_| {
            let _program = Lint::new();
            let mut n = Notifications::load(olo_kit::Proxy::new(|_| {}));
            n.show(unread(7, now_secs()).to_note(Some(Duration::from_secs(20))));
            let restored = Entry { uid: 100, summary: "Earlier".into(), ..unread(7, now_secs()) };
            n.history.put_back(vec![(0, restored)]);
            n.select(100);
            let shared = Arc::new(Mutex::new(n));
            let model = shared.clone();
            let window = olo_kit::open_window(WindowOptions::new("Notifications", 640.0, 460.0), move |cx| history::HistoryWindow::new(model, cx));
            window.update(|history, cx| {
                history.command("toggle-read", cx);
                history.command("pin", cx);
                history.command("snooze:0", cx);
            });
            drawn(&window, |_| ());
            {
                let mut n = shared.lock().unwrap();
                let earlier = &n.history.entries[0];
                assert!(earlier.pinned && earlier.snoozed() && !earlier.unread, "{earlier:?}");
                let newer = &n.history.entries[1];
                assert!(!newer.pinned && !newer.snoozed() && newer.shown && newer.unread, "{newer:?}");
                n.history.entries_mut()[0].snoozed_until = Some(now_secs());
                n.wake_snoozed();
                assert!(n.history.entries[0].unread && n.history.entries[0].snoozed_until.is_none());
                assert_eq!(n.cards.len(), 1);
                assert_eq!(n.cards[0].note.summary, "Note 7", "waking the earlier note replaced the newer banner");
            }
            window.close();
        });
    }

    #[test]
    fn reading_and_snoozing_history_leave_a_transient_replacement_alone() {
        with_banners(|n| {
            for held in [false, true] {
                replace_saved_banner(n, held);
                n.seen(&[1]);
                expire_replacement(n);
                replace_saved_banner(n, held);
                n.snooze(1, now_secs() + 3600);
                expire_replacement(n);
                assert!(n.history.newest_mut(1).unwrap().snoozed_until.take().is_some());
            }
        });
    }

    #[test]
    fn a_snooze_waking_from_history_cannot_replace_the_new_banner() {
        with_banners(|n| {
            for held in [false, true] {
                replace_saved_banner(n, held);
                n.snooze(1, now_secs());
                n.wake_snoozed();
                assert!(n.history.newest(1).is_some_and(|e| e.unread && !e.shown && !e.snoozed()));
                expire_replacement(n);
            }
        });
    }

    #[test]
    fn clearing_history_and_dismissing_a_replacement_are_separate() {
        with_banners(|n| {
            replace_saved_banner(n, false);
            n.control(Control::Dismiss(1));
            assert!(n.history.newest(1).is_none());
            expire_replacement(n);
            replace_saved_banner(n, true);
            let uid = n.history.newest(1).unwrap().uid;
            let (cleared, _, _) = n.clear_many(&[(1, uid)], true);
            assert_eq!(cleared, [1]);
            expire_replacement(n);
            replace_saved_banner(n, false);
            n.clear(1);
            assert!(n.history.newest(1).is_some_and(|e| e.unread));
            assert_eq!(n.pending_closes, [(1, Some(2), Reason::Dismissed)]);
        });
    }

    #[test]
    fn a_transient_replacement_does_not_display_the_saved_entries_pin() {
        with_banners(|n| {
            n.history.put(Entry { pinned: true, ..unread(1, 1) });
            replace_saved_banner(n, false);
            assert!(n.history.newest(1).unwrap().pinned);
            assert_eq!(n.cards[0].pin(&n.history), None);
            expire_replacement(n);
        });
    }

    // Keep the launch pending until the replacement has expired.
    type Launch = (&'static str, Vec<String>, std::sync::mpsc::Sender<()>);
    pub(super) static STARTED: std::sync::OnceLock<std::sync::mpsc::Sender<Launch>> = std::sync::OnceLock::new();

    #[test]
    fn a_retained_history_action_does_not_run_on_the_replacement() {
        with_banners(|n| {
            let (send, commands) = std::sync::mpsc::channel();
            STARTED.set(send).unwrap();
            let copy = |file: &str| vec!["--saved".to_owned(), "copy".into(), file.into(), "1-2-3".into()];
            let screenshot = |file: &str, generation| {
                let mut e = Entry { desktop_entry: Some("olo-screenshot".into()), ..unread(1, 1) };
                e.actions.push(("copy".into(), "Copy".into()));
                e.look.file = Some(file.into());
                e.look.file_id = olo_protocol::notifications::FileId::parse("1-2-3");
                e.runs.push(("copy".into(), copy(file)));
                Note { sender: Some(":1.2".into()), generation, transient: generation == 2, replaces: generation == 2, ..e.to_note(Some(Duration::from_secs(20))) }
            };
            for held in [false, true] {
                if held {
                    n.holds.insert("olo-screenshot".into(), Instant::now() + Duration::from_secs(3600));
                }
                n.show(screenshot("/old.png", 1));
                n.show(screenshot("/new.png", 2));
                n.control(Control::Invoke(1, "copy".into()));
                let (program, args, finish) = commands.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!((program, args), ("olo-screenshot", copy("/old.png")));
                assert!(!n.history.newest(1).unwrap().unread);
                expire_replacement(n);
                finish.send(()).expect("the replacement had to wait for the launch");
            }
        });
    }

    /// OTalk's Rex client quits with a note waiting. A click on its
    /// banner opens that client again at the note's pane, and so does one
    /// from History after this service has started again. If the other
    /// client runs by then, the click goes to that one, because a second
    /// client couldn't open. A note opens them with the words `olo-rex`
    /// takes and no others, and it starts no other OTalk app.
    #[test]
    fn a_click_opens_the_notes_pane_in_the_client_that_runs() {
        use zbus::zvariant::{OwnedValue, Value};
        with_banners(|n| {
            stand_in::otalk_client();
            stand_in::program("olo-rex", "");
            olo_rex_manage::serving::note_start(rex::Client::Otalk, false).unwrap();
            let client = rex::entry(rex::Client::Otalk).unwrap();
            let words = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
            let note = |id: u32, entry: &str, line: &str| {
                let hints = HashMap::from([
                    ("desktop-entry".to_owned(), OwnedValue::try_from(Value::from(entry.to_owned())).unwrap()),
                    ("suppress-sound".to_owned(), OwnedValue::from(true)),
                    ("x-olo-live-target".to_owned(), OwnedValue::from(true)),
                    ("x-olo-show".to_owned(), OwnedValue::try_from(Value::from(words(line))).unwrap()),
                ]);
                let mut note = server::note(id, false, "Olo Rex Client".into(), String::new(), "Agent finished".into(), String::new(), vec!["default".into(), "Show Pane".into()], &hints, -1);
                note.sender = Some(":1.41".into());
                note
            };
            let pane = "--focus-block 3f2a session:1 block:7";
            let in_otalk = "otalk|open|rex|rex://show?host=id%3A3f2a&session=session%3A1&block=block%3A7";
            let in_standalone = "olo-rex|--focus-block|3f2a|session:1|block:7";
            n.show(note(1, &client, pane));
            assert!(n.open_at_app(1), "the client has the click while it runs");
            n.sender_gone(":1.41");
            n.invoke(None, 1, "default".into());
            assert_eq!(stand_in::starts(), in_otalk);

            store::flush_writes();
            n.history = History::load(Some(History::path()));
            let click = |n: &mut Notifications, id: u32| {
                n.control(Control::Invoke(id, "default".into()));
                stand_in::starts()
            };
            assert_eq!(click(n, 1), in_otalk);
            let runs = olo_rex_manage::serving::Role::take(rex::Client::Standalone).unwrap().unwrap();
            assert_eq!(click(n, 1), in_standalone);
            drop(runs);
            olo_xdg::experimental::set_otalk_enabled(false);
            assert_eq!(click(n, 1), in_standalone, "OTalk is off");

            olo_xdg::experimental::set_otalk_enabled(true);
            stand_in::remove("olo-rex");
            n.show(note(2, "olo-rex", pane));
            n.sender_gone(":1.41");
            assert_eq!(click(n, 2), in_otalk, "`olo-rex` is gone");

            for (entry, line) in [
                ("olo.otalk.0123456789abcdef01234567", pane),
                (client.as_str(), "--show"),
                (client.as_str(), "--focus-block 3f2a session:1"),
                (client.as_str(), "--focus-block 3f2a session:1 --quit"),
                (client.as_str(), "open rex rex://show"),
            ] {
                assert!(note(3, entry, line).show.is_empty(), "{entry} {line}");
            }
        });
    }

    #[test]
    fn pinning_history_never_extends_an_unsaved_banner() {
        with_banners(|n| {
            replace_saved_banner(n, false);
            n.set_pinned(1, true);
            assert!(n.history.newest(1).unwrap().pinned);
            expire_replacement(n);
        });
    }

    #[test]
    fn sharing_expires_only_the_unsaved_generation_of_a_held_note() {
        with_banners(|n| {
            let note = |id, generation, transient| Note {
                sender: Some(":1.2".into()),
                generation,
                replaces: generation > 1,
                transient,
                ..Entry { desktop_entry: Some("notes".into()), ..unread(id, 1) }.to_note(None)
            };
            n.holds.insert("notes".into(), Instant::now() + Duration::from_secs(3600));
            n.show(note(1, 1, false));
            n.show(note(1, 2, true));
            n.show(note(2, 1, true));
            n.show(note(2, 2, false));
            n.show(note(3, 1, false));
            // History was off only when the replacement arrived.
            let mut settings = NotificationSettings::default();
            settings.apps.entry("Rex".into()).or_default().history = false;
            n.message(Msg::Settings { saved: false, result: Ok(settings) });
            n.show(note(3, 2, false));
            n.message(Msg::Settings { saved: false, result: Ok(NotificationSettings::default()) });
            n.screen.lock().unwrap().shared = true;
            n.holds.clear();
            n.tick();
            assert_eq!(n.pending_closes, [(1, Some(2), Reason::Expired), (3, Some(2), Reason::Expired)]);
            assert!(!n.open_at_app(1) && n.open_at_app(2));
            store::flush_writes();
            let saved = History::load(Some(History::path()));
            assert_eq!(saved.unread(), 3);
            assert!(saved.entries.iter().all(|e| !e.shown));
        });
    }

    #[test]
    fn a_replacement_during_a_share_retires_the_held_banner() {
        with_banners(|n| {
            let note = |id| Entry { desktop_entry: Some("notes".into()), ..unread(id, 1) }.to_note(None);
            n.holds.insert("notes".into(), Instant::now() + Duration::from_secs(3600));
            n.show(Note { transient: true, ..note(1) });
            n.show(Note { transient: true, ..note(2) });
            n.screen.lock().unwrap().shared = true;
            n.show(Note { replaces: true, transient: true, ..note(1) });
            n.holds.clear();
            n.tick();
            assert_eq!(n.pending_closes, [(1, None, Reason::Dismissed), (2, None, Reason::Expired)]);
            n.screen.lock().unwrap().shared = false;
            n.holds.insert("notes".into(), Instant::now() + Duration::from_secs(3600));
            n.show(Note { transient: true, ..note(3) });
            n.screen.lock().unwrap().shared = true;
            n.show(Note { replaces: true, summary: "New".into(), ..note(3) });
            n.screen.lock().unwrap().shared = false;
            n.holds.clear();
            n.tick();
            assert!(n.cards.is_empty(), "the superseded banner came back when sharing ended");
            assert!(n.history.newest(3).is_some_and(|e| e.summary == "New" && !e.shown));
        });
    }

    #[test]
    fn a_recording_reservation_keeps_restored_and_held_screenshot_pins_off_screen_after_restart() {
        with_banners(|n| {
            let shot = |id| Entry { desktop_entry: Some("olo-screenshot.desktop".into()), pinned: true, ..unread(id, 1) };
            n.history.put(shot(1));
            n.history.save();
            store::flush_writes();
            n.history = History::load(Some(History::path()));
            n.screen.lock().unwrap().reserved = true;
            n.tick();
            n.restore_banners();
            n.publish(false);
            store::flush_writes();
            let saved = History::load(Some(History::path()));
            assert!(saved.newest(1).is_some_and(|e| e.pinned && e.unread && !e.shown));
            n.screen.lock().unwrap().reserved = false;
            n.holds.insert("olo-screenshot".into(), Instant::now() + Duration::from_secs(3600));
            n.show(shot(2).to_note(None));
            n.set_pinned(2, true);
            n.screen.lock().unwrap().reserved = true;
            n.holds.clear();
            n.tick();
            assert!(n.cards.is_empty() && n.pending_closes.is_empty());
            store::flush_writes();
            let saved = History::load(Some(History::path()));
            assert!(saved.newest(2).is_some_and(|e| e.pinned && e.unread && !e.shown));
        });
    }

    #[test]
    fn a_recording_reservation_expires_visible_and_held_transient_screenshots() {
        with_banners(|n| {
            let shot = |id| Note { transient: true, desktop_entry: Some("olo-screenshot".into()), ..unread(id, 1).to_note(None) };
            n.show(shot(1));
            n.holds.insert("olo-screenshot".into(), Instant::now() + Duration::from_secs(3600));
            n.show(shot(2));
            n.screen.lock().unwrap().reserved = true;
            n.holds.clear();
            n.tick();
            assert!(n.cards.is_empty() && !n.quiet());
            assert_eq!(n.pending_closes, [(1, None, Reason::Expired), (2, None, Reason::Expired)]);
        });
    }

    #[test]
    fn enabling_sharing_quiet_mid_share_keeps_only_the_session_notice() {
        with_banners(|n| {
            NotificationSettings { while_sharing: false, ..Default::default() }.save().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let _watch = olo_kit_base::notify::settings::follow(move |result| {
                let _ = tx.send(Msg::Settings { saved: false, result });
            });
            n.message(rx.recv_timeout(Duration::from_secs(3)).unwrap());
            n.screen.lock().unwrap().shared = true;
            n.show(Note { urgent: true, ..unread(1, 1).to_note(None) });
            n.show(Note { own: true, transient: true, ..unread(2, 2).to_note(None) });
            assert_eq!(n.cards.len(), 2);
            // Restoring the default enables quiet without relying on the file timestamp changing.
            std::fs::remove_file(NotificationSettings::path()).unwrap();
            n.message(rx.recv_timeout(Duration::from_secs(3)).unwrap());
            assert_eq!(n.cards.iter().map(|c| c.note.id).collect::<Vec<_>>(), [2]);
            assert!(n.history.newest(1).is_some_and(|e| e.unread && e.live && !e.shown));
        });
    }

    /// How a chosen action is done: on a live note that says what a click shows (`x-olo-show`: Rex's,
    /// Calendar's, To-Do's, Terminal's) the click goes to its app, its activation token and its close with
    /// it, never started by the centre without them; only what a note runs of its own (`x-olo-runs`: a saved
    /// screenshot's Copy, Delete) is started by the centre, live or not; a note whose app has gone shows
    /// what it's about. A live GTK app's note kept nowhere in the History (its app's History off) is open at
    /// its app: GLib's interface reaches the app by its id, and its buttons did nothing.
    #[test]
    fn invoke_on_a_live_show_note_and_a_gtk_note_kept_nowhere() {
        // A live Rex note's click: its `x-olo-show` is for after, not its own run.
        let show = vec!["--session".to_owned(), "host".into(), "s1".into()];
        assert_eq!(server::runs_for(&[], &show, "default", None), Some(show.as_slice()), "what a click shows once its app has gone");
        let own = |key: &str| key != "default" && server::runs_for(&[("copy".into(), vec!["--saved".into()])], &show, key, None).is_some();
        assert!(!own("default"));
        assert_eq!(dispatch(true, own("default")), Dispatch::ToApp);
        assert_eq!(dispatch(false, own("default")), Dispatch::Gone);
        // A saved screenshot's Copy runs of its own, its app open or gone.
        assert!(own("copy"));
        assert_eq!((dispatch(true, own("copy")), dispatch(false, own("copy"))), (Dispatch::RunHere, Dispatch::RunHere));
        // A GTK note, History off: open at its app while GLib's registry has it.
        assert!(open_at(None, false, || true));
        assert!(!open_at(None, false, || false));
        assert_eq!(dispatch(open_at(None, false, || true), own("gtk-0")), Dispatch::ToApp);
        // Kept, as its entry says, whatever else; followed, open.
        assert!(!open_at(Some(false), true, || true) && open_at(Some(true), false, || false) && open_at(None, true, || false));
    }

    /// What an entry kept by an older build says it runs is checked again as it's read: a Screenshot click
    /// that says Delete, or an action for another file or receipt, is dropped; and a click never starts a
    /// Screenshot Delete, whatever asks (a waiting thing, an old entry), only its Open.
    #[test]
    fn an_old_entry_never_deletes_by_a_click() {
        let dir = crate::test_dir::new("notes-load-test-");
        let file = "/home/a/Pictures/screenshot1.png";
        let receipt = olo_protocol::notifications::FileId::parse("1-2-3").unwrap();
        let saved = |verb: &str| vec!["--saved".to_owned(), verb.to_owned(), file.to_owned(), "1-2-3".to_owned()];
        let mut e = Entry { desktop_entry: Some("olo-screenshot".into()), ..unread(4, 100) };
        e.look.file = Some(file.into());
        e.look.file_id = Some(receipt);
        e.show = saved("delete");
        e.runs = vec![("copy".into(), saved("copy")), ("delete".into(), saved("delete")), ("show".into(), saved("delete"))];
        let mut other = e.clone();
        other.uid = 0;
        other.id = 5;
        other.runs = vec![("copy".into(), vec!["--saved".into(), "copy".into(), "/elsewhere.png".into(), "1-2-3".into()])];
        let path = dir.path().join("history.json");
        std::fs::write(&path, serde_json::to_string(&vec![e, other]).unwrap()).unwrap();
        let h = History::load(Some(path));
        let (a, b) = (&h.entries[0], &h.entries[1]);
        assert!(a.show.is_empty(), "a click that says Delete is no click");
        assert_eq!(a.runs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["copy", "delete"], "each kept action is its own verb");
        assert!(b.runs.is_empty(), "an action for another file is dropped");
        // A click is an Open, whatever asks it.
        assert!(!show_what(Some("olo-screenshot"), &saved("delete")));
        assert!(!act_what(Some("olo-screenshot"), "default", &saved("delete")));
    }

    /// A Browser download notice read back from History keeps its Show in Tracker for its own file. The
    /// same words under another action, as a click, for another app or with a path that isn't whole are
    /// dropped, whoever wrote the file.
    #[test]
    fn a_kept_download_notice_shows_only_its_file() {
        let dir = crate::test_dir::new("notes-reveal-test-");
        let words = |path: &str| vec!["--reveal".to_owned(), path.to_owned()];
        let file = "/home/a/Downloads/chart.html";
        let kept = Entry { desktop_entry: Some("olo-browser".into()), runs: vec![("reveal".into(), words(file))], ..unread(4, 100) };
        let renamed = Entry { id: 5, uid: 0, runs: vec![("open".into(), words(file))], ..kept.clone() };
        let clicked = Entry { id: 6, uid: 0, show: words(file), runs: Vec::new(), ..kept.clone() };
        let others = Entry { id: 7, uid: 0, desktop_entry: Some("olo-terminal".into()), ..kept.clone() };
        let elsewhere = Entry { id: 8, uid: 0, runs: vec![("reveal".into(), words("/home/a/Downloads/../.ssh/id"))], ..kept.clone() };
        let path = dir.path().join("history.json");
        std::fs::write(&path, serde_json::to_string(&vec![kept, renamed, clicked, others, elsewhere]).unwrap()).unwrap();
        let h = History::load(Some(path));
        assert_eq!(h.entries[0].runs_for("reveal"), Some(&words(file)[..]));
        assert_eq!(reveals(h.entries[0].desktop_entry.as_deref(), "reveal", &h.entries[0].runs[0].1), Some(std::path::Path::new(file)));
        for e in &h.entries[1..] {
            assert!(e.runs.is_empty() && e.show.is_empty(), "note {} kept {:?} {:?}", e.id, e.runs, e.show);
        }
    }

    /// Banners waiting out their app's hold when their sender leaves the bus: one with no close box
    /// never comes up (nobody could take it down), another comes up with no buttons left to reach it,
    /// and another sender's comes up as it was.
    #[test]
    fn a_held_banner_goes_with_its_sender_or_comes_up_no_longer_open() {
        let now = Instant::now();
        let actions = || vec![("default".to_owned(), String::new()), ("later".to_owned(), "Later".to_owned())];
        let note = |id| Note { actions: actions(), ..Entry { desktop_entry: Some("test-app".into()), ..unread(id, 1) }.to_note(None) };
        let ids = |cards: &[Card]| cards.iter().map(|c| c.note.id).collect::<Vec<_>>();
        let mut holds = HashMap::from([("test-app".to_owned(), now + HOLD)]);
        let mut held = vec![Card::new(Note { transient: true, no_close: true, ..note(1) }, false), Card::new(note(2), true), Card::new(note(3), true)];
        left_by_sender(&mut held, &[1, 2]);
        assert!(release(&mut holds, &mut Captures::new(), &mut held, now).is_empty(), "let go of before the hold was over");
        let ready = release(&mut holds, &mut Captures::new(), &mut held, now + HOLD);
        assert_eq!(ids(&ready), [2, 3], "one with no close box came up after its sender left");
        assert_eq!((ready[0].note.actions.clone(), ready[1].note.actions.clone()), (Vec::new(), actions()), "buttons left to reach a sender that left");
    }

    /// After a put-away an app's new banners wait out its hold, then come up (another app's don't wait); a
    /// Screenshot banner waits out a recording from its asking on; and the waits for the screen given up on
    /// are those that have gone on too long, one timer set for the next of the rest.
    #[test]
    fn held_banners_and_late_waits() {
        let now = Instant::now();
        let note = |id, entry: &str| Entry { desktop_entry: Some(entry.into()), ..unread(id, 1) }.to_note(None);
        let ids = |cards: &[Card]| cards.iter().map(|c| c.note.id).collect::<Vec<_>>();
        let mut holds = HashMap::from([("olo-screenshot".to_owned(), now + HOLD)]);
        let mut held = vec![Card::new(note(1, "olo-screenshot.desktop"), true), Card::new(note(2, "olo-mail"), true)];
        let ready = release(&mut holds, &mut Captures::new(), &mut held, now);
        assert_eq!((ids(&ready), ids(&held)), (vec![2], vec![1]));
        let ready = release(&mut holds, &mut Captures::new(), &mut held, now + HOLD);
        assert_eq!((ids(&ready), held.len(), holds.len()), (vec![1], 0, 0), "the hold over, let go of");

        assert!(waits_out_recording(true, Some("olo-screenshot.desktop")) && waits_out_recording(true, Some("olo-screenshot")));
        assert!(!waits_out_recording(false, Some("olo-screenshot")) && !waits_out_recording(true, Some("olo-mail")) && !waits_out_recording(true, None));

        let ms = Duration::from_millis;
        let mut away = HashMap::from([(1, (now, 1, Some(()))), (2, (now, 2, None)), (3, (now + ms(300), 1, Some(())))]);
        assert_eq!(give_up_late(&mut away, now + ms(500)), (0, Some(AWAY_MOST - ms(500))));
        assert_eq!(give_up_late(&mut away, now + AWAY_MOST), (1, Some(ms(300))), "one asker told, the card's own wait gone too");
        assert_eq!(away.keys().copied().collect::<Vec<_>>(), [3]);
        assert_eq!(give_up_late(&mut away, now + AWAY_MOST + ms(300)), (1, None));
    }

    /// A card replaced in place that becomes Olo's own (Deskbar's session
    /// notice, once the service has confirmed its sender) moves ahead of
    /// the cards that aren't, as a new one of its kind is put: the banners
    /// show only the first that fit. Before, it kept its place behind them.
    #[test]
    fn a_card_that_becomes_olos_own_in_place_moves_ahead() {
        let card = |id, own| Card::new(Note { own, ..unread(id, 1).to_note(None) }, false);
        let mut cards = vec![card(1, false), card(2, false)];
        put_card(&mut cards, card(2, true));
        put_card(&mut cards, card(3, false));
        assert_eq!(cards.iter().map(|c| (c.note.id, c.note.own)).collect::<Vec<_>>(), [(2, true), (1, false), (3, false)]);
    }

    /// ClearMany removes matching unpinned notifications in one atomic Undo
    /// step, leaves pinned/snoozed/unlisted/missing entries alone, scales past
    /// the 100-step undo limit, and Undo puts every cleared notification back
    /// unread in the Inbox.
    #[test]
    fn clear_many_one_undo_step_and_pins_untouched() {
        let (mut history, mut archive) = History::load_pair(None, None);
        let mut steps = olo_kit::undo::History::default();
        let mut batches = VecDeque::new();
        let prefix = generate_batch_prefix();
        let mut seq = 0u64;

        // 105 unread notifications (101+ to prove Undo isn't exhausted),
        // plus one pinned (id 200) and one snoozed (id 201) and one newcomer (id 202).
        for id in 1..=105u32 {
            history.put(unread(id, 1000 + u64::from(id)));
        }
        history.put(Entry { pinned: true, ..unread(200, 2000) });
        history.put(Entry { snoozed_until: Some(u64::MAX), ..unread(201, 2001) });
        history.put(unread(202, 2002));
        let mut want: Vec<(u32, u64)> = (1..=105u32).map(|id| (id, history.newest(id).unwrap().uid)).collect();
        // Include pinned, snoozed, duplicate, and nonexistent IDs in the request.
        want.extend([(200, history.newest(200).unwrap().uid), (201, history.newest(201).unwrap().uid), (999, 999), (1, history.newest(1).unwrap().uid)]);

        let (cleared, batch, live, archive_changed) = clear_many_entries(&mut history, &mut archive, &mut steps, &mut batches, &prefix, &mut seq, &want, true, 5000).unwrap();
        assert_eq!(cleared.len(), 105);
        assert_eq!(live.len(), 105);
        assert!(!batch.is_empty() && archive_changed);
        // Pinned, snoozed and unlisted newcomer all stay untouched (unread & shown intact).
        let pinned = history.newest(200).unwrap();
        assert!(pinned.pinned && pinned.unread && pinned.shown && pinned.live);
        assert!(history.newest(201).unwrap().snoozed());
        assert!(history.newest(202).unwrap().unread);
        assert_eq!(history.entries.len(), 3);
        assert_eq!(archive.entries.len(), 105);
        assert_eq!(steps.undo_label(), "Undo Clear All");

        // Undo by batch id restores ALL 105 unread entries in one step and unarchives them.
        let (restored, unarchived) = undo_clear_batch(&mut history, &mut archive, &mut steps, &mut batches, &batch);
        assert_eq!(restored.len(), 105);
        assert!(unarchived);
        assert_eq!(history.entries.len(), 108);
        assert!(archive.entries.is_empty());
        assert_eq!(history.inbox(|_| vec![], Some(60)).len(), 107, "all 105 restored + pinned 200 + newcomer 202 unread in Inbox");
        let one = history.newest(1).unwrap();
        assert!(one.unread && !one.live && !one.shown);

        // Second Undo with the same batch id is idempotent and restores nothing.
        let (again, _) = undo_clear_batch(&mut history, &mut archive, &mut steps, &mut batches, &batch);
        assert!(again.is_empty());
    }

    /// Astra 2: batch ids never repeat across service restarts; a restarted
    /// instance rejects an earlier instance's batch id even on its first batch.
    #[test]
    fn batch_ids_never_repeat_across_service_restarts() {
        let (mut h1, mut a1) = History::load_pair(None, None);
        let (mut s1, mut b1, p1, mut seq1) = (olo_kit::undo::History::default(), VecDeque::new(), generate_batch_prefix(), 0u64);
        h1.put(unread(1, 100));
        let (_, batch_inst1, _, _) = clear_many_entries(&mut h1, &mut a1, &mut s1, &mut b1, &p1, &mut seq1, &[(1, 0)], false, 200).unwrap();

        // Simulated restart: fresh instance with fresh prefix and seq = 0, clearing a read entry.
        let (mut h2, mut a2) = History::load_pair(None, None);
        let (mut s2, mut b2, p2, mut seq2) = (olo_kit::undo::History::default(), VecDeque::new(), generate_batch_prefix(), 0u64);
        h2.put(Entry { unread: false, ..unread(2, 101) });
        let (_, batch_inst2, _, _) = clear_many_entries(&mut h2, &mut a2, &mut s2, &mut b2, &p2, &mut seq2, &[(2, 0)], false, 201).unwrap();

        assert_ne!(batch_inst1, batch_inst2, "batch ids must never collide across restarts");
        let (restored, _) = undo_clear_batch(&mut h2, &mut a2, &mut s2, &mut b2, &batch_inst1);
        assert!(restored.is_empty(), "old instance's batch id must not undo new instance's batch");
        assert!(h2.newest(2).is_none() && a2.newest(2).is_some());
    }

    /// Astra 3: ordered crash-safe save writes history before archive on Undo
    /// (archive before history on Clear), and `History::load_pair` deduplicates
    /// an interrupted pair so neither crash window loses or duplicates entries.
    #[test]
    fn crash_safe_save_order_and_recovery_never_loses_or_duplicates() {
        let dir = crate::test_dir::new("notif-crash-");
        let h_path = dir.path().join("history.json");
        let a_path = dir.path().join("archive.json");

        let (mut history, mut archive) = History::load_pair(Some(h_path.clone()), Some(a_path.clone()));
        let mut steps = olo_kit::undo::History::default();
        let mut batches = VecDeque::new();
        let prefix = generate_batch_prefix();
        let mut seq = 0u64;

        history.put(unread(10, 1000));
        history.put(unread(11, 1001));
        let u10 = history.newest(10).unwrap().uid;
        let u11 = history.newest(11).unwrap().uid;
        let (_, batch, _, _) = clear_many_entries(&mut history, &mut archive, &mut steps, &mut batches, &prefix, &mut seq, &[(10, u10), (11, u11)], true, 2000).unwrap();

        // Clear writes archive FIRST, then history SECOND.
        History::save_pair(&archive, &history, None);
        store::flush_writes();
        let (h_after_clear, a_after_clear) = History::load_pair(Some(h_path.clone()), Some(a_path.clone()));
        assert!(h_after_clear.entries.is_empty() && a_after_clear.entries.len() == 2);

        // Undo puts back into history FIRST, then shortens archive SECOND.
        let (restored, _) = undo_clear_batch(&mut history, &mut archive, &mut steps, &mut batches, &batch);
        assert_eq!(restored, vec![10, 11]);
        // Simulate crash strictly between first rename (history saved) and second rename (archive still has 10, 11).
        history.save();
        store::flush_writes();
        // On disk right now: BOTH history.json and archive.json contain 10 and 11 (zero loss!).
        let raw_h: Vec<Entry> = serde_json::from_str(&std::fs::read_to_string(&h_path).unwrap()).unwrap();
        let raw_a: Vec<Entry> = serde_json::from_str(&std::fs::read_to_string(&a_path).unwrap()).unwrap();
        assert_eq!((raw_h.len(), raw_a.len()), (2, 2));

        // Startup recovery deduplicates archive against history: both restored entries kept, zero duplicates!
        let (rec_h, rec_a) = History::load_pair(Some(h_path.clone()), Some(a_path.clone()));
        store::flush_writes();
        assert_eq!(rec_h.entries.iter().map(|e| e.id).collect::<Vec<_>>(), vec![10, 11]);
        assert!(rec_a.entries.is_empty(), "interrupted undo duplicate must be swept from archive on load");
    }

    /// Astra 6: Put Back on A in History followed by receipt Undo puts back
    /// ONLY B and never creates two history entries with A's ID.
    #[test]
    fn put_back_then_undo_clear_never_duplicates() {
        let (mut history, mut archive) = History::load_pair(None, None);
        let mut steps = olo_kit::undo::History::default();
        let mut batches = VecDeque::new();
        let prefix = generate_batch_prefix();
        let mut seq = 0u64;

        history.put(unread(10, 100));
        history.put(unread(11, 101));
        let u10 = history.newest(10).unwrap().uid;
        let u11 = history.newest(11).unwrap().uid;
        let (_, batch, _, _) = clear_many_entries(&mut history, &mut archive, &mut steps, &mut batches, &prefix, &mut seq, &[(10, u10), (11, u11)], true, 200).unwrap();

        // Simulate History's "Put Back" on A (id 10): moves 10 out of archive into history as read.
        let put = archive.take_out(|_, e| e.id != 10);
        for (_, mut e) in put {
            (e.archived, e.why, e.unread, e.live, e.shown) = (0, None, false, false, false);
            history.entries_mut().push(e);
        }
        assert_eq!(history.entries.len(), 1);
        assert_eq!(archive.entries.len(), 1);

        // Receipt Undo puts back ONLY B (id 11), never duplicating A (id 10).
        let (restored, _) = undo_clear_batch(&mut history, &mut archive, &mut steps, &mut batches, &batch);
        assert_eq!(restored, vec![11]);
        assert_eq!(history.entries.iter().filter(|e| e.id == 10).count(), 1, "A must not be duplicated");
        assert!(!history.newest(10).unwrap().unread, "A keeps its Put Back read state");
        assert!(history.newest(11).unwrap().unread, "B is restored unread");
        assert!(archive.entries.is_empty());
    }

    /// Astra 7: pinning a restored notification before Edit ▸ Redo Clear All
    /// protects the newly pinned entry and keeps its pin intact.
    #[test]
    fn redo_clear_all_respects_newly_pinned_and_snoozed() {
        let (mut history, mut archive) = History::load_pair(None, None);
        let mut steps = olo_kit::undo::History::default();
        let mut batches = VecDeque::new();
        let prefix = generate_batch_prefix();
        let mut seq = 0u64;

        history.put(unread(10, 100));
        history.put(unread(11, 101));
        history.put(unread(12, 102));
        let targets: Vec<_> = [10, 11, 12].into_iter().map(|id| (id, history.newest(id).unwrap().uid)).collect();
        let (_, batch, _, _) = clear_many_entries(&mut history, &mut archive, &mut steps, &mut batches, &prefix, &mut seq, &targets, true, 200).unwrap();

        // Receipt Undo restores 10, 11, 12 and puts Clear All onto History's Redo stack.
        let (restored, _) = undo_clear_batch(&mut history, &mut archive, &mut steps, &mut batches, &batch);
        assert_eq!(restored, vec![10, 11, 12]);
        assert!(steps.can_redo());

        // Pin 10 and snooze 11 before choosing Redo Clear All.
        history.newest_mut(10).unwrap().pinned = true;
        history.newest_mut(11).unwrap().snoozed_until = Some(u64::MAX);

        let step = steps.take_redo().unwrap();
        let order = apply_undo_step(&mut history, &mut archive, &mut steps, step, olo_kit::undo::Purpose::Redo, 300);
        assert_eq!(order, SaveOrder::ArchiveThenHistory);
        // Only 12 moved to archive; 10 stays pinned in history, 11 stays snoozed in history.
        assert!(history.newest(10).is_some_and(|e| e.pinned && e.unread));
        assert!(history.newest(11).is_some_and(|e| e.snoozed()));
        assert!(history.newest(12).is_none());
        assert_eq!(archive.entries.iter().map(|e| e.id).collect::<Vec<_>>(), vec![12]);
    }

    /// Astra 8: Inbox `ClearMany(unread_only = true)` skips entries marked read
    /// meanwhile and rejects a reposted notification that reused an id after
    /// withdrawal (changed `uid`), while in-place updates preserve `uid` and
    /// CLI `unread_only = false` still clears read entries.
    #[test]
    fn inbox_clear_requires_unread_and_matching_instance_while_cli_clears_read() {
        let (mut history, mut archive) = History::load_pair(None, None);
        let mut steps = olo_kit::undo::History::default();
        let mut batches = VecDeque::new();
        let prefix = generate_batch_prefix();
        let mut seq = 0u64;

        history.put(unread(17, 100));
        history.put(unread(18, 101));
        history.put(unread(19, 102));
        let u17 = history.newest(17).unwrap().uid;
        let u18 = history.newest(18).unwrap().uid;
        let u19 = history.newest(19).unwrap().uid;

        // 1. Ordinary in-place replacement of 19 preserves its `uid`.
        history.put(Entry { summary: "Updated 19".into(), ..unread(19, 105) });
        assert_eq!(history.newest(19).unwrap().uid, u19, "in-place update must preserve uid");

        // 2. Entry 17 is marked read in History before Deskbar's request is handled.
        history.set_read(17, true);

        // 3. Entry 18 is withdrawn and a brand new notification reuses id 18 via tag.
        history.take_out(|_, e| e.id != 18);
        history.put(Entry { summary: "Brand new 18".into(), ..unread(18, 110) });
        let u18_new = history.newest(18).unwrap().uid;
        assert_ne!(u18_new, u18, "withdrawal + repost must mint a new uid");

        // Deskbar's Inbox ClearMany with captured (17, u17), (18, u18), (19, u19) and unread_only = true:
        // ONLY 19 (updated in place, still unread) is cleared! 17 (read) and 18 (reposted) survive!
        let (cleared, _, _, _) = clear_many_entries(&mut history, &mut archive, &mut steps, &mut batches, &prefix, &mut seq, &[(17, u17), (18, u18), (19, u19)], true, 200).unwrap();
        assert_eq!(cleared, vec![19]);
        assert!(history.newest(17).is_some(), "read entry 17 must not be archived by Inbox clear");
        assert!(history.newest(18).is_some_and(|e| e.summary == "Brand new 18"), "reposted 18 must survive");

        // CLI explicit history clear (`unread_only = false, instance = 0`) CAN still clear read entry 17.
        let (cli_cleared, _, _, _) = clear_many_entries(&mut history, &mut archive, &mut steps, &mut batches, &prefix, &mut seq, &[(17, 0)], false, 201).unwrap();
        assert_eq!(cli_cleared, vec![17]);
    }

    /// Astra 11: unrelated History edits (e.g. deleting an archived row) do
    /// NOT invalidate Deskbar's receipt Undo batch, and UndoClear leaves the
    /// unrelated History Undo step intact.
    #[test]
    fn unrelated_history_edit_does_not_cancel_receipt_undo() {
        let (mut history, mut archive) = History::load_pair(None, None);
        let mut steps = olo_kit::undo::History::default();
        let mut batches = VecDeque::new();
        let prefix = generate_batch_prefix();
        let mut seq = 0u64;

        // Pre-existing archived row X (id 5).
        archive.archive([(unread(5, 50), store::Why::Cleared)], 60);
        history.put(unread(10, 100));
        history.put(unread(11, 101));
        let u10 = history.newest(10).unwrap().uid;
        let u11 = history.newest(11).unwrap().uid;

        let (_, batch, _, _) = clear_many_entries(&mut history, &mut archive, &mut steps, &mut batches, &prefix, &mut seq, &[(10, u10), (11, u11)], true, 200).unwrap();

        // User deletes unrelated archived row 5 in History -> becomes top History Undo step.
        let deleted = archive.take_out(|_, e| e.id != 5);
        steps.done("Delete", Gone::Deleted(deleted));
        assert_eq!(steps.undo_label(), "Undo Delete");

        // Deskbar receipt Undo STILL succeeds and restores 10 and 11, leaving History's "Undo Delete" on top!
        let (restored, _) = undo_clear_batch(&mut history, &mut archive, &mut steps, &mut batches, &batch);
        assert_eq!(restored, vec![10, 11]);
        assert!(history.newest(10).is_some() && history.newest(11).is_some());
        assert_eq!(steps.undo_label(), "Undo Delete", "unrelated History undo step must stay intact");
    }

    /// Astra 16 & 23: service-door test over a real peer-to-peer D-Bus
    /// connection exercising the actual `Controls` interface, CLI dispatcher,
    /// Deskbar-style `ClearMany` + `UndoClear`, and `MAX_CLEAR_MANY` ingress cap.
    #[test]
    fn service_door_clear_many_undo_cli_and_ingress_bound() {
        let (server_sock, client_sock) = std::os::unix::net::UnixStream::pair().unwrap();
        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (mut history, archive) = History::load_pair(None, None);
        history.put(unread(17, 100));
        history.put(unread(18, 101));
        history.put(unread(19, 102));
        history.put(Entry { pinned: true, ..unread(20, 103) });
        let u17 = history.newest(17).unwrap().uid;
        let u18 = history.newest(18).unwrap().uid;

        let state = Arc::new(Mutex::new((history, archive, olo_kit::undo::History::default(), VecDeque::new(), generate_batch_prefix(), 0u64)));
        let calls_srv = calls.clone();
        let state_srv = state.clone();
        let controls = server::Controls::new(
            Arc::new(Mutex::new("{}".into())),
            Arc::new(Mutex::new("{}".into())),
            Arc::new(move |msg| match msg {
                In::Control(Control::Dismiss(id), done) => {
                    calls_srv.lock().unwrap().push(format!("Dismiss:{id}"));
                    if let Some(d) = done {
                        let _ = d.send(());
                    }
                }
                In::ClearMany { targets, unread_only, reply } => {
                    calls_srv.lock().unwrap().push(format!("ClearMany:{unread_only}:{}", targets.len()));
                    let mut g = state_srv.lock().unwrap();
                    let (ref mut h, ref mut a, ref mut st, ref mut batches, ref prefix, ref mut seq) = *g;
                    let out = clear_many_entries(h, a, st, batches, prefix, seq, &targets, unread_only, 500).map_or_else(|| (Vec::new(), String::new(), None), |(c, b, _, _)| (c, b, None));
                    let _ = reply.send(out);
                }
                In::UndoClear { batch, reply } => {
                    calls_srv.lock().unwrap().push(format!("UndoClear:{batch}"));
                    let mut g = state_srv.lock().unwrap();
                    let (ref mut h, ref mut a, ref mut st, ref mut batches, ..) = *g;
                    let (restored, _) = undo_clear_batch(h, a, st, batches, &batch);
                    let _ = reply.send((restored, None));
                }
                In::Control(_, Some(d)) => {
                    let _ = d.send(());
                }
                _ => {}
            }),
        );

        let guid = zbus::Guid::generate();
        let server_thread = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(server_sock).server(guid).unwrap().p2p().serve_at(server::CONTROL_PATH, controls).unwrap().build().unwrap()
        });
        let client = zbus::blocking::connection::Builder::async_io_unix_stream(client_sock).p2p().method_timeout(Duration::from_secs(5)).build().unwrap();
        let _server_conn = server_thread.join().unwrap();

        // 1. Oversized ClearMany (> MAX_CLEAR_MANY) is rejected at bus ingress before reaching UI!
        let oversized: Vec<(u32, u64)> = (0..=server::MAX_CLEAR_MANY as u32).map(|i| (i, 0)).collect();
        let err = server::call_on(&client, None, "ClearMany", &(oversized, false)).unwrap_err();
        assert!(err.to_string().contains("InvalidArgs"), "expected InvalidArgs, got {err}");
        assert!(calls.lock().unwrap().is_empty(), "oversized request must not reach UI");

        // 2. Deskbar Inbox ClearAll sends ONE ClearMany([(17, u17), (18, u18)], true), ZERO Dismiss.
        let reply = server::call_on(&client, None, "ClearMany", &(vec![(17u32, u17), (18u32, u18)], true)).unwrap();
        let (cleared, batch): (Vec<u32>, String) = reply.body().deserialize().unwrap();
        assert_eq!(cleared, vec![17, 18]);
        assert!(!batch.is_empty());
        assert_eq!(*calls.lock().unwrap(), vec!["ClearMany:true:2"]);
        // Untargeted 19 and pinned 20 survived!
        assert!(state.lock().unwrap().0.newest(19).is_some() && state.lock().unwrap().0.newest(20).is_some());

        // 3. One UndoClear(batch) restores both 17 and 18 while keeping 19 and 20 intact.
        let undo_reply = server::call_on(&client, None, "UndoClear", &(batch.clone(),)).unwrap();
        let restored: Vec<u32> = undo_reply.body().deserialize().unwrap();
        assert_eq!(restored, vec![17, 18]);
        assert!(state.lock().unwrap().0.newest(17).is_some() && state.lock().unwrap().0.newest(18).is_some() && state.lock().unwrap().0.newest(19).is_some());

        // 4. CLI `--clear 17 18` sends ONE ClearMany (never two Dismiss) and exits 0.
        calls.lock().unwrap().clear();
        let code = cli::run_on(&client, None, &["--clear".into(), "17".into(), "18".into()]);
        assert_eq!(code, std::process::ExitCode::SUCCESS);
        assert_eq!(*calls.lock().unwrap(), vec!["ClearMany:false:2"]);

        // 5. CLI `--clear 20 999` (pinned + missing) clears 0 and exits non-zero (Astra 22).
        let fail_code = cli::run_on(&client, None, &["--clear".into(), "20".into(), "999".into()]);
        assert_eq!(fail_code, std::process::ExitCode::FAILURE);
    }

    /// Set in the copy of the test below that runs as `olo-airplay`.
    const AS_A_PLAY: &str = "OLO_NOTIFICATIONS_TEST_AS_A_PLAY";

    /// A screen shown live on an AirPlay receiver quiets the banners as a
    /// share does, and so does a talk given from this one (Viewer's
    /// Present); a film played on a receiver doesn't. A play counts only
    /// while the process it names is an `olo-airplay`, so the test runs
    /// again as one: started through a link of that name (a process is
    /// named after the path it was started by), in a runtime folder of
    /// its own, it writes plays naming itself there and reads what the
    /// centre reads.
    #[test]
    fn a_screen_shown_on_airplay_counts_as_shared() {
        const NAME: &str = "tests::a_screen_shown_on_airplay_counts_as_shared";
        if std::env::var_os(AS_A_PLAY).is_some() {
            let play = |live: bool| olo_protocol::airplay::Playing {
                pid: std::process::id(),
                receiver: "Meeting Room".into(),
                speaks: Default::default(),
                receiver_id: String::new(),
                title: if live { "Built-in Display" } else { "Holiday.mp4" }.into(),
                path: None,
                state: if live { "showing" } else { "playing" }.into(),
                position: None,
                duration: None,
                rate: 1.0,
                as_of: 0,
                started: 1,
                screen: None,
                live,
                source: None,
            };
            assert!(!ScreenNow::default().read().shared, "nothing is shared or shown yet");
            // A talk's slides are on a projector, for as long as it lasts.
            olo_protocol::presenting::begin("Talk.md").expect("say a talk is under way");
            assert!(ScreenNow::default().read().shared, "a talk given from this screen is");
            olo_protocol::presenting::end();
            assert!(!ScreenNow::default().read().shared, "a talk that is over isn't");
            play(false).write().expect("write the film's play");
            assert!(!ScreenNow::default().read().shared, "a film playing on a receiver isn't a share");
            let mut agent = serde_json::to_value(play(true)).unwrap();
            agent["source"] = "agent-screen".into();
            std::fs::write(olo_protocol::airplay::path_of(std::process::id()), serde_json::to_vec(&agent).unwrap()).unwrap();
            assert!(!ScreenNow::default().read().shared, "an Agent Screen doesn't show the desktop");
            agent.as_object_mut().unwrap().remove("source");
            std::fs::write(olo_protocol::airplay::path_of(std::process::id()), serde_json::to_vec(&agent).unwrap()).unwrap();
            assert!(ScreenNow::default().read().shared, "an older play can be sharing the desktop");
            play(true).write().expect("write the live show's play");
            assert!(ScreenNow::default().read().shared, "a screen shown live on a receiver is");
            // A FIFO left among the plays is skipped, not waited on: the
            // centre reads the folder as each notification comes.
            use std::os::unix::ffi::OsStrExt as _;
            let fifo = std::ffi::CString::new(olo_protocol::airplay::dir().join("stray.json").as_os_str().as_bytes()).expect("the FIFO's path");
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "make a FIFO among the plays");
            assert!(ScreenNow::default().read().shared, "a screen shown live on a receiver is, a FIFO beside its play");
            // A title as long as the command line allows, written as
            // olo-airplay writes it: still a play, read in full.
            let long = olo_protocol::airplay::Playing { title: "\"".repeat(33_000), ..play(true) };
            long.write().expect("write the play with a long title");
            assert!(ScreenNow::default().read().shared, "a screen shown live under a long title is");
            assert!(olo_protocol::airplay::all().iter().any(|p| p.title == long.title), "the play with a long title is read");
            // A file over the limit is skipped, though it says it plays.
            let mut over = serde_json::to_vec(&play(true)).expect("the play, in JSON");
            over.resize(8 * 1024 * 1024 + 1, b' ');
            std::fs::write(olo_protocol::airplay::path_of(std::process::id()), over).expect("write a play over the limit");
            assert!(!ScreenNow::default().read().shared, "a play's file over the limit is skipped");
            return;
        }
        let dir = tempfile::tempdir().expect("a runtime folder");
        let named = dir.path().join("olo-airplay");
        std::os::unix::fs::symlink(std::env::current_exe().expect("this test's program"), &named).expect("link it as olo-airplay");
        let mut child = std::process::Command::new(&named)
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(AS_A_PLAY, "1")
            .env("XDG_RUNTIME_DIR", dir.path())
            .env_remove("OLO_AIRPLAY_DIR")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("run the test as olo-airplay");
        // Its output, read to the end on threads of their own, then its
        // exit, both waited for no longer than the hang guard. The exit is
        // waited for without reaping the copy (`WNOWAIT`), so that its
        // number stays its own until `child.wait()` below.
        const HANG_GUARD: Duration = Duration::from_secs(75);
        let (mut out, mut err) = (child.stdout.take().expect("its output"), child.stderr.take().expect("its errors"));
        let pid = child.id();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let errors = std::thread::spawn(move || {
                let mut said = Vec::new();
                let _ = err.read_to_end(&mut said);
                said
            });
            let mut said = Vec::new();
            let _ = out.read_to_end(&mut said);
            said.extend(errors.join().unwrap_or_default());
            // SAFETY: siginfo_t is plain data, all zeros a valid value.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            while unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) } == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            }
            let _ = tx.send(said);
        });
        let said = rx.recv_timeout(HANG_GUARD);
        if said.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().expect("the test as olo-airplay, ended");
        let said = String::from_utf8_lossy(&said.unwrap_or_else(|_| panic!("the test as olo-airplay didn't end within {HANG_GUARD:?}"))).into_owned();
        assert!(status.success() && said.contains("1 passed"), "the test as olo-airplay:\n{said}");
    }
}
