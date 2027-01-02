//! A film playing on a receiver, AirPlay's or a Chromecast (`olo-airplay
//! play`), or a window, a display, a workspace or an agent screen shown
//! live on one (`olo-airplay show`, [`Shown`]): each is a process, and
//! says how it goes in a file of its own,
//! `$XDG_RUNTIME_DIR/olo-state/airplay/<pid>.json` (or `$OLO_AIRPLAY_DIR/<pid>.json`
//! in a private session), there while it plays and
//! written again when what it's doing changes: for Deskbar's tray (which
//! follows the folder), `olo-airplay playing|stop|pause|resume`, and
//! agents. A play is the session's, not a display's: the receiver is in
//! the room, whoever asked.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Which screen's notifications could appear in a live show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LiveSource {
    Desktop,
    AgentScreen,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Playing {
    pub pid: u32,
    /// The receiver's name.
    pub receiver: String,
    /// What it speaks: a television may be there both ways under one name.
    #[serde(default, skip_serializing_if = "Speaks::is_airplay")]
    pub speaks: Speaks,
    /// Its id, which tells two of one name apart; for one reached by an
    /// address (`--at`) that hasn't proved an id, the address as it was
    /// given, so it isn't taken for one kept by its name. Empty: it says
    /// none, or an older Olo wrote this.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub receiver_id: String,
    /// What plays: the file's name, or its address on the web.
    pub title: String,
    /// The file, where it is one on this computer.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// "loading", "playing" or "paused"; a screen shown live, "showing"
    /// or "paused" ([`Playing::live`]).
    pub state: String,
    /// Where in the film it was, in seconds, when `as_of` (milliseconds
    /// since the epoch) was: a receiver says where it is when that
    /// changes, not as it goes ([`Playing::position_now`]).
    #[serde(default)]
    pub position: Option<f64>,
    #[serde(default)]
    pub duration: Option<f64>,
    /// How fast it plays (1: as filmed).
    #[serde(default)]
    pub rate: f64,
    #[serde(default)]
    pub as_of: u64,
    /// When it was asked for, in seconds since the epoch.
    pub started: u64,
    /// The receiver's screen in pixels, while a screen is shown there
    /// live: what a window of that size loses nothing by.
    #[serde(default)]
    pub screen: Option<(u32, u32)>,
    /// A screen shown live (`olo-airplay show`), not a film: no place in
    /// it, nothing to seek.
    #[serde(default)]
    pub live: bool,
    /// Earlier senders omitted this. A live show without it can include
    /// the desktop, even if its title happens to name an Agent Screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<LiveSource>,
}

impl Playing {
    pub fn shares_desktop(&self) -> bool {
        self.live && self.source != Some(LiveSource::AgentScreen)
    }

    pub fn paused(&self) -> bool {
        self.state == "paused"
    }

    /// Where in the film it is by now.
    pub fn position_now(&self) -> Option<f64> {
        let at = self.position?;
        let at = if self.state == "playing" && self.as_of > 0 { at + now_ms().saturating_sub(self.as_of) as f64 / 1000.0 * self.rate } else { at };
        Some(self.duration.map_or(at, |all| at.min(all)))
    }

    /// Kept (whole or not at all) where the others find it.
    pub fn write(&self) -> std::io::Result<()> {
        olo_xdg::replace_file(&path_of(self.pid), &serde_json::to_vec(self)?)
    }
}

/// Retire only the status this process published for this play.
pub fn unpublish(pid: u32, started: u64) {
    let path = path_of(pid);
    if read_play(&path).is_some_and(|p| p.pid == pid && p.started == started) {
        let _ = std::fs::remove_file(path);
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The folder the plays are said in (followed by inotify: a play coming,
/// changing and going are each a change in it).
pub fn dir() -> PathBuf {
    // (A test's plays, to a receiver of its own, are said in a folder of
    // its own: the runtime folder is the person's too, and their Deskbar
    // would show them.)
    if let Some(own) = crate::runtime::absolute_dir("OLO_AIRPLAY_DIR") {
        return own;
    }
    crate::runtime::state_dir().join("airplay")
}

pub fn path_of(pid: u32) -> PathBuf {
    dir().join(format!("{pid}.json"))
}

/// The plays going (their processes alive), the earliest first.
pub fn all() -> Vec<Playing> {
    let Ok(entries) = std::fs::read_dir(dir()) else { return Vec::new() };
    let mut all: Vec<Playing> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| read_play(&e.path()))
        .filter(|p| alive(p.pid))
        .collect();
    all.sort_by_key(|p| (p.started, p.pid));
    all
}

/// One play's file, if it is a regular file no larger than a play could
/// be. Anything else in the folder (a FIFO, a link, a device) is skipped
/// without waiting on it: Notifications reads the folder as each
/// notification comes. A play is a few hundred bytes, but olo-airplay
/// writes a title from its command line as given: one argument (128 KiB
/// with 4 KiB pages, 512 KiB with 16 KiB pages), escaped in JSON, fits.
fn read_play(path: &Path) -> Option<Playing> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt as _;
    const LIMIT: u64 = 8 * 1024 * 1024;
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// Whether this process is a play (and not gone, nor another that has
/// its number since): what is signalled, and what counts as playing.
pub fn alive(pid: u32) -> bool {
    std::fs::read_to_string(Path::new(&format!("/proc/{pid}/comm"))).is_ok_and(|name| name.trim() == "olo-airplay")
}

/// The plays on the receiver of this name, or the start of it, in any
/// case (all of them, for no name).
pub fn on(receiver: &str) -> Vec<Playing> {
    let wanted = receiver.to_lowercase();
    all().into_iter().filter(|p| p.receiver.to_lowercase().starts_with(&wanted)).collect()
}

/// Where the pairings are kept (`olo_airplay::kept`: each receiver
/// paired with, and the keys that prove each side to the other). Only
/// the person reads it.
pub fn pairings_path() -> PathBuf {
    olo_xdg::state_dir().join("airplay/pairings.json")
}

/// What a receiver speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speaks {
    #[default]
    AirPlay,
    /// Google Cast: a Chromecast, or a television or speaker with it
    /// built in.
    Cast,
}

impl Speaks {
    pub fn is_airplay(&self) -> bool {
        *self == Speaks::AirPlay
    }
}

/// Before a Chromecast's name, where that has to say which it is (one
/// added by its address has no id here): `cast:Den`. What follows is a
/// name, whatever it looks like, and never another's id.
pub const CAST_NAME: &str = "cast:";

/// What names a receiver to `olo-airplay --on`, as it's kept: its id, or
/// (it's kept without one) its name, whole. It names that one and no
/// other, for as long as it's kept so.
pub fn key_of(speaks: Speaks, device_id: &str, name: &str) -> String {
    match (device_id, speaks) {
        ("", Speaks::AirPlay) => name.to_owned(),
        ("", Speaks::Cast) => format!("{CAST_NAME}{name}"),
        (id, _) => id.to_owned(),
    }
}

/// A receiver paired with (a Chromecast, which has no pairing: added),
/// as a menu names it. Its keys aren't kept here: they're only looked at
/// to tell which it speaks, where the file doesn't say.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(try_from = "Written")]
pub struct Paired {
    /// Its id as it announces it: the same whatever it's renamed to.
    pub device_id: String,
    pub name: String,
    pub speaks: Speaks,
}

/// One as the file has it, for all that read it (`olo_airplay::kept`
/// writes it).
#[derive(Serialize, Deserialize)]
pub struct Written {
    pub device_id: String,
    /// (An older Olo kept a name as the receiver gave it: [`legible`].)
    pub name: String,
    /// The keys of a pairing, or an empty text: a Chromecast has none. An
    /// Olo from before Chromecasts reads the whole file only if every
    /// receiver in it has this, and would forget them all. None: the
    /// entry has lost it.
    #[serde(default)]
    pub credentials: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaks: Option<Speaks>,
}

impl Written {
    /// What it speaks: what it says. One that doesn't say was written by
    /// an Olo from before Chromecasts, which leaves out what it doesn't
    /// know. It's a Chromecast if it's there without keys, as only that
    /// is written so; a pairing that has lost its keys is a pairing.
    pub fn speaks(&self) -> Speaks {
        self.speaks.unwrap_or(if self.credentials.as_deref() == Some("") { Speaks::Cast } else { Speaks::AirPlay })
    }
}

/// Without a receiver key or an advertised ID, only an explicit
/// address can select this older pairing. A name can belong to any TV.
pub fn address_only(speaks: Speaks, device_id: &str, credentials: &str) -> bool {
    speaks.is_airplay() && device_id.is_empty() && credentials.trim_start().starts_with("older::")
}

impl TryFrom<Written> for Paired {
    type Error = &'static str;

    fn try_from(w: Written) -> Result<Paired, Self::Error> {
        let speaks = w.speaks();
        if address_only(speaks, &w.device_id, w.credentials.as_deref().unwrap_or_default()) {
            return Err("this pairing needs a receiver address");
        }
        Ok(Paired { speaks, name: legible(&w.name), device_id: w.device_id })
    }
}

impl Paired {
    /// What names it to `olo-airplay` ([`key_of`]).
    pub fn key(&self) -> String {
        key_of(self.speaks, &self.device_id, &self.name)
    }

    /// Match an ID first. The name alone works for pairings without
    /// an ID because [`paired`] leaves out address-only entries.
    pub fn is(&self, speaks: Speaks, device_id: &str, name: &str) -> bool {
        self.speaks == speaks && if self.device_id.is_empty() { self.name == name } else { self.device_id.eq_ignore_ascii_case(device_id) }
    }

    /// What a menu calls it among `all` of them: its name, and what tells
    /// it from another of that name. That is which of the two it is where
    /// a television is there both ways (many speak AirPlay and Cast), and
    /// the end of its id where another speaks the same: "Den
    /// (Chromecast)", "Living Room (3F2A)", "Den (Chromecast 3F2A)".
    pub fn label(&self, all: &[Paired]) -> String {
        let of_its_name = || all.iter().filter(|p| p.name == self.name);
        let both_ways = of_its_name().any(|p| p.speaks != self.speaks).then(|| if self.speaks.is_airplay() { "AirPlay" } else { "Chromecast" }.to_owned());
        let others = of_its_name().filter(|p| p.speaks == self.speaks && p.device_id != self.device_id);
        let end = distinct_ending(&self.device_id, others.map(|p| p.device_id.as_str())).filter(|id| !id.is_empty());
        let more: Vec<String> = [both_ways, end].into_iter().flatten().collect();
        if more.is_empty() { self.name.clone() } else { format!("{} ({})", self.name, more.join(" ")) }
    }
}

/// The end of a receiver's id, which tells two of one name apart: its last
/// four characters, in capitals and without colons. None: it has no id.
pub fn ending(device_id: &str) -> Option<String> {
    let id = reversed_id(device_id);
    (!id.is_empty()).then(|| id.iter().take(4).rev().collect())
}

fn reversed_id(id: &str) -> Vec<char> {
    legible(id).to_uppercase().chars().rev().filter(|c| *c != ':').collect()
}

/// The suffix that distinguishes this receiver from others of the same
/// name and protocol. None means it has no peers. An empty suffix means
/// it has peers but no ID, so a name alone still can't identify it.
pub fn distinct_ending<'a>(device_id: &str, others: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut others = others.peekable();
    others.peek()?;
    let id = reversed_id(device_id);
    let mut keep = 4;
    for other in others {
        let other = reversed_id(other);
        if id == other {
            // Removing colons or changing case can erase the only difference.
            return Some(legible(device_id));
        }
        let shared = id.iter().zip(&other).take_while(|(a, b)| a == b).count();
        keep = keep.max(shared + 1);
    }
    Some(id.iter().take(keep).rev().collect())
}

/// What a receiver says of itself or answers, for a person to read,
/// without its control characters and those that turn the writing's
/// direction round: whoever is on the network can call a receiver
/// anything, a terminal obeys an escape sequence in a name, and an
/// override makes a name read as another.
pub fn legible(said: &str) -> String {
    said.chars().filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).collect()
}

/// The receivers paired with, by name (those of one name by what they
/// speak, then by id): what "Play On" lists. Read from the file as it is
/// (a small one), no network asked.
pub fn paired() -> Vec<Paired> {
    std::fs::read(pairings_path()).map(|bytes| for_menus(&bytes)).unwrap_or_default()
}

fn for_menus(bytes: &[u8]) -> Vec<Paired> {
    let written: Vec<Written> = serde_json::from_slice(bytes).unwrap_or_default();
    let mut all: Vec<_> = written.into_iter().filter_map(|w| Paired::try_from(w).ok()).collect();
    all.sort_by_cached_key(|p| (p.name.to_lowercase(), !p.speaks.is_airplay(), p.device_id.clone()));
    all
}

/// One word for a shell, whatever is in it.
fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The command that plays `what` (a file's path, or an address on the
/// web) on `receiver` ([`Paired::key`]) and tells the person if it
/// couldn't: what an app's "Play On" runs.
pub fn play_command(receiver: &str, what: &str) -> String {
    format!("olo-airplay play --notify --on {} {}", quoted(receiver), quoted(what))
}

/// Start playing `what` on `receiver`: a process of its own
/// (`olo-airplay play`), which outlives the window that asked, shows in
/// Deskbar's tray while it plays, and tells the person in a notification
/// if the receiver wouldn't play it.
pub fn play_on(receiver: &str, what: &str) -> std::io::Result<()> {
    olo_xdg::spawn_detached(&play_command(receiver, what))
}

/// What is shown live on a receiver (`olo-airplay show`).
#[derive(Debug, Clone, PartialEq)]
pub enum Shown {
    /// A window, by its id (`WindowInfo::id`), named by its title.
    Window { id: u64, title: String },
    /// A display, by its connector (None: the first), as it shows.
    Display { name: Option<String>, title: String },
    /// One of a display's workspaces (by its index from 0), whether it's
    /// the one showing there or not.
    Workspace { display: Option<String>, index: u32, title: String },
    /// An agent screen, by its name.
    Screen { name: String },
}

impl Shown {
    /// Window `id`, named by `title`, or by `private_name` (“Private
    /// window” in the person's words) when the window is private
    /// ([`crate::WindowInfo::private`]). A private window's title is
    /// kept off the command line and out of `olo-airplay`'s status file,
    /// which Deskbar's tray reads.
    pub fn window(id: u64, title: &str, private: bool, private_name: &str) -> Shown {
        Shown::Window { id, title: if private { private_name } else { title }.to_owned() }
    }
}

/// The command that shows `what` on `receiver` ([`Paired::key`]), with its
/// sound (there and not here), and tells the person if it couldn't: what
/// "Show on TV" runs.
pub fn show_command(receiver: &str, what: &Shown) -> String {
    let mut c = format!("olo-airplay show --notify --on {}", quoted(receiver));
    let titled = |c: &mut String, title: &str| {
        if !title.is_empty() {
            c.push_str(&format!(" --title {}", quoted(title)));
        }
    };
    match what {
        Shown::Window { id, title } => {
            c.push_str(&format!(" --window {id}"));
            titled(&mut c, title);
        }
        Shown::Display { name, title } => {
            if let Some(name) = name {
                c.push_str(&format!(" --display {}", quoted(name)));
            }
            titled(&mut c, title);
        }
        Shown::Workspace { display, index, title } => {
            // (On the command line from 1, as `olo-screen give` has it.)
            c.push_str(&format!(" --workspace {}", index + 1));
            if let Some(name) = display {
                c.push_str(&format!(" --display {}", quoted(name)));
            }
            titled(&mut c, title);
        }
        Shown::Screen { name } => c.push_str(&format!(" --screen {}", quoted(name))),
    }
    c
}

/// The same on the one that announces `id`, of those that `receiver` can
/// be: one that's kept by its name alone can be any that has that name.
/// An empty one is said too: it's the one that announces none.
pub fn show_command_by_id(receiver: &str, id: &str, what: &Shown) -> String {
    format!("{} --id {}", show_command(receiver, what), quoted(id))
}

/// Start showing `what` on `receiver`: a process of its own, in Deskbar's
/// tray while it shows (Pause, Stop), which tells the person in a
/// notification if it couldn't.
pub fn show_on(receiver: &str, what: &Shown) -> std::io::Result<()> {
    olo_xdg::spawn_detached(&show_command(receiver, what))
}

/// A menu item's command for a receiver (its [`Paired::key`] after it),
/// and for the receivers' preferences (pairing one): what `Menu::airplay`
/// gives its items.
pub const MENU_COMMAND: &str = "airplay-on:";
pub const SETTINGS_COMMAND: &str = "airplay-settings";

/// The receiver a menu's command names: Some(Some(KEY)), Some(None) for
/// the receivers' preferences; None if it isn't one of these.
pub fn menu_command(command: &str) -> Option<Option<&str>> {
    if command == SETTINGS_COMMAND {
        return Some(None);
    }
    command.strip_prefix(MENU_COMMAND).filter(|k| !k.is_empty()).map(Some)
}

/// Open Preferences ▸ AirPlay & Chromecast (to pair with a receiver).
pub fn open_settings() -> std::io::Result<()> {
    olo_xdg::spawn_detached("olo-preferences airplay")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_on_omits_only_the_address_only_pairing() {
        assert!(serde_json::from_str::<Paired>(r#"{"device_id":"","name":"Den","credentials":"older::00:00"}"#).is_err());
        let menus = for_menus(
            br#"[
            {"device_id":"","name":"Den","credentials":"older::00:00"},
            {"device_id":"AA","name":"Hall","credentials":"older::00:00"},
            {"device_id":"","name":"TV","credentials":"older:01:00:00"},
            {"device_id":"","name":"Study","credentials":"aa:bb:cc:dd"},
            {"device_id":"","name":"Cast","credentials":""}
        ]"#,
        );
        assert_eq!(menus.iter().map(Paired::key).collect::<Vec<_>>(), ["cast:Cast", "AA", "Study", "TV"]);
        assert!(menus[1].is(Speaks::AirPlay, "aa", "New name"));
        assert!(!menus[1].is(Speaks::AirPlay, "bb", "Hall"));
        assert!(menus[2].is(Speaks::AirPlay, "bb", "Study"));
    }

    #[test]
    fn a_play_asked_for_in_words_a_shell_takes() {
        assert_eq!(play_command("AA:BB:CC:DD:EE:FF", "/home/me/Films/A film.mp4"), "olo-airplay play --notify --on 'AA:BB:CC:DD:EE:FF' '/home/me/Films/A film.mp4'");
        assert_eq!(play_command("Ben's Room", "it's.mp4"), r"olo-airplay play --notify --on 'Ben'\''s Room' 'it'\''s.mp4'");
        let p = Paired { name: "Den".into(), ..Paired::default() };
        assert_eq!((p.key(), Paired { device_id: "AA".into(), ..p.clone() }.key()), ("Den".into(), "AA".into()));
        assert_eq!(Paired { speaks: Speaks::Cast, ..p }.key(), "cast:Den");
        // The pairings' file, read for its names: the keys in it aren't.
        // One kept before Chromecasts were is AirPlay's.
        let read: Vec<Paired> =
            serde_json::from_str(r#"[{"device_id":"AA:BB","name":"Front Room","credentials":"aa:bb:cc:dd"},{"device_id":"0123abcd","name":"Den","credentials":"","speaks":"cast"}]"#).unwrap();
        assert_eq!(read, [Paired { device_id: "AA:BB".into(), name: "Front Room".into(), speaks: Speaks::AirPlay }, Paired { device_id: "0123abcd".into(), name: "Den".into(), speaks: Speaks::Cast }]);
        // One that has lost its keys is what it was; one that never had
        // any, in a file that an older Olo wrote since, is a Chromecast.
        let one = |more: &str| serde_json::from_str::<Paired>(&format!(r#"{{"device_id":"0123abcd","name":"Den"{more}}}"#)).unwrap();
        for lost in ["", r#","speaks":"airplay""#, r#","speaks":"airplay","credentials":"""#] {
            assert_eq!(one(lost).speaks, Speaks::AirPlay, "{lost}");
        }
        assert_eq!(one(r#","speaks":"cast""#).speaks, Speaks::Cast);
        let read = one(r#","credentials":"""#);
        assert_eq!(read.speaks, Speaks::Cast);
        assert!(read.is(Speaks::Cast, "0123ABCD", "Another") && !read.is(Speaks::AirPlay, "0123abcd", "Den") && !read.is(Speaks::Cast, "", "Den"));
    }

    #[test]
    fn a_television_there_both_ways_is_told_apart() {
        let of = |name: &str, speaks| Paired { device_id: format!("{name}{speaks:?}"), name: name.into(), speaks };
        let all = [of("Den", Speaks::AirPlay), of("Den", Speaks::Cast), of("Kitchen", Speaks::Cast)];
        assert_eq!(all.iter().map(|p| p.label(&all)).collect::<Vec<_>>(), ["Den (AirPlay)", "Den (Chromecast)", "Kitchen"]);
    }

    /// Two of one name that speak the same are told apart by their ids,
    /// and one kept without an id by having none said.
    #[test]
    fn two_of_one_name_are_told_apart() {
        let of = |id: &str, name: &str, speaks| Paired { device_id: id.into(), name: name.into(), speaks };
        let labels = |all: &[Paired]| all.iter().map(|p| p.label(all)).collect::<Vec<_>>();
        let (one, other) = (of("c4d1e07a9b3f3f2a", "Living Room", Speaks::Cast), of("02:00:00:00:81:C0", "Living Room", Speaks::Cast));
        assert_eq!(labels(&[one.clone(), other.clone(), of("", "Living Room", Speaks::Cast)]), ["Living Room (3F2A)", "Living Room (81C0)", "Living Room"]);
        assert_eq!(labels(&[of("AA:BB", "Living Room", Speaks::AirPlay), one, other]), ["Living Room (AirPlay)", "Living Room (Chromecast 3F2A)", "Living Room (Chromecast 81C0)"]);
        let cast = |id| of(id, "Den", Speaks::Cast);
        assert_eq!(labels(&["30:12:34", "a01234", "5678", ""].map(cast)), ["Den (301234)", "Den (A01234)", "Den (5678)", "Den"]);
        assert_eq!(labels(&["AA:12:34", "AA1234", "ß1234", "SS1234"].map(cast)), ["Den (AA:12:34)", "Den (AA1234)", "Den (ß1234)", "Den (SS1234)"]);
    }

    /// What drives a terminal or turns a name round is left out of it. A
    /// family's emoji, joined by a character that doesn't show, is whole.
    #[test]
    fn a_name_reads_as_it_is_written() {
        let read: Paired = serde_json::from_str(r#"{"device_id":"1","name":"Den\u001b[2J \u202e\u2066moordeB\u2069 👨\u200d👧","credentials":""}"#).unwrap();
        assert_eq!(read.name, "Den[2J moordeB 👨\u{200d}👧");
    }

    #[test]
    fn a_showing_asked_for_in_words_and_menus() {
        let on = "AA:BB:CC:DD:EE:FF";
        assert_eq!(show_command(on, &Shown::window(42, "Ben's notes", false, "Private window")), r"olo-airplay show --notify --on 'AA:BB:CC:DD:EE:FF' --window 42 --title 'Ben'\''s notes'");
        assert_eq!(show_command(on, &Shown::window(42, "Ben's notes", true, "Private window")), "olo-airplay show --notify --on 'AA:BB:CC:DD:EE:FF' --window 42 --title 'Private window'");
        assert_eq!(show_command(on, &Shown::Display { name: None, title: String::new() }), "olo-airplay show --notify --on 'AA:BB:CC:DD:EE:FF'");
        assert_eq!(
            show_command(on, &Shown::Display { name: Some("eDP-1".into()), title: "Display 1".into() }),
            "olo-airplay show --notify --on 'AA:BB:CC:DD:EE:FF' --display 'eDP-1' --title 'Display 1'"
        );
        assert_eq!(
            show_command(on, &Shown::Workspace { display: Some("HDMI-A-1".into()), index: 2, title: "Workspace 3".into() }),
            "olo-airplay show --notify --on 'AA:BB:CC:DD:EE:FF' --workspace 3 --display 'HDMI-A-1' --title 'Workspace 3'"
        );
        assert_eq!(show_command("Den", &Shown::Screen { name: "agent".into() }), "olo-airplay show --notify --on 'Den' --screen 'agent'");
        assert_eq!(menu_command("airplay-on:AA:BB"), Some(Some("AA:BB")));
        assert_eq!(menu_command(SETTINGS_COMMAND), Some(None));
        assert_eq!((menu_command("airplay-on:"), menu_command("airplay:stop:7")), (None, None));
    }

    #[test]
    fn where_it_is_by_now() {
        let mut p = Playing {
            pid: 1,
            receiver: "Front Room".into(),
            speaks: Speaks::AirPlay,
            receiver_id: String::new(),
            title: "A film.mp4".into(),
            path: None,
            state: "playing".into(),
            position: Some(10.0),
            duration: Some(600.0),
            rate: 1.0,
            as_of: now_ms() - 5000,
            started: 0,
            screen: None,
            live: false,
            source: None,
        };
        let at = p.position_now().unwrap();
        assert!((15.0..16.0).contains(&at), "{at}");
        p.rate = 2.0;
        assert!((20.0..22.0).contains(&p.position_now().unwrap()));
        // Paused, it stays; never past the end; unknown stays unknown.
        p.state = "paused".into();
        assert_eq!((p.position_now(), p.paused()), (Some(10.0), true));
        (p.state, p.position) = ("playing".into(), Some(599.0));
        assert_eq!(p.position_now(), Some(600.0));
        p.position = None;
        assert_eq!(p.position_now(), None);
        // What an older play wrote reads (fields added since have defaults).
        let old: Playing = serde_json::from_str(r#"{"pid":7,"receiver":"Den","title":"x","state":"loading","started":3}"#).unwrap();
        assert_eq!((old.position, old.rate, old.path.clone(), old.receiver_id.as_str()), (None, 0.0, None, ""));
        assert!(!serde_json::to_string(&old).unwrap().contains("receiver_id"));
    }
}
