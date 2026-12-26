//! BFilePanel: the Open, Save and folder panels every app shares.
//! [`show`] opens one in a window of its own (on a looper of its own)
//! and calls back once with the answer, there, then closes it: the
//! caller sends itself a message from that (BFilePanel's way). Folders are listed on a worker
//! thread, so a slow disk never stalls the window, and listed again the
//! moment they change on disk (`watch`), the selection kept. A panel can
//! offer filters (a Show pop-up: by glob or by MIME type), choose several
//! files at once, and carry an app's extra choices (a check box or a
//! pop-up each, above the buttons).
//!
//! As Tracker's windows, its list has Name, Kind, Size and Modified,
//! sorted by a column's header (folders first); its folder pop-up also
//! goes to the standard folders, favourites and recent folders
//! (`places`, shared with Tracker's Go menu), and adds or takes away the
//! folder shown as a favourite. Space takes a look at the selected file
//! in the Viewer (`olo-viewer --look`, over the panel by the handle it
//! exported, `--over=`: Space again, or Escape there, puts it away). The
//! look follows the panel's list, as Quick Look does: its arrows ask the
//! panel for the file before or after (`step -1`/`step 1` on its stdout),
//! and the panel, its selection moved there, tells it what to show (the
//! path on its stdin), as it does when its selection moves by itself.
//!
//! Go to File or Folder is here as in Tracker, by the same keys (⇧⌘G
//! unless changed; and `/` or `~` typed in the list starts a path with
//! it): [`crate::go_to`]'s window, a path typed with completion. A
//! folder's is where the panel goes; a file's, its folder with the file
//! selected (Save: its name in the name's field).

use std::{
    collections::{BTreeSet, HashSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::SystemTime,
};

use olo_interface::{
    Bounds, Child, ClickEvent, Corner, Cx, Element, FontWeight, InteractiveElement as _, KeyDownEvent, ParentElement as _, PathBuilder, Pixels, Point, SharedString, Styled as _, View, WindowHandle,
    canvas, div, point, px,
};
use olo_kit_base::{
    files::{self, Kind},
    list::matching_rows,
    metrics as m, places,
};

use crate::{
    WindowOptions, icons,
    menu::{self, Menu},
    open_with, style, theme,
    widgets::{Button, CheckBox, Column, ColumnListView, ListModel, MenuField, SCROLL_BAR, StringView, TextControl, TextField, TextFieldEvent, text_field},
};

/// A good window size for a panel.
pub const PANEL_SIZE: (f32, f32) = (560.0, 420.0);

/// A grouped byte count can be wider than a scaled size. Try all
/// three Russian byte forms and the last whole MB before a GB.
pub fn size_width() -> f32 {
    thread_local! {
        static SAVED: std::cell::Cell<Option<(&'static str, f32)>> = const { std::cell::Cell::new(None) };
    }
    let language = crate::words::current().code;
    if let Some((code, width)) = SAVED.get()
        && code == language
    {
        return width;
    }
    let width = [1020, 1021, 1022, 1023, 1023 << 20]
        .into_iter()
        .map(|n| f32::from(style::text_width(files::format_size(n), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))))
        .fold(0.0, f32::max)
        .ceil()
        + 2.0 * m::CELL_INSET;
    SAVED.set(Some((language, width)));
    width
}

/// Measure every kind once per language so opening a different folder
/// leaves the columns in place. A longer name still has its tip.
fn kind_width() -> f32 {
    thread_local! {
        static SAVED: std::cell::Cell<Option<(&'static str, f32)>> = const { std::cell::Cell::new(None) };
    }
    let language = crate::words::current().code;
    if let Some((code, width)) = SAVED.get()
        && code == language
    {
        return width;
    }
    let widest = Kind::ALL.into_iter().map(|kind| f32::from(style::text_width(kind.display_name(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL)))).fold(0.0, f32::max);
    let width = (widest.ceil() + 2.0 * m::CELL_INSET).clamp(96.0, 132.0);
    SAVED.set(Some((language, width)));
    width
}

/// Width in points for a Modified column, including the cell insets.
/// Measure once per language on this looper. Keep the column still
/// when the clock switches between 12 and 24 hours.
pub fn modified_width() -> f32 {
    thread_local! {
        static SAVED: std::cell::Cell<Option<(&'static str, f32)>> = const { std::cell::Cell::new(None) };
    }
    let language = crate::words::current().code;
    if let Some((code, width)) = SAVED.get()
        && code == language
    {
        return width;
    }
    let mut width = 0.0_f32;
    for month in 1..=12 {
        let date = crate::clock::written_date(2026, month, 28, true, true);
        for hour in [10, 22] {
            let text = crate::clock::with_time(&date, &crate::clock::time(hour, 58, None, false));
            width = width.max(f32::from(style::text_width(text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))));
        }
    }
    let width = width.ceil() + 2.0 * m::CELL_INSET;
    SAVED.set(Some((language, width)));
    width
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Open,
    Save,
    /// Choose a folder: the selected one, or the one shown.
    Folder,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PanelResult {
    Chosen(PathBuf),
    /// What an Open panel made [`multiple`](FilePanel::multiple) chose:
    /// one file or more.
    Several(Vec<PathBuf>),
    Cancelled,
}

/// A filter a panel offers in its Show pop-up: the files whose names match
/// one of `globs` (`*.pdf`, ignoring case) or whose type is one of `types`
/// (`image/*`, `text/plain`; a kind of one counts). Folders always show.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Filter {
    pub name: String,
    pub globs: Vec<String>,
    pub types: Vec<String>,
}

impl Filter {
    pub fn new(name: impl Into<String>) -> Self {
        Filter { name: name.into(), ..Default::default() }
    }

    pub fn glob(mut self, glob: impl Into<String>) -> Self {
        self.globs.push(glob.into());
        self
    }

    pub fn mime(mut self, mime: impl Into<String>) -> Self {
        self.types.push(mime.into());
        self
    }

    /// Whether a file called `name`, of type `mime`, shows.
    pub fn matches(&self, name: &str, mime: &str) -> bool {
        let lower = name.to_lowercase();
        self.globs.iter().any(|g| olo_xdg::mime::glob(&g.to_lowercase(), &lower)) || self.types.iter().any(|t| olo_xdg::mime::is_a(mime, t))
    }
}

/// An app's extra choice beside the list ("Open read-only", "Encoding"): a
/// check box, `value` "true" or "false", if it has no `options`; else a
/// pop-up of them, (id, label) each, `value` the chosen one's id.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub options: Vec<(String, String)>,
    pub value: String,
}

/// A Save panel's format: an option of its Format pop-up ([`FilePanel::format`])
/// with the file name extensions that say it (lowercase, without the dot),
/// the first the one a name is given. `added`: Save gives a name without
/// one of them the first (a format whose files are told by their names);
/// else a name is saved as typed.
#[derive(Debug, Clone, PartialEq)]
pub struct Extensions {
    pub option: String,
    pub extensions: Vec<String>,
    pub added: bool,
}

/// The note under a Save panel's Format pop-up, for one of its formats
/// ([`FilePanel::notes`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    /// Being worked out, in secondary ink: Save waits for it.
    Checking(SharedString),
    /// Nothing is lost, in secondary ink.
    Keeps(SharedString),
    /// Something is: the warning look ([`inline_warning`](crate::widgets::inline_warning)).
    Loses(SharedString),
}

/// The line at the top of a Save panel's fields: why it opened, in the
/// panel's ink, or why the save it answered was refused, in the inline
/// error's look ([`FilePanel::reason`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Reason {
    Says(SharedString),
    Refused(SharedString),
}

/// A question that stands in for a Save panel's fields when its app's
/// check asks one ([`Verdict::Ask`]): an alert card (a warning's, or a
/// note's), with Cancel and `action`, the default. Its `tag` is the app's,
/// given back in the answer when `action` answers it.
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub title: SharedString,
    /// Its paragraphs, an empty line apart.
    pub detail: SharedString,
    pub warning: bool,
    pub action: SharedString,
    pub tag: String,
}

/// What an app's check makes of the path a Save panel is about to answer
/// with ([`FilePanel::check`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// As any name: asked about if a file is there, else the answer.
    Go,
    /// This question in place of the panel's own about replacing the file
    /// at the name. It is shown only when a file is there: for anything
    /// else at the name the panel goes on as for [`Verdict::Go`]. (No
    /// verdict asks about a new name.)
    Ask(Card),
    /// Not saved there: the panel stays, this reason in the error look.
    Refuse(SharedString),
    /// As [`Verdict::Refuse`], and this name put in the field in place of
    /// the one typed, its stem selected to type over, as the panel opens.
    RefuseAs(SharedString, String),
}

/// How a Save panel opened again asks about its name: the question about
/// replacing the file there, or the app's check run first, as Save
/// runs it. Either waits for the notes of its folder, and answers
/// nothing when the name is free.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Again {
    Question,
    Check,
}

type Check = Arc<dyn Fn(&Path, &[Choice]) -> Verdict + Send + Sync>;
type OnChange = Arc<dyn Fn(&Path, &[Choice]) + Send + Sync>;

/// A panel to show: what it's for and what it offers.
#[derive(Clone)]
pub struct FilePanel {
    mode: Mode,
    dir: PathBuf,
    name: String,
    /// Lowercase extensions to offer ("pdf"); empty means everything.
    types: Vec<String>,
    filters: Arc<Vec<Filter>>,
    filter: usize,
    multiple: bool,
    initial_files: BTreeSet<OsString>,
    message: Option<SharedString>,
    pick_folders: bool,
    action_label: Option<SharedString>,
    choices: Vec<Choice>,
    /// Which of `choices` is the format, and its options' extensions.
    format: Option<(usize, Arc<Vec<Extensions>>)>,
    /// Each format's note, by its option's id, and the folder they were
    /// worked out for (a note can depend on the folder: the panel waits
    /// for the notes of the folder it shows).
    notes: Vec<(String, Note)>,
    notes_dir: Option<PathBuf>,
    /// The folder the app asked for (the panel shows the home folder
    /// when that one isn't there).
    asked_dir: PathBuf,
    reason: Option<Reason>,
    check: Option<Check>,
    on_change: Option<OnChange>,
    /// Opened again for the same save: how it asks about its name.
    again: Option<Again>,
    /// Its window's size, for one opened again.
    size: Option<(f32, f32)>,
    /// The app it's shown for (its id): whose panels' sorting it opens
    /// with and keeps. This app's own, unless told ([`FilePanel::app`]).
    app: String,
}

/// The file panel's columns, by their titles (what an app's sorting is
/// kept by: `places::sorted`).
const COLUMNS: [&str; 4] = ["Name", "Kind", "Size", "Modified"];

impl FilePanel {
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        Self::new(Mode::Open, dir.into(), String::new())
    }

    /// A Save panel in `dir`, proposing `name`.
    /// Save keeps spaces in typed names and uses the exact basename of
    /// a selected file until the field is edited. The format can add an
    /// extension as described in [`Extensions`].
    pub fn save(dir: impl Into<PathBuf>, name: impl Into<String>) -> Self {
        Self::new(Mode::Save, dir.into(), name.into())
    }

    /// A panel that picks a folder, starting in `dir`.
    pub fn folder(dir: impl Into<PathBuf>) -> Self {
        Self::new(Mode::Folder, dir.into(), String::new())
    }

    fn new(mode: Mode, asked_dir: PathBuf, name: String) -> Self {
        let dir = if asked_dir.is_dir() { asked_dir.clone() } else { home() };
        FilePanel {
            mode,
            dir,
            asked_dir,
            name,
            types: Vec::new(),
            filters: Arc::default(),
            filter: 0,
            multiple: false,
            initial_files: BTreeSet::new(),
            message: None,
            pick_folders: false,
            action_label: None,
            choices: Vec::new(),
            format: None,
            notes: Vec::new(),
            notes_dir: None,
            reason: None,
            check: None,
            on_change: None,
            again: None,
            size: None,
            app: crate::app_id().to_owned(),
        }
    }

    /// Shown for another app (the portal's, for the program that asked):
    /// its panels are sorted as that app's were last, and how this one
    /// is left is kept for its next (`places::sorted_for`).
    pub fn app(mut self, id: impl Into<String>) -> Self {
        self.app = id.into();
        self
    }

    /// Only offer files with these extensions (folders always show).
    pub fn types(mut self, exts: &[&str]) -> Self {
        self.types = exts.iter().map(|e| e.to_lowercase()).collect();
        self
    }

    /// Offer `filters` in a Show pop-up (the first 64), starting with
    /// `current`.
    pub fn filters(mut self, filters: Vec<Filter>, current: usize) -> Self {
        let filters: Vec<Filter> = filters.into_iter().take(64).collect();
        self.filter = current.min(filters.len().saturating_sub(1));
        self.filters = Arc::new(filters);
        self
    }

    /// Let an Open panel choose several files (⇧ and ⌘ clicks): the answer
    /// is then [`PanelResult::Several`].
    pub fn multiple(mut self) -> Self {
        self.multiple = self.mode == Mode::Open;
        self
    }

    /// Show a short message above the buttons. It wraps to the panel width
    /// so a detail such as the recipient stays visible in a narrow window.
    pub fn message(mut self, text: impl Into<SharedString>) -> Self {
        self.message = Some(text.into());
        self
    }

    /// Select the listed files in the initial folder when it opens. The
    /// user can change the selection before pressing Open. A single-file
    /// panel selects only the first match in the panel's sort order.
    pub fn preselect(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        if self.mode == Mode::Open {
            self.initial_files = paths.into_iter().filter(|path| path.parent() == Some(self.dir.as_path())).filter_map(|path| path.file_name().map(OsStr::to_owned)).collect();
        }
        self
    }

    /// An Open panel can confirm folders as well as files. Double-click
    /// still enters a folder. The confirmation button uses `action`.
    pub fn with_folders(mut self, action: impl Into<SharedString>) -> Self {
        if self.mode == Mode::Open {
            self.pick_folders = true;
            self.action_label = Some(action.into());
        }
        self
    }

    /// Offer the app's own `choices` above the buttons.
    pub fn choices(mut self, choices: Vec<Choice>) -> Self {
        self.choices = choices;
        self
    }

    /// A Save panel's Format pop-up, `choice` (a pop-up: its options the
    /// formats, by id), under the name and before the other choices. The
    /// name and the format agree: choosing a format gives the name the
    /// format's first extension in place of the one it has (or after it,
    /// when it has none of the formats'), and a name typed with one of a
    /// format's extensions (matched without regard to case) chooses that
    /// format. On Save a format whose extensions are `added` gives the name
    /// its first when it has none of them. Its note ([`Self::notes`]) is
    /// shown under it, and a note being worked out holds Save.
    pub fn format(mut self, choice: Choice, extensions: Vec<Extensions>) -> Self {
        if self.mode == Mode::Save {
            self.choices.insert(0, choice);
            self.format = Some((0, Arc::new(extensions)));
        }
        self
    }

    /// The Format pop-up's notes, by its options' ids, for the folder the
    /// panel was asked to open in (an app changes them as they change,
    /// with [`PanelMsg::Notes`]). Save waits while the notes it has are
    /// another folder's: one the panel opened in place of a folder that
    /// isn't there, or one it went to since.
    pub fn notes(mut self, notes: Vec<(String, Note)>) -> Self {
        self.notes = notes;
        self.notes_dir = Some(self.asked_dir.clone());
        self
    }

    /// The line at the top of a Save panel's fields.
    pub fn reason(mut self, reason: Reason) -> Self {
        self.reason = Some(reason);
        self
    }

    /// Before a Save panel answers with a path (its name given the format's
    /// extension), `check` says what of it, on a worker: as any name, a
    /// question first, or refused ([`Verdict`]). One check runs at a time
    /// for a panel; Save pressed again on the same name, folder and
    /// choices waits for the one under way.
    pub fn check(mut self, check: impl Fn(&Path, &[Choice]) -> Verdict + Send + Sync + 'static) -> Self {
        self.check = Some(Arc::new(check));
        self
    }

    /// `on_change` hears, on the panel's looper, the folder a Save panel
    /// went to and its choices as they are, each time either changes: an
    /// app whose notes depend on them sends new ones.
    pub fn on_change(mut self, on_change: impl Fn(&Path, &[Choice]) + Send + Sync + 'static) -> Self {
        self.on_change = Some(Arc::new(on_change));
        self
    }

    /// Opens asking whether to replace the file at the name it proposes
    /// (one that came there since the panel before answered). An answer
    /// to that question says so ([`Answer::again`]).
    pub fn asking_replace(mut self) -> Self {
        self.again = (self.mode == Mode::Save).then_some(Again::Question);
        self
    }

    /// Opens running the app's check on the name it proposes, as Save
    /// does: its question when it has one, or the panel's own when a file
    /// is there (a save asked again once what it would have done there
    /// changed). With nothing there, it waits for Save to be pressed.
    pub fn checking_again(mut self) -> Self {
        self.again = (self.mode == Mode::Save).then_some(Again::Check);
        self
    }

    /// Opens at this size (that of a panel before it, for the same save).
    pub fn size(mut self, width: f32, height: f32) -> Self {
        self.size = Some((width, height));
        self
    }
}

/// Where a name's extension starts (its dot), when it has one: not a
/// name's first character, which makes a hidden file of one with none.
fn extension_at(name: &str) -> Option<usize> {
    name.rfind('.').filter(|&at| at > 0)
}

/// The extension of `name`, lowercase, when it has one.
fn extension_of(name: &OsStr) -> Option<String> {
    Some(Path::new(name).extension()?.to_str()?.to_lowercase())
}

/// What a panel came to: the result, the filter chosen (if any were
/// offered), the choices as made, and the folder it ended in.
#[derive(Debug, Clone)]
pub struct Answer {
    pub result: PanelResult,
    pub filter: Option<usize>,
    pub choices: Vec<Choice>,
    pub dir: PathBuf,
    /// A Save panel that asked whether to replace the file at the name it
    /// chose: which file that was, by the time it asked (its links
    /// followed), for a save to check it is the one it replaces. None when
    /// the file wasn't a plain one, or wasn't there.
    pub replacing: Option<files::Identity>,
    /// The tag of the app's question ([`Card`]) its action answered.
    pub card: Option<String>,
    /// The question answered was the one the panel opened again with
    /// ([`FilePanel::asking_replace`], [`FilePanel::checking_again`]),
    /// still up as it was asked: no Cancel, other name, folder or row
    /// ended it.
    pub again: bool,
    /// The note shown under the Format pop-up for the format chosen, as
    /// it was when the panel answered: an app checks the save against
    /// what the person was told.
    pub note: Option<Note>,
    /// The size its window was, for another opened for the same save.
    pub size: (f32, f32),
}

type OnDone = Box<dyn FnOnce(Answer) + Send>;

/// Opens `panel` in a window titled `title`; `on_done` gets the answer
/// once (Cancelled if the window is closed), on the panel's looper, and
/// the window closes.
pub fn show(title: impl Into<SharedString>, panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> WindowHandle<PanelView> {
    let mut options = window_options(title);
    if let Some(size) = panel.size {
        options.size = size;
    }
    show_in(options, panel, on_done)
}

/// A panel's window, titled `title`, for [`show_in`] (to open it over
/// another program's window: `.foreign_parent(handle)`).
pub fn window_options(title: impl Into<SharedString>) -> WindowOptions {
    WindowOptions::new(title, PANEL_SIZE.0, PANEL_SIZE.1).min_size(440.0, 300.0).dialog()
}

/// [`show`] in a window opened with `options`; it takes the keyboard.
/// A window that can't be opened answers Cancelled, as one closed before
/// an answer does.
pub fn show_in(options: WindowOptions, panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> WindowHandle<PanelView> {
    let mut unanswered = Unanswered { on_done: Some(Box::new(on_done)), cancelled: Some(cancelled(&panel)) };
    crate::open_window(options, move |cx| {
        cx.activate_window();
        let on_done = unanswered.on_done.take().expect("a panel's view is built once");
        PanelView::new(panel, on_done, cx)
    })
}

/// A panel's answer while its window is being opened: Cancelled, if it
/// is dropped before the panel's view takes it.
struct Unanswered {
    on_done: Option<OnDone>,
    cancelled: Option<Answer>,
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if let (Some(on_done), Some(cancelled)) = (self.on_done.take(), self.cancelled.take()) {
            on_done(cancelled);
        }
    }
}

/// `panel` cancelled as it was asked, before its window opened.
fn cancelled(panel: &FilePanel) -> Answer {
    Answer {
        result: PanelResult::Cancelled,
        filter: (!panel.filters.is_empty()).then_some(panel.filter),
        choices: panel.choices.clone(),
        dir: panel.dir.clone(),
        replacing: None,
        card: None,
        again: false,
        note: None,
        size: panel.size.unwrap_or(PANEL_SIZE),
    }
}

/// Open a file panel over the window that asked for it.
pub fn show_here(cx: &mut olo_interface::WindowCx, title: impl Into<SharedString>, panel: FilePanel, on_done: impl FnOnce(Answer) + Send + 'static) -> Option<olo_interface::LocalWindow<PanelView>> {
    crate::open_window_here(cx, window_options(title), move |cx| {
        cx.activate_window();
        PanelView::new(panel, Box::new(on_done), cx)
    })
}

#[derive(Debug, Clone)]
pub struct Item {
    raw_name: OsString,
    name: String,
    difference: olo_kit_base::names::Difference,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
    kind: Kind,
    /// Which filters it matches, a bit each (worked out with the listing,
    /// off the looper, so choosing another filter is instant).
    fits: u64,
}

/// What a panel is told.
#[derive(Clone)]
pub enum PanelMsg {
    /// The folder shown changed on disk.
    Changed,
    /// A listing for this visit to a folder.
    Listed(u64, PathBuf, Result<Vec<Item>, String>),
    /// The look's arrow: this many files on.
    LookStep(isize),
    /// The handle the window is exported as.
    Exported(Option<String>),
    /// A header clicked.
    Sorted,
    Selected,
    /// A row opened.
    Open(usize),
    /// A row's menu asked for, there.
    Context(Point<Pixels>),
    /// What was chosen from it.
    Menu(String),
    /// The folder pop-up, under its button.
    PathMenu(Bounds<Pixels>),
    Home,
    /// An app's choice set (which, its value).
    Choice(usize, String),
    Filter(usize),
    /// Return in Save's name.
    Save,
    /// Save's name changed.
    Named,
    /// The Format pop-up's notes, by its options' ids, from the app, and
    /// the folder they were worked out for.
    Notes(Vec<(String, Note)>, PathBuf),
    /// Why the panel opened, said anew by the app as what it saves
    /// changes ([`FilePanel::reason`]).
    Reason(Reason),
    /// What the check of a name found, on a worker: the check it
    /// answers (an answer for a name, folder, choice or document that has
    /// changed since is dropped), and the path.
    Checked(u64, PathBuf, Checked),
    /// Replace the file that's there, or don't.
    Replace(bool),
    Cancel,
    Ok,
    /// Go to File or Folder went to this path.
    GoTo(PathBuf),
    /// New Folder (Save and Folder): one made in the folder shown, named in place.
    NewFolder,
    /// The folder made on a worker in the folder shown on this visit to it, or why not.
    FolderMade(u64, Result<MadeFolder, String>),
    /// A new folder's name typed and taken (Return).
    NameDone,
    /// The new folder given the name typed for it on a worker, or why not.
    FolderNamed(Named),
    /// Whether this folder takes new folders, as it was listed.
    Writable(PathBuf, bool),
}

/// `from` renamed `to`, never over what has that name (`RENAME_NOREPLACE`).
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let (from, to) = (std::ffi::CString::new(from.as_os_str().as_bytes())?, std::ffi::CString::new(to.as_os_str().as_bytes())?);
    // SAFETY: two paths alive for the call.
    if unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A folder New Folder made: its name, and which folder it is (device and inode), whatever
/// has that name by the time it is given another.
#[derive(Clone, Debug)]
pub struct MadeFolder {
    raw: OsString,
    id: (u64, u64),
}

impl MadeFolder {
    /// The folder `raw` in `dir`, as it is now.
    fn at(dir: &Path, raw: OsString) -> std::io::Result<MadeFolder> {
        use std::os::unix::fs::MetadataExt as _;
        let there = std::fs::symlink_metadata(dir.join(&raw))?;
        if !there.is_dir() {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok(MadeFolder { raw, id: (there.dev(), there.ino()) })
    }

    /// Whether it is what has the name `name` in `dir`: none where nothing has. (Looked at once:
    /// between two looks another could come, or it could go.)
    fn look(&self, dir: &Path, name: &OsStr) -> Option<bool> {
        use std::os::unix::fs::MetadataExt as _;
        #[cfg(test)]
        tests::meanwhile(dir, "looked for");
        let there = dir.join(name).symlink_metadata().ok()?;
        #[cfg(test)]
        tests::meanwhile(dir, "seen");
        Some(there.is_dir() && (there.dev(), there.ino()) == self.id)
    }

    /// Given the name `to` in `dir`, never over what has it, and only while it is the
    /// folder that was made.
    fn rename(&self, dir: &Path, to: &OsStr) -> std::io::Result<()> {
        let is_at = |name| if self.look(dir, name) == Some(true) { Ok(()) } else { Err(std::io::ErrorKind::NotFound.into()) };
        is_at(&self.raw)?;
        rename_new(&dir.join(&self.raw), &dir.join(to))?;
        #[cfg(test)]
        tests::meanwhile(dir, "renamed");
        // (Whatever else has the name now keeps it: whose that is can't be told.)
        is_at(to)
    }
}

/// A new folder being given its name: the visit on which it was typed, and where the folder is
/// till then.
struct Renaming {
    visit: u64,
    from: PathBuf,
}

/// How a new folder came by the name typed for it.
#[derive(Clone)]
pub struct Named {
    dir: PathBuf,
    /// The visit to it on which the name was taken.
    visit: u64,
    folder: MadeFolder,
    typed: String,
    /// Whether it is then chosen ([`PanelView::name_done`]).
    choose: bool,
    /// Why not, and whether another name can be typed (the folder is still there).
    refused: Option<(String, bool)>,
    /// Another has the name it was made with since.
    taken: bool,
}

/// A folder New Folder made, its name being edited in its row.
struct Naming {
    folder: MadeFolder,
    field: Child<TextField>,
}

/// What the check of a name Save was pressed on found, on a worker: the
/// app's verdict, then what is at the name ([`PanelMsg::Checked`]).
#[derive(Debug, Clone)]
pub enum Checked {
    /// Nothing there: the name is the answer. (Asked again on a panel
    /// opened again: no question, and no answer.)
    Free,
    /// A plain file there (a link to one followed), asked about
    /// replacing: which one it is.
    Exists(Option<files::Identity>),
    /// The app asks this question first.
    Asked(Card),
    /// The app refuses the name, or what is there isn't a file that can
    /// be replaced (a folder, a pipe or a device, or what couldn't be
    /// looked at), saying why.
    Refused(SharedString),
    /// The app refuses the name, saying why, and proposes this one.
    RefusedAs(SharedString, String),
}

/// What is at `path` for a Save panel's check, its links followed: the
/// reason for what isn't a name to save at, or a plain file's identity.
fn at_name(path: &Path) -> Checked {
    let name = files::display_basename(path.file_name().unwrap_or_default());
    let unknown =
        || Checked::Refused(olo_kit_base::tr!("Save couldn’t find out whether “{}” already exists in this folder, so nothing was saved. Choose another name or another folder.", name).into());
    // (What is at the name itself, sorted by that one answer; only a
    // link is followed. Nothing there, or a link to nothing, is free: an
    // app that writes through links refuses that itself, in its check.)
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Checked::Free,
            Err(_) => return unknown(),
        },
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Checked::Free,
        Err(_) => return unknown(),
    };
    if meta.is_file() {
        Checked::Exists(Some(files::Identity::of(&meta)))
    } else if meta.is_dir() {
        Checked::Refused(olo_kit_base::tr!("“{}” is a folder. Choose another name, or open the folder to save in it.", name).into())
    } else {
        Checked::Refused(olo_kit_base::tr!("“{}” isn’t a file, so it can’t be replaced. Choose another name.", name).into())
    }
}

struct RowMenu {
    kind: Option<String>,
    entries: Vec<(PathBuf, bool)>,
}

enum PlaceAction {
    Ancestor(PathBuf),
    Folder(PathBuf),
    Favorite(PathBuf, bool),
}

pub struct PanelView {
    panel: FilePanel,
    all: Vec<Item>,
    /// Those shown (they match), sorted.
    items: Rc<Vec<Item>>,
    language: &'static str,
    error: Option<String>,
    loading: bool,
    visit: u64,
    /// A read for this visit is in flight. Changes during that read
    /// ask for one more listing after its result arrives.
    listing: bool,
    relist: bool,
    list: ListModel,
    /// Save's name.
    name: Option<Child<TextField>>,
    /// New Folder's folder, named in its row.
    naming: Option<Naming>,
    /// New Folder's folder is being made on a worker, on this visit.
    making: bool,
    /// The folders being given their names on workers, those of visits that are over too.
    renaming: Vec<Renaming>,
    /// Select or Save was pressed while the folder it chooses is still being made or given its
    /// name: done once it isn't.
    pressed: bool,
    /// A folder New Folder made, to select once the folder is listed again, and whether
    /// its name is to be edited then (it was just made) or not (just named).
    new_folder: Option<(MadeFolder, bool)>,
    /// Whether the folder shown takes new folders (written to).
    writable: bool,
    /// The selected basename, kept until the field is edited.
    row_name: Option<OsString>,
    /// Asking whether to replace this existing file (which one it is,
    /// its links followed, when it's a plain one), and whether it is the
    /// question the panel opened again with.
    confirm: Option<(PathBuf, Option<files::Identity>, bool)>,
    /// The app's question up, about this path, and whether it is the one
    /// the panel opened again with.
    card: Option<(Card, PathBuf, bool)>,
    /// Why the name last checked can't be saved at: shown in place of
    /// the reason the panel opened with, until the name, the folder, the
    /// choices or the row chosen change, or a question is asked.
    refused: Option<SharedString>,
    /// The panel opened again, its question waiting for the notes of its
    /// folder (dropped when the name, the folder or the choices change).
    reopening: Option<(PathBuf, Again)>,
    /// The folder shown, followed as it changes.
    watch: Option<olo_kit_base::watch::Watch>,
    /// The Viewer showing a file for Space, while it is up, and what to
    /// tell it to show next (its stdin).
    look: Option<crate::look::Look>,
    /// The handle the panel's window is exported as, for the look to
    /// open over it (`WindowCx::export_handle`).
    over: Option<String>,
    /// What the menu that's up is for: the kind and the files.
    menu_for: Option<Rc<RowMenu>>,
    /// Go to File or Folder, while it's up.
    go_to: Option<olo_interface::WindowHandle<crate::go_to::GoTo<crate::go_to::Plain>>>,
    on_done: Option<OnDone>,
    /// The check of a name: each new one, and each change it could be
    /// answering about, counts one on.
    checks: u64,
    /// The check whose answer is waited for, if one is, and what it is
    /// about: its path, whether it runs the app's check, and whether it
    /// is a panel opened again asking (whose free name answers nothing).
    checking_name: Option<u64>,
    checking_what: Option<(PathBuf, bool, bool)>,
    /// The check running on a worker (one at a time), answering or not,
    /// and the latest one waiting for it to end.
    worker: Option<u64>,
    pending: Option<(u64, PathBuf, Option<Check>, bool)>,
    /// Save's name as the panel last took it (`named`).
    last_name: Option<OsString>,
    /// Told once no check is under way ([`PanelView::at_rest`]).
    at_rest: Vec<Box<dyn FnOnce() + Send>>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// Names in the order a person reads them: "file2" before "file10",
/// letters without case.
fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |s: &str| {
        let mut out: Vec<(u8, u64, String)> = Vec::new();
        let mut digits = String::new();
        let mut text = String::new();
        let flush = |out: &mut Vec<(u8, u64, String)>, digits: &mut String, text: &mut String| {
            if !digits.is_empty() {
                out.push((0, digits.parse().unwrap_or(u64::MAX), String::new()));
                digits.clear();
            }
            if !text.is_empty() {
                out.push((1, 0, text.to_lowercase()));
                text.clear();
            }
        };
        for c in s.chars() {
            if c.is_ascii_digit() {
                if !text.is_empty() {
                    flush(&mut out, &mut digits, &mut text);
                }
                digits.push(c);
            } else {
                if !digits.is_empty() {
                    flush(&mut out, &mut digits, &mut text);
                }
                text.push(c);
            }
        }
        flush(&mut out, &mut digits, &mut text);
        out
    };
    key(a).cmp(&key(b)).then_with(|| a.cmp(b))
}

impl PanelView {
    fn new(panel: FilePanel, on_done: OnDone, cx: &mut Cx<Self>) -> PanelView {
        let list = ListModel::new(panel.multiple);
        // Sorted as the app's panels were last (a small file read, as
        // the folder pop-up's). (It opened by name every time: Ben,
        // 2026-11-17, "it should remember the last location and sort
        // column/order etc that was used for the file picker in that
        // app ... i have to ... change the sort order every time".)
        if let Some((title, up)) = places::sorted_for(&panel.app)
            && let Some(column) = COLUMNS.iter().position(|c| *c == title)
        {
            list.state_mut().sort = Some((column, up));
        }
        let name = (panel.mode == Mode::Save).then(|| {
            let field = text_field(cx, |f| f.name("Save as").with_text(panel.name.clone()));
            // The name without its extension selected, to type over: a
            // new name keeps the extension that says how it is written.
            let stem = extension_at(&panel.name).unwrap_or(panel.name.len());
            field.update(cx, |f, cx| f.set_selection(0..stem, cx));
            // Return saves.
            cx.subscribe(&field, |_: &mut PanelView, e: &TextFieldEvent, cx| match e {
                TextFieldEvent::Entered => cx.send(PanelMsg::Save),
                TextFieldEvent::Changed => cx.send(PanelMsg::Named),
                _ => {}
            });
            field
        });
        // The name (Save) or the list has the keyboard.
        match &name {
            Some(f) => f.focus(cx),
            None => list.focus(cx),
        }
        let dir = panel.dir.clone();
        // (A panel opened again for the same save, its question asked.)
        let again = panel.again.map(|a| (panel.dir.join(&panel.name), a));
        let exported = cx.messenger();
        cx.export_handle(move |handle| {
            exported.send(PanelMsg::Exported(handle));
        });
        let mut v = PanelView {
            panel,
            all: Vec::new(),
            items: Rc::default(),
            language: crate::words::current().code,
            error: None,
            loading: false,
            visit: 0,
            listing: false,
            relist: false,
            list,
            name,
            naming: None,
            making: false,
            renaming: Vec::new(),
            pressed: false,
            new_folder: None,
            writable: false,
            row_name: None,
            confirm: None,
            card: None,
            refused: None,
            reopening: None,
            watch: None,
            look: None,
            over: None,
            menu_for: None,
            go_to: None,
            on_done: Some(on_done),
            checks: 0,
            checking_name: None,
            checking_what: None,
            worker: None,
            pending: None,
            last_name: None,
            at_rest: Vec::new(),
        };
        v.go(dir, false, cx);
        // (Opened in the home folder in place of one that isn't there:
        // the app is told, for its notes, and the question about a file
        // in that folder isn't asked of another there, as when the folder
        // is changed.)
        if v.panel.dir != v.panel.asked_dir {
            v.changed();
        }
        // (Looked at on a worker once the notes are in: the question
        // shows when it is known.)
        v.reopening = again.filter(|_| v.panel.dir == v.panel.asked_dir);
        v.reopen(cx);
        v
    }

    /// The question of a panel opened again, asked once the notes of its
    /// folder are in (a card says what the note says).
    fn reopen(&mut self, cx: &mut Cx<Self>) {
        if self.reopening.is_none() || self.checking() {
            return;
        }
        let Some((path, again)) = self.reopening.take() else { return };
        let check = match again {
            Again::Question => None,
            Again::Check => Some(self.panel.check.clone().unwrap_or_else(|| Arc::new(|_: &Path, _: &[Choice]| Verdict::Go))),
        };
        self.check(path, check, true, cx);
    }

    /// Runs `done` once the folder is listed and no check of a name is
    /// under way or waiting to run (a panel opened again asks once its
    /// notes are in), at once when that is so: for a test, or an agent,
    /// that waits for what the panel shows, its answer to Save or the
    /// question it opened again with.
    pub fn at_rest(&mut self, done: Box<dyn FnOnce() + Send>) {
        match self.resting() {
            true => done(),
            false => self.at_rest.push(done),
        }
    }

    /// (A worker still out with a check that no longer answers counts:
    /// its answer is about to come.)
    fn resting(&self) -> bool {
        self.checking_name.is_none() && self.worker.is_none() && self.reopening.is_none() && !self.loading && !self.listing
    }

    /// A check under way no longer answers: the name, folder, choices or
    /// document changed.
    fn stale(&mut self) {
        self.checks += 1;
        self.checking_what = None;
        self.checking_name = None;
        self.rested();
    }

    fn rested(&mut self) {
        if !self.resting() {
            return;
        }
        for done in self.at_rest.drain(..) {
            done();
        }
    }

    /// `path` looked at on a worker: the app's check (`check`: the one
    /// Save runs; None: only which file is there, for a question asked
    /// again), then whether a file is there and which. Its answer comes
    /// as `PanelMsg::Checked`.
    ///
    /// The same check asked for again while it is under way (Save
    /// pressed again) waits for it. Another, while a worker still runs
    /// one that no longer answers, waits for that worker to end; only
    /// the latest waits.
    fn check(&mut self, path: PathBuf, check: Option<Check>, again: bool, cx: &mut Cx<Self>) {
        let what = (path.clone(), check.is_some(), again);
        if self.checking_name.is_some() && self.checking_what.as_ref() == Some(&what) {
            return;
        }
        self.checks += 1;
        let asked = self.checks;
        self.checking_name = Some(asked);
        self.checking_what = Some(what);
        match self.worker {
            Some(_) => self.pending = Some((asked, path, check, again)),
            None => self.spawn(asked, path, check, cx),
        }
    }

    /// The check `asked` of `path`, on a worker.
    fn spawn(&mut self, asked: u64, path: PathBuf, check: Option<Check>, cx: &mut Cx<Self>) {
        self.worker = Some(asked);
        let choices = self.panel.choices.clone();
        // (An app's question only over a file: anything else at the name
        // is as for any name.)
        let look = move |path: &Path| match check.map_or(Verdict::Go, |check| check(path, &choices)) {
            Verdict::Refuse(why) => Checked::Refused(why),
            Verdict::RefuseAs(why, name) => Checked::RefusedAs(why, name),
            Verdict::Ask(card) => match at_name(path) {
                Checked::Exists(_) => Checked::Asked(card),
                other => other,
            },
            Verdict::Go => at_name(path),
        };
        // (In the kit's own tests the check is made at once, so a test
        // drives Save and reads its answer in one step.)
        #[cfg(test)]
        {
            let checked = look(&path);
            self.checked(asked, path, checked, cx);
        }
        #[cfg(not(test))]
        {
            let to = cx.messenger();
            std::thread::spawn(move || {
                let checked = look(&path);
                to.send(PanelMsg::Checked(asked, path, checked));
            });
        }
    }

    /// What the check `asked` found about `path`, if it still answers.
    /// The worker is free again: the check waiting for it goes.
    fn checked(&mut self, asked: u64, path: PathBuf, checked: Checked, cx: &mut Cx<Self>) {
        if self.worker == Some(asked) {
            self.worker = None;
            if let Some((next, path, check, _)) = self.pending.take()
                && self.checking_name == Some(next)
            {
                self.spawn(next, path, check, cx);
            }
        }
        if self.checking_name != Some(asked) {
            return self.rested();
        }
        self.checking_name = None;
        let again = self.checking_what.take().is_some_and(|(_, _, again)| again);
        match checked {
            Checked::Refused(why) => self.refused = Some(why),
            Checked::RefusedAs(why, name) => {
                self.refused = Some(why);
                self.propose(name, cx);
            }
            Checked::Asked(card) => {
                self.refused = None;
                self.card = Some((card, path, again));
            }
            Checked::Exists(replacing) => {
                self.refused = None;
                self.confirm = Some((path, replacing, again));
            }
            // (A question asked again whose file has gone: nothing to
            // ask, and Save to be pressed.)
            Checked::Free if again => {}
            Checked::Free => self.finish(PanelResult::Chosen(path), cx),
        }
        cx.invalidate();
        self.rested();
    }

    fn filter(&self) -> Option<usize> {
        (!self.panel.filters.is_empty()).then_some(self.panel.filter)
    }

    fn matches(&self, it: &Item) -> bool {
        let p = &self.panel;
        let typed = p.types.is_empty() || Path::new(&it.raw_name).extension().is_some_and(|e| p.types.contains(&e.to_string_lossy().to_lowercase()));
        let filtered = p.filters.is_empty() || it.fits & (1 << p.filter) != 0;
        it.is_dir || (p.mode != Mode::Folder && typed && filtered)
    }

    /// Shows the items that match, sorted, the selection kept by name.
    fn refilter(&mut self, cx: &mut Cx<Self>) {
        let (chosen, sort): (Vec<&OsStr>, _) = {
            let state = self.list.state();
            (state.selected.iter().filter_map(|&i| self.items.get(i)).map(|it| it.raw_name.as_os_str()).collect(), state.sort)
        };
        let mut items: Vec<Item> = self.all.iter().filter(|i| self.matches(i)).cloned().collect();
        // Folders first, then by the column chosen (by name until one
        // is): Name, Kind, Size, Modified.
        let (col, asc) = sort.unwrap_or((0, true));
        let mut kind_name = files::kind_names();
        items.sort_by(|a, b| {
            let by = match col {
                1 => kind_name(a.kind).cmp(kind_name(b.kind)),
                2 => a.size.cmp(&b.size),
                3 => a.modified.cmp(&b.modified),
                _ => std::cmp::Ordering::Equal,
            }
            .then_with(|| natural(&a.name, &b.name))
            .then_with(|| a.raw_name.cmp(&b.raw_name));
            b.is_dir.cmp(&a.is_dir).then(if asc { by } else { by.reverse() })
        });
        {
            let mut state = self.list.state_mut();
            let (multiple, sort) = (state.multiple, state.sort);
            *state = olo_kit_base::list::ListState { multiple, sort, ..Default::default() };
            for i in matching_rows(chosen, items.iter().map(|it| it.raw_name.as_os_str())) {
                if state.selected.is_empty() {
                    state.select(i);
                } else {
                    state.selected.insert(i);
                }
            }
        }
        self.list.rows_replaced();
        self.items = Rc::new(items);
        cx.invalidate();
    }

    fn clear_rows(&mut self) {
        self.all.clear();
        self.items = Rc::default();
        self.clear_row_selection();
    }

    fn clear_row_selection(&mut self) {
        self.menu_for = None;
        self.list.rows_replaced();
        let mut state = self.list.state_mut();
        *state = olo_kit_base::list::ListState { multiple: state.multiple, sort: state.sort, ..Default::default() };
    }

    /// A row index belongs to the listing that installed the handler.
    fn row_action<E: ?Sized + 'static>(&self, cx: &Cx<Self>, message: impl Fn(&E) -> PanelMsg + 'static) -> impl Fn(&E, &mut olo_interface::WindowCx) + 'static {
        let rows = self.items.clone();
        let visit = self.visit;
        cx.listener(move |v, event, cx| {
            if v.visit == visit && Rc::ptr_eq(&rows, &v.items) {
                v.message(message(event), cx);
            }
        })
    }

    fn go(&mut self, dir: PathBuf, remember: bool, cx: &mut Cx<Self>) {
        // (Remembered as a recent folder off the looper.)
        if remember {
            let d = dir.clone();
            std::thread::spawn(move || places::visited(&d));
        }
        let moved = self.panel.dir != dir;
        if moved {
            self.name_done(true, false, cx);
            // (Select pressed in the folder left isn't of this one.)
            self.pressed = false;
        }
        // (Listing from here: nothing waiting for the panel to rest is
        // told before the new folder is listed.)
        self.loading = true;
        if self.visit != 0 {
            self.panel.initial_files.clear();
        }
        if moved {
            self.clear_rows();
            self.error = None;
            // (A question is about the folder it was asked in.)
            self.card = None;
            self.confirm = None;
            self.refused = None;
            self.reopening = None;
            self.new_folder = None;
            self.stale();
        } else {
            self.clear_row_selection();
        }
        self.visit += 1;
        // (One still being made is of the visit that is over: it is there, and no more.)
        self.making = false;
        self.listing = false;
        self.relist = false;
        self.panel.dir = dir.clone();
        if moved {
            self.changed();
        }
        match &self.watch {
            Some(w) => w.set([dir.clone()]),
            None => {
                let changed = cx.messenger();
                self.watch = olo_kit_base::watch::watch([dir.clone()], move |_| {
                    changed.send(PanelMsg::Changed);
                });
            }
        }
        self.list_again(cx);
        cx.invalidate();
    }

    /// Go to File or Folder (with `typed` in its field already: a `/` or
    /// `~` typed in the list): the one up brought forward, else opened
    /// over the panel, for paths from the folder shown.
    fn open_go_to(&mut self, typed: &str, cx: &mut Cx<Self>) {
        if crate::raise(self.go_to.as_ref()) {
            return;
        }
        let went = cx.messenger();
        self.go_to = Some(crate::go_to::open::<crate::go_to::Plain>(self.panel.dir.clone(), typed, move |path| {
            went.send(PanelMsg::GoTo(path));
        }));
    }

    /// Where Go to File or Folder went: a folder shown; a file's folder
    /// shown with the file selected (if this panel lists it), or, to
    /// save, its name taken.
    fn went_to(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        // (As the person sees it: a link to a folder is a folder.)
        if path.is_dir() {
            return self.go(path, true, cx);
        }
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return };
        self.go(dir.to_owned(), true, cx);
        match self.panel.mode {
            Mode::Save if self.name.is_some() => self.name_set(name.to_owned(), cx),
            _ => self.panel.initial_files = BTreeSet::from([name.to_owned()]),
        }
    }

    /// Consume the request once. A later directory change must preserve
    /// the user's selection, including clearing it.
    fn select_gone_to(&mut self, cx: &mut Cx<Self>) {
        if self.panel.initial_files.is_empty() {
            return;
        }
        let names = std::mem::take(&mut self.panel.initial_files);
        let mut rows = self.items.iter().enumerate().filter(|(_, item)| !item.is_dir && names.contains(&item.raw_name)).map(|(index, _)| index);
        let Some(first) = rows.next() else { return };
        {
            let mut state = self.list.state_mut();
            state.select(first);
            if state.multiple {
                state.selected.extend(rows);
            }
        }
        self.list.reveal(cx, first);
        self.list.focus(cx);
        self.look_follows();
    }

    /// Lists the folder shown (again), on a worker.
    fn list_again(&mut self, cx: &mut Cx<Self>) {
        if self.listing {
            self.relist = true;
            return;
        }
        self.listing = true;
        let visit = self.visit;
        let dir = self.panel.dir.clone();
        let filters = self.panel.filters.clone();
        let writable = cx.messenger();
        cx.work(
            move || {
                let listed = read(&dir, &filters);
                // (Whether New Folder can make one here, asked with the listing.)
                let can = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dir.as_os_str()))
                    // SAFETY: a path held through the call.
                    .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } == 0);
                writable.send(PanelMsg::Writable(dir.clone(), can));
                (dir, listed)
            },
            move |(dir, listed)| PanelMsg::Listed(visit, dir, listed),
        );
    }

    /// Whether New Folder is offered here (Save and Folder panels), and on.
    fn new_folder_shown(&self) -> bool {
        matches!(self.panel.mode, Mode::Save | Mode::Folder)
    }

    /// `text` to edit, all of it selected, as the name of `folder` in its row.
    fn edit_folder_name(&mut self, folder: MadeFolder, text: String, cx: &mut Cx<Self>) {
        let field = text_field(cx, |f| f.keeps_enter().name("Name"));
        field.update(cx, |f, cx| {
            let all = text.len();
            f.set_text(text, cx);
            f.set_selection(0..all, cx);
        });
        cx.subscribe(&field, |_: &mut PanelView, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Entered) {
                cx.send(PanelMsg::NameDone);
            }
        });
        field.focus(cx);
        self.naming = Some(Naming { folder, field });
        cx.invalidate();
    }

    /// New Folder: "New Folder" ("New Folder 2", …) made in the folder shown, on a worker.
    fn new_folder(&mut self, cx: &mut Cx<Self>) {
        if !self.new_folder_shown() || !self.writable || self.being_named() || self.confirm.is_some() || self.card.is_some() {
            return;
        }
        let (dir, visit) = (self.panel.dir.clone(), self.visit);
        let base = crate::words::tr("New Folder").to_owned();
        self.making = true;
        cx.invalidate();
        cx.work(
            move || {
                (1..=1000u32)
                    .map(|n| if n == 1 { base.clone() } else { format!("{base} {n}") })
                    .find_map(|name| match std::fs::create_dir(dir.join(&name)) {
                        Ok(()) => Some(MadeFolder::at(&dir, name.into()).map_err(|e| e.to_string())),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                        Err(e) => Some(Err(e.to_string())),
                    })
                    .unwrap_or_else(|| Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).to_string()))
            },
            move |made| PanelMsg::FolderMade(visit, made),
        );
    }

    /// Whether New Folder's folder is still to be made, or to have its name: one of this visit,
    /// or the one gone into, where another can't be made till it is known by which name.
    fn being_named(&self) -> bool {
        let to_name = self.new_folder.as_ref().is_some_and(|(_, edit)| *edit);
        self.making || to_name || self.naming.is_some() || self.waits_for_name(&self.panel.dir)
    }

    /// Whether `path` is to be known only once a folder has its name, or one made here has.
    fn waits_for_name(&self, path: &Path) -> bool {
        self.renaming.iter().any(|r| r.visit == self.visit || path.starts_with(&r.from))
    }

    /// The one row selected.
    fn selected_row(&self) -> Option<&Item> {
        self.list.state().single().and_then(|i| self.items.get(i))
    }

    /// The folder New Folder made, once listed: selected, and its name edited (all of it
    /// selected, to type over) if it was just made. One just named that the list leaves out
    /// (its name starts with a dot) is gone into instead, so that Select takes it. A row
    /// chosen since it was named stays chosen.
    fn select_new_folder(&mut self, cx: &mut Cx<Self>) {
        let Some((folder, edit)) = self.new_folder.take() else { return };
        if !edit && self.selected_row().is_some_and(|it| it.raw_name != folder.raw) {
            return;
        }
        let Some(row) = self.items.iter().position(|it| it.is_dir && it.raw_name == folder.raw) else {
            // (A listing begun before it was made, or named, can come after: the next has it.)
            if self.relist {
                self.new_folder = Some((folder, edit));
            } else if !edit {
                self.go(self.panel.dir.join(folder.raw), true, cx);
            }
            return;
        };
        self.list.state_mut().select(row);
        self.list.reveal(cx, row);
        if !edit {
            self.list.focus(cx);
            return cx.invalidate();
        }
        let name = files::display_basename(&folder.raw);
        self.edit_folder_name(folder, name, cx);
    }

    /// A new folder's name edited: taken (`commit`, renamed on a worker, never over what
    /// has the name) or kept. Then, to `choose` it: in Save, the panel goes into it; in
    /// Folder, it stays selected for Select. (Not when the edit ended because the person
    /// chose another row or went to another folder: what they chose stays chosen.)
    fn name_done(&mut self, commit: bool, choose: bool, cx: &mut Cx<Self>) {
        let Some(naming) = self.naming.take() else { return };
        self.refused = None;
        // (The edit's field goes, and with it the keyboard it had: back to where the panel
        // opened with it.)
        if naming.field.is_focused(cx) {
            match &self.name {
                Some(f) => f.focus(cx),
                None => self.list.focus(cx),
            }
        }
        let typed = naming.field.read(cx).text().to_owned();
        let (dir, visit) = (self.panel.dir.clone(), self.visit);
        let folder = naming.folder;
        let kept = !commit || typed.is_empty() || typed == files::display_basename(&folder.raw);
        if kept && !choose {
            return self.folder_named(folder, false, cx);
        }
        // (The name it has: chosen only while that is still the folder that was made.)
        let typed = if kept { files::display_basename(&folder.raw) } else { typed };
        self.renaming.push(Renaming { visit, from: dir.join(&folder.raw) });
        cx.work(
            move || {
                let gone = || Some((crate::words::tr("It isn’t there any more.").to_owned(), false));
                let refused = if kept {
                    None
                } else if typed.contains(['/', '\0']) || typed == "." || typed == ".." {
                    Some((crate::words::tr("A name can’t contain “/”.").to_owned(), true))
                } else {
                    folder.rename(&dir, OsStr::new(&typed)).err().map(|e| match e.kind() {
                        std::io::ErrorKind::AlreadyExists => (olo_kit_base::tr!("There’s already an item named “{}” in this folder.", typed), true),
                        std::io::ErrorKind::NotFound => (crate::words::tr("It isn’t there any more.").to_owned(), false),
                        _ => (e.to_string(), true),
                    })
                };
                #[cfg(test)]
                tests::meanwhile(&dir, "answered");
                // (The name it has now, by which it is chosen where Select was pressed: only while
                // it is still the folder there. The first name is looked at once for all.)
                let first = folder.look(&dir, &folder.raw);
                let now = if kept || refused.is_some() { first } else { folder.look(&dir, OsStr::new(&typed)) };
                let refused = if now == Some(true) { refused } else { gone() };
                let taken = first == Some(false);
                Named { dir, visit, folder, typed, choose, refused, taken }
            },
            PanelMsg::FolderNamed,
        );
        cx.invalidate();
    }

    /// The new folder has the name typed for it, or not. A name refused is there to edit
    /// again, unless the person has gone on to another row; in another folder, or this one
    /// gone back to, nothing is said of it and it isn't chosen. Select or Save, pressed meanwhile,
    /// is done now: for the folder itself, or one in it, only where that one is known to be, never
    /// for what has its old name since.
    fn folder_renamed(&mut self, named: Named, cx: &mut Cx<Self>) {
        let Named { dir, visit, mut folder, typed, choose, refused, taken } = named;
        let from = dir.join(&folder.raw);
        self.renaming.retain(|r| r.visit != visit || r.from != from);
        let here = visit == self.visit;
        let pressed = std::mem::take(&mut self.pressed);
        // (What it was pressed for, from the folder on, but for the folder just named here.)
        let within = self.chosen().strip_prefix(&from).ok().filter(|_| pressed && !(here && choose)).map(Path::to_owned);
        if let Some((why, again)) = refused {
            // (Another has its name by now: it can't be named again, nor chosen by that.)
            let (why, again) = if again && taken { (crate::words::tr("It isn’t there any more.").to_owned(), false) } else { (why, again) };
            if !here {
                if pressed && (again || within.is_none()) {
                    self.ok(cx);
                } else if pressed {
                    self.refused = Some(why.into());
                    self.clear_row_selection();
                    self.list_again(cx);
                }
                return cx.invalidate();
            }
            self.refused = Some(why.into());
            let still = self.selected_row().is_some_and(|it| it.is_dir && it.raw_name == folder.raw);
            if again && choose && still && self.naming.is_none() {
                self.edit_folder_name(folder, typed, cx);
            } else {
                // (Another has the name by now: Select isn't to take that one for it.)
                if !again && still {
                    self.clear_row_selection();
                }
                self.list.focus(cx);
                self.list_again(cx);
            }
            return cx.invalidate();
        }
        let was = std::mem::replace(&mut folder.raw, typed.into());
        // (Its row by the name it has now, till the folder is listed again. In a folder gone back
        // to, another can have the old name by now, and a row of its own.)
        if here || (dir == self.panel.dir && !taken) {
            for it in self.all.iter_mut().chain(Rc::make_mut(&mut self.items)).filter(|it| it.is_dir && it.raw_name == was) {
                it.name = files::display_basename(&folder.raw);
                it.raw_name.clone_from(&folder.raw);
            }
        }
        if taken && within.is_some() {
            // (Another has the old name: which of them it was pressed for can't be told.)
            self.refused = Some(crate::words::tr("It isn’t there any more.").into());
            self.clear_row_selection();
            self.list_again(cx);
            return cx.invalidate();
        }
        if here {
            self.folder_named(folder, choose, cx);
            if pressed {
                self.ok(cx);
            }
            return;
        }
        let now = |within: &Path| -> PathBuf { dir.join(&folder.raw).components().chain(within.components()).collect() };
        if dir == self.panel.dir {
            self.list_again(cx);
        } else if !taken
            && was != folder.raw
            && let Ok(within) = self.panel.dir.strip_prefix(&from)
        {
            // (Gone into while it was given its name.)
            self.go(now(within), true, cx);
        }
        match within.map(|within| now(&within)).filter(|chosen| *chosen != self.chosen()) {
            // (A row of the folder gone into, which is listed again.)
            Some(chosen) if self.panel.mode == Mode::Folder => {
                if !self.waits_for_name(&chosen) {
                    self.finish(PanelResult::Chosen(chosen), cx);
                }
            }
            _ if pressed => self.ok(cx),
            _ => {}
        }
    }

    /// The new folder, in the folder shown, has its name: to `choose` it, Save goes into it
    /// and Folder selects it, where no other row has been chosen since.
    fn folder_named(&mut self, folder: MadeFolder, choose: bool, cx: &mut Cx<Self>) {
        let choose = choose && self.selected_row().is_none_or(|it| it.raw_name == folder.raw);
        if choose && self.panel.mode == Mode::Save {
            return self.go(self.panel.dir.join(folder.raw), true, cx);
        }
        self.new_folder = choose.then_some((folder, false));
        self.list_again(cx);
        cx.invalidate();
    }

    /// Space: the selected file shown in the Viewer, or (shown already)
    /// put away.
    fn toggle_look(&mut self, path: Option<PathBuf>, cx: &mut Cx<Self>) {
        if self.put_look_away() {
            return;
        }
        let Some(path) = path else { return };
        // Over the panel (else it opens wherever a new window would); its arrows' asks
        // are each a step through the panel's list.
        let steps = cx.messenger();
        self.look = crate::look::Look::open(&path, self.over.as_deref(), move |said| {
            if let crate::look::Said::Step(by) = said {
                steps.send(PanelMsg::LookStep(by));
            }
        });
        if self.look.is_none() {
            tracing::warn!("file panel: no olo-viewer to look with");
        }
    }

    /// The file selected (one, not a folder), where it is.
    fn selected_file(&self) -> Option<PathBuf> {
        self.list.state().single().and_then(|i| self.items.get(i)).filter(|it| !it.is_dir).map(|it| self.panel.dir.join(&it.raw_name))
    }

    /// The look's arrow: the selection to the file `by` files on (folders
    /// passed over), and the look shown it.
    fn look_step(&mut self, by: isize, cx: &mut Cx<Self>) {
        let Some(at) = self.list.state().single() else { return };
        let mut i = at as isize;
        loop {
            i += by.signum();
            match usize::try_from(i).ok().and_then(|i| self.items.get(i)) {
                None => return,
                Some(it) if it.is_dir => continue,
                Some(_) => break,
            }
        }
        let i = i as usize;
        self.list.state_mut().select(i);
        self.list.reveal(cx, i);
        self.look_follows();
        cx.invalidate();
    }

    /// The look, if it's up, shown what's selected now.
    fn look_follows(&mut self) {
        let Some(path) = self.selected_file() else { return };
        if let Some(look) = &self.look {
            look.show(&path, ());
        }
    }

    /// The Viewer put away, if it was up (and still is).
    fn put_look_away(&mut self) -> bool {
        self.look.take().is_some_and(crate::look::Look::close)
    }

    /// An item's menu (the selection's, the item right-clicked in it):
    /// Quick Look, Open With ▸ (`open_with`), Show in Tracker.
    fn context_menu(&mut self, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let chosen: Vec<Item> = self.list.state().selected.iter().filter_map(|&i| self.items.get(i)).cloned().collect();
        let Some(first) = chosen.first() else { return };
        let entries = chosen.iter().map(|it| (self.panel.dir.join(&it.raw_name), it.is_dir)).collect::<Vec<_>>();
        let mut m = Menu::new("");
        let one_utf8 = entries.len() == 1 && entries[0].0.to_str().is_some();
        if one_utf8 && !first.is_dir {
            m = m.item("Quick Look", "quick-look");
        }
        let kind = open_with::kind_of(chosen.iter().map(|it| (it.name.as_str(), it.is_dir)));
        if let Some(sub) = kind.as_deref().and_then(open_with::menu) {
            m = m.submenu(sub);
        }
        if one_utf8 {
            m = m.separator().item("Show in Tracker", olo_kit_base::tracker::COMMAND);
        }
        let target = Rc::new(RowMenu { kind, entries });
        self.menu_for = Some(target.clone());
        let visit = self.visit;
        let chose = cx.listener(move |v, command: &str, cx| {
            if v.visit == visit && v.menu_for.as_ref().is_some_and(|m| Rc::ptr_eq(m, &target)) {
                v.message(PanelMsg::Menu(command.to_owned()), cx);
            }
        });
        menu::context_menu(cx, m, at, chose);
    }

    fn menu_chose(&mut self, command: &str, cx: &mut Cx<Self>) {
        let Some(target) = self.menu_for.take() else { return };
        let mut missing: HashSet<_> = target.entries.iter().filter_map(|(path, is_dir)| path.file_name().map(|name| (name, *is_dir))).collect();
        for it in self.items.iter() {
            missing.remove(&(it.raw_name.as_os_str(), it.is_dir));
            if missing.is_empty() {
                break;
            }
        }
        if !missing.is_empty() {
            return;
        }
        match command {
            "quick-look" => self.toggle_look(target.entries.first().map(|(path, _)| path.clone()), cx),
            olo_kit_base::tracker::COMMAND => {
                if let Some((p, _)) = target.entries.first()
                    && p.to_str().is_some()
                    && let Err(e) = olo_kit_base::tracker::open(p)
                {
                    tracing::warn!("file panel: show in Tracker: {e}");
                }
            }
            c if open_with::is_command(c) => {
                if let Some(kind) = &target.kind {
                    open_with::run(c, kind.clone(), target.entries.iter().map(|(path, _)| path.clone()).collect());
                }
            }
            _ => {}
        }
    }

    /// The items an Open panel can confirm, as paths.
    fn selected_files(&self) -> Vec<PathBuf> {
        self.list.state().selected.iter().filter_map(|&i| self.items.get(i)).filter(|it| !it.is_dir || self.panel.pick_folders).map(|it| self.panel.dir.join(&it.raw_name)).collect()
    }

    /// The answer for an Open panel choosing `paths`.
    fn opened(&self, paths: Vec<PathBuf>) -> Option<PanelResult> {
        match (self.panel.multiple, paths.len()) {
            (_, 0) => None,
            (true, _) => Some(PanelResult::Several(paths)),
            (false, _) => paths.into_iter().next().map(PanelResult::Chosen),
        }
    }

    fn save_name<'a>(&'a self, text: &'a str) -> &'a OsStr {
        self.row_name.as_deref().unwrap_or_else(|| OsStr::new(text))
    }

    fn valid_save_name(&self, text: &str) -> bool {
        (self.row_name.is_some() || !text.trim().is_empty()) && !self.save_name(text).as_encoded_bytes().iter().any(|&byte| matches!(byte, b'/' | 0))
    }

    /// Save: the path, or ask first if it exists (or the app's question).
    /// While a question is up, its answer (Return answers it).
    fn save(&mut self, cx: &mut Cx<Self>) {
        if self.card.is_some() || self.confirm.is_some() {
            return self.replace(true, cx);
        }
        // (The format the name says, however the name got there.)
        self.named(cx);
        if self.checking() {
            return;
        }
        let Some(field) = &self.name else { return };
        let text = field.read(cx).text();
        if !self.valid_save_name(text) {
            return;
        }
        let mut name = self.save_name(text).to_owned();
        // A format whose files are told by their names: a name without
        // one of its extensions gets the first, in the field first.
        if let Some(ext) = self.format_extensions().filter(|e| e.added && !extension_of(&name).is_some_and(|x| e.extensions.contains(&x))).and_then(|e| e.extensions.first().cloned()) {
            let suffix = format!(".{ext}");
            let shown = format!("{text}{suffix}");
            name.push(suffix);
            field.update(cx, |f, cx| f.set_text(shown, cx));
            if self.row_name.is_some() {
                self.row_name = Some(name.clone());
            }
            // (The name as the panel took it: Save pressed again with
            // nothing typed is the same check.)
            self.last_name = Some(name.clone());
        }
        // (The app's check and the file there are looked at on a worker:
        // a folder on a slow disk doesn't hold the panel.)
        let path = self.panel.dir.join(&name);
        let check = self.panel.check.clone().unwrap_or_else(|| Arc::new(|_: &Path, _: &[Choice]| Verdict::Go));
        self.check(path, Some(check), false, cx);
    }

    /// A question's answer: the path, or the fields back as they were.
    fn replace(&mut self, yes: bool, cx: &mut Cx<Self>) {
        // (Not while what the note says is being worked out: the answer
        // is checked against the note.)
        if yes && self.checking() {
            return;
        }
        let (card, confirm) = (self.card.take(), self.confirm.take());
        match (yes, card, confirm) {
            (true, Some((card, path, again)), _) => self.answer(PanelResult::Chosen(path), None, Some(card.tag), again, cx),
            (true, None, Some((path, replacing, again))) => self.answer(PanelResult::Chosen(path), replacing, None, again, cx),
            // (Its Cancel, clicked, had the keyboard and is gone: the name
            // takes it back, for typing and Escape.)
            (false, card, confirm) => {
                if (card.is_some() || confirm.is_some())
                    && let Some(f) = &self.name
                {
                    f.focus(cx);
                }
                cx.invalidate();
            }
            _ => cx.invalidate(),
        }
    }

    /// Whether Save waits for the note of the format chosen: it is being
    /// worked out, or the notes the panel has are another folder's.
    fn checking(&self) -> bool {
        if self.panel.notes.is_empty() {
            return false;
        }
        self.panel.notes_dir.as_ref() != Some(&self.panel.dir) || self.chosen_format().is_some_and(|id| self.panel.notes.iter().any(|(o, n)| *o == id && matches!(n, Note::Checking(_))))
    }

    /// The note shown for the format chosen.
    fn note_shown(&self) -> Option<Note> {
        let id = self.chosen_format()?;
        self.panel.notes.iter().find(|(o, _)| *o == id).map(|(_, n)| n.clone())
    }

    /// The id of the format chosen.
    fn chosen_format(&self) -> Option<String> {
        let (i, _) = self.panel.format.as_ref()?;
        self.panel.choices.get(*i).map(|ch| ch.value.clone())
    }

    /// The extensions of the format chosen.
    fn format_extensions(&self) -> Option<Extensions> {
        let id = self.chosen_format()?;
        let (_, all) = self.panel.format.as_ref()?;
        all.iter().find(|e| e.option == id).cloned()
    }

    /// The format chosen in the pop-up: the name given its extension in
    /// place of another format's (or after its own, when it has none of
    /// theirs). A caret or a selection in the name before it stays; one
    /// that reached into the extension ends at the name's end.
    fn format_chosen(&mut self, cx: &mut Cx<Self>) {
        let (Some(field), Some(ext), Some((_, all))) = (&self.name, self.format_extensions(), self.panel.format.clone()) else { return };
        let Some(new) = ext.extensions.first() else { return };
        let (name, selected) = {
            let f = field.read(cx);
            (f.text().to_owned(), f.selection())
        };
        let current = extension_of(self.save_name(&name));
        if current.as_ref().is_some_and(|x| ext.extensions.contains(x)) {
            return;
        }
        let known = current.is_some_and(|x| all.iter().any(|e| e.extensions.contains(&x)));
        let stem = if known { extension_at(&name).unwrap_or(name.len()) } else { name.len() };
        let renamed = format!("{}.{new}", &name[..stem]);
        let end = renamed.len();
        let keep = |at: usize| if at <= stem { at } else { end };
        field.update(cx, |f, cx| {
            f.set_text(renamed, cx);
            f.set_selection(keep(selected.start)..keep(selected.end), cx);
        });
        if let Some(raw) = &mut self.row_name {
            if known {
                *raw = Path::new(raw).with_extension(new).into_os_string();
            } else {
                raw.push(format!(".{new}"));
            }
        }
    }

    /// Save's name changed, typed or set from the list or Go to File or
    /// Folder: a question about another name goes, and a name with a
    /// format's extension chooses that format.
    fn named(&mut self, cx: &mut Cx<Self>) {
        let Some(field) = &self.name else { return };
        let name = self.save_name(field.read(cx).text()).to_owned();
        // (Save presses it again: only a new name makes a check under
        // way stale.)
        if self.last_name.as_ref() != Some(&name) {
            self.last_name = Some(name.clone());
            self.refused = None;
            self.reopening = None;
            self.stale();
            cx.invalidate();
        }
        let path = self.panel.dir.join(&name);
        if self.card.as_ref().is_some_and(|(_, asked, _)| *asked != path) || self.confirm.as_ref().is_some_and(|(asked, _, _)| *asked != path) {
            self.card = None;
            self.confirm = None;
            cx.invalidate();
        }
        let Some((i, all)) = self.panel.format.clone() else { return };
        let Some(x) = extension_of(&name) else { return };
        let Some(e) = all.iter().find(|e| e.extensions.contains(&x)) else { return };
        if let Some(ch) = self.panel.choices.get_mut(i)
            && ch.value != e.option
        {
            ch.value = e.option.clone();
            self.changed();
            cx.invalidate();
        }
    }

    /// `name` put in Save's field by the app's check that refused the one
    /// typed or opened from the list (`Verdict::RefuseAs`), its stem
    /// selected to type over. The refusal stays until the name changes
    /// again.
    fn propose(&mut self, name: String, cx: &mut Cx<Self>) {
        let Some(field) = &self.name else { return };
        let stem = extension_at(&name).unwrap_or(name.len());
        // (The name it is now: taken as it, the refusal isn't cleared.)
        self.row_name = None;
        self.last_name = Some(name.clone().into());
        field.update(cx, |f, cx| {
            f.set_text(name, cx);
            f.set_selection(0..stem, cx);
        });
        // (The keyboard goes to the name, from the list too, so Return
        // saves the name proposed and typing replaces its stem.)
        field.focus(cx);
        self.named(cx);
    }

    /// Put the basename in the Save field and keep its exact bytes.
    fn name_set(&mut self, name: OsString, cx: &mut Cx<Self>) {
        if let Some(field) = &self.name {
            let shown = files::display_basename(&name);
            self.row_name = Some(name);
            field.update(cx, |f, cx| {
                f.set_text(shown, cx);
                f.caret_to_end(cx);
            });
        }
        self.named(cx);
    }

    /// The app told of the folder and the choices, when it asked to be.
    fn changed(&self) {
        if let Some(on_change) = &self.panel.on_change {
            on_change(&self.panel.dir, &self.panel.choices);
        }
    }

    /// Answers, then closes the window it's in.
    fn finish(&mut self, result: PanelResult, cx: &mut Cx<Self>) {
        self.answer(result, None, None, false, cx);
    }

    fn answer(&mut self, result: PanelResult, replacing: Option<files::Identity>, card: Option<String>, again: bool, cx: &mut Cx<Self>) {
        let Some(f) = self.on_done.take() else { return };
        self.put_look_away();
        if let Some(w) = self.go_to.take() {
            w.close();
        }
        let size = cx.viewport_size();
        let note = self.note_shown();
        f(Answer {
            result,
            filter: self.filter(),
            choices: self.panel.choices.clone(),
            dir: self.panel.dir.clone(),
            replacing,
            card,
            again,
            note,
            size: (f32::from(size.width), f32::from(size.height)),
        });
        cx.close_window();
    }

    fn open_row(&mut self, row: usize, cx: &mut Cx<Self>) {
        let Some(it) = self.items.get(row).cloned() else { return };
        if it.is_dir {
            let d = self.panel.dir.join(&it.raw_name);
            self.go(d, true, cx);
        } else if self.panel.mode == Mode::Open {
            // The row opened, with the rest selected if it's one of them.
            let mut paths = self.selected_files();
            let path = self.panel.dir.join(&it.raw_name);
            if !paths.contains(&path) {
                paths = vec![path];
            }
            if let Some(r) = self.opened(paths) {
                self.finish(r, cx);
            }
        } else if self.panel.mode == Mode::Save {
            // (A file opened is a new answer: never the yes to a question
            // up about another.)
            self.card = None;
            self.confirm = None;
            self.name_set(it.raw_name, cx);
            self.save(cx);
        }
    }

    /// The folder Select answers with: the row selected, the new folder just named though the
    /// list hasn't it yet, or the folder shown.
    fn picked(&self) -> PathBuf {
        let named = self.new_folder.as_ref().map(|(folder, _)| &folder.raw);
        let name = self.selected_row().map(|it| &it.raw_name).or(named);
        name.map_or_else(|| self.panel.dir.clone(), |name| self.panel.dir.join(name))
    }

    /// The folder Select takes, or the one Save saves in.
    fn chosen(&self) -> PathBuf {
        if self.panel.mode == Mode::Folder { self.picked() } else { self.panel.dir.clone() }
    }

    fn ok(&mut self, cx: &mut Cx<Self>) {
        // (A new folder's name being edited is taken first: the folder is then chosen as
        // named. One being given its name is chosen by that, once it has it; one made and not
        // in the list yet has the name it was made with.)
        if let Some((folder, _)) = self.new_folder.take_if(|(_, edit)| *edit) {
            self.clear_row_selection();
            let name = files::display_basename(&folder.raw);
            self.edit_folder_name(folder, name, cx);
        }
        if self.naming.is_some() {
            return self.name_done(true, true, cx);
        }
        // (One not made yet too: never the folder shown, or the row chosen before it. What has
        // nothing to do with a folder still being named elsewhere doesn't wait for it.)
        let chosen = self.chosen();
        if self.making || self.waits_for_name(&chosen) {
            self.pressed = true;
            return;
        }
        match self.panel.mode {
            Mode::Save => self.save(cx),
            Mode::Folder => self.finish(PanelResult::Chosen(chosen), cx),
            Mode::Open => {
                let files = self.selected_files();
                let single = self.list.state().single().and_then(|i| self.items.get(i)).cloned();
                if !files.is_empty() {
                    if let Some(r) = self.opened(files) {
                        self.finish(r, cx);
                    }
                } else if let Some(it) = single
                    && it.is_dir
                {
                    let d = self.panel.dir.join(&it.raw_name);
                    self.go(d, true, cx);
                }
            }
        }
    }

    /// The folder pop-up: the folders it is in, the standard ones,
    /// favourites (this one added or taken away) and the ones gone to
    /// lately.
    fn places_menu(&self) -> (Menu, Vec<PlaceAction>) {
        let dir = &self.panel.dir;
        let saved = places::load();
        let mut menu = Menu::new("");
        let mut targets = Vec::new();
        let mut command = |target| {
            let command = targets.len().to_string();
            targets.push(target);
            command
        };
        for a in dir.ancestors().skip(1) {
            menu = menu.item(places::label(a), command(PlaceAction::Ancestor(a.to_owned()))).icon("folder");
        }
        menu = menu.separator();
        for (label, d) in places::standard() {
            let icon = if d == home() { "home" } else { "folder" };
            menu = menu.item(label, command(PlaceAction::Folder(d))).icon(icon);
        }
        let mut favorites = Menu::new("Favorites");
        for f in saved.favorites.iter().filter(|f| f.is_dir()) {
            favorites = favorites.item(places::label(f), command(PlaceAction::Folder(f.clone()))).icon("folder");
        }
        let favorite = saved.favorites.contains(dir);
        if !saved.favorites.is_empty() {
            favorites = favorites.separator();
        }
        let here = places::label(dir);
        let change = command(PlaceAction::Favorite(dir.clone(), !favorite));
        favorites = if favorite { favorites.item(format!("Remove “{here}” from Favorites"), change) } else { favorites.item(format!("Add “{here}” to Favorites"), change) };
        menu = menu.separator().submenu(favorites);
        let recent: Vec<&PathBuf> = saved.recent.iter().filter(|r| *r != dir && r.is_dir()).collect();
        if !recent.is_empty() {
            let mut sub = Menu::new("Recent Folders");
            for r in recent {
                sub = sub.item(places::label(r), command(PlaceAction::Folder(r.clone()))).icon("folder");
            }
            menu = menu.submenu(sub);
        }
        (menu, targets)
    }

    fn chose_place(&mut self, action: &PlaceAction, cx: &mut Cx<Self>) {
        match action {
            PlaceAction::Ancestor(dir) => self.go(dir.clone(), true, cx),
            PlaceAction::Folder(dir) if dir.is_dir() => self.go(dir.clone(), true, cx),
            PlaceAction::Favorite(dir, on) => {
                let (dir, on) = (dir.clone(), *on);
                std::thread::spawn(move || places::set_favorite(&dir, on));
            }
            PlaceAction::Folder(_) => {}
        }
    }
}

impl View for PanelView {
    type Message = PanelMsg;

    fn message(&mut self, message: PanelMsg, cx: &mut Cx<Self>) {
        match message {
            PanelMsg::Changed => self.list_again(cx),
            PanelMsg::Listed(visit, dir, listed) => {
                if self.visit != visit || self.panel.dir != dir {
                    return;
                }
                self.listing = false;
                self.loading = false;
                match listed {
                    Ok(items) => {
                        self.all = items;
                        self.error = None;
                        self.refilter(cx);
                        self.select_gone_to(cx);
                        self.select_new_folder(cx);
                    }
                    Err(e) => {
                        self.clear_rows();
                        self.error = Some(e);
                        self.panel.initial_files.clear();
                        self.new_folder = None;
                    }
                }
                if std::mem::take(&mut self.relist) {
                    self.list_again(cx);
                }
                cx.invalidate();
                self.rested();
            }
            PanelMsg::GoTo(path) => self.went_to(path, cx),
            PanelMsg::NewFolder => self.new_folder(cx),
            // (Gone to another folder since, and back or not: it is there, and no more.)
            PanelMsg::FolderMade(visit, _) if visit != self.visit => {}
            PanelMsg::FolderMade(_, made) => {
                self.making = false;
                let pressed = std::mem::take(&mut self.pressed);
                match made {
                    Ok(folder) => {
                        self.refused = None;
                        self.new_folder = Some((folder, true));
                        self.list_again(cx);
                        if pressed {
                            self.ok(cx);
                        }
                    }
                    Err(why) => {
                        self.refused = Some(olo_kit_base::tr!("Couldn’t make a folder here: {}", why).into());
                        cx.invalidate();
                    }
                }
            }
            PanelMsg::NameDone => self.name_done(true, true, cx),
            PanelMsg::FolderNamed(named) => self.folder_renamed(named, cx),
            PanelMsg::Writable(dir, can) => {
                if dir == self.panel.dir && self.writable != can {
                    self.writable = can;
                    cx.invalidate();
                }
            }
            PanelMsg::LookStep(by) => self.look_step(by, cx),
            PanelMsg::Exported(handle) => self.over = handle,
            PanelMsg::Sorted => {
                // Kept for the app's next panel, off the looper.
                if let Some((column, up)) = self.list.state().sort
                    && let Some(title) = COLUMNS.get(column)
                {
                    let app = self.panel.app.clone();
                    std::thread::spawn(move || places::sorted(&app, title, up));
                }
                self.refilter(cx)
            }
            PanelMsg::Selected => {
                // (A name being edited is taken when another row is chosen, as Tracker's.)
                if self.naming.as_ref().is_some_and(|n| self.selected_row().is_none_or(|it| it.raw_name != n.folder.raw)) {
                    self.name_done(true, false, cx);
                }
                // A look up follows the selection.
                self.look_follows();
                // Save: a file chosen gives its name.
                let picked = self.list.state().single().and_then(|i| self.items.get(i)).filter(|it| !it.is_dir).cloned();
                if self.panel.mode == Mode::Save && self.name.is_some() {
                    match picked {
                        Some(it) => self.name_set(it.raw_name, cx),
                        // (A folder chosen, or none: the question about a
                        // file goes, asked or waiting to be, and a check
                        // under way no longer answers. The name and the
                        // format stay.)
                        None if self.card.is_some() || self.confirm.is_some() || self.checking_name.is_some() || self.refused.is_some() || self.reopening.is_some() => {
                            self.card = None;
                            self.confirm = None;
                            self.refused = None;
                            self.reopening = None;
                            self.stale();
                        }
                        None => {}
                    }
                }
                cx.invalidate();
            }
            PanelMsg::Open(row) => self.open_row(row, cx),
            PanelMsg::Context(at) => self.context_menu(at, cx),
            PanelMsg::Menu(command) => self.menu_chose(&command, cx),
            PanelMsg::PathMenu(at) => {
                let (menu, targets) = self.places_menu();
                let visit = self.visit;
                let chose = cx.listener(move |v, choice: &str, cx| {
                    if v.visit == visit
                        && let Some(action) = choice.parse::<usize>().ok().and_then(|i| targets.get(i))
                    {
                        v.chose_place(action, cx);
                    }
                });
                menu::popup(cx, menu, at, Corner::BottomLeft, chose);
            }
            PanelMsg::Home => self.go(home(), true, cx),
            PanelMsg::Choice(i, value) => {
                if let Some(ch) = self.panel.choices.get_mut(i) {
                    ch.value = value;
                }
                // (A question was asked with the choices as they were.)
                self.card = None;
                self.confirm = None;
                self.refused = None;
                self.reopening = None;
                self.stale();
                if self.panel.format.as_ref().is_some_and(|(f, _)| *f == i) {
                    self.format_chosen(cx);
                }
                self.changed();
                cx.invalidate();
            }
            PanelMsg::Named => {
                self.row_name = None;
                self.named(cx);
            }
            PanelMsg::Reason(reason) => {
                self.panel.reason = Some(reason);
                cx.invalidate();
            }
            PanelMsg::Checked(asked, path, checked) => self.checked(asked, path, checked, cx),
            PanelMsg::Notes(notes, dir) => {
                // (A question is answered with the note shown: it goes,
                // back to the fields, when the note for the format chosen
                // changes, and is asked again when Save is.)
                let shown = self.note_shown();
                self.panel.notes = notes;
                self.panel.notes_dir = Some(dir);
                // (A check under way answers for the note it began with
                // too: it no longer answers, and a panel opened again
                // asks once the notes are ready again.)
                if (self.card.is_some() || self.confirm.is_some() || self.checking_name.is_some()) && self.note_shown() != shown {
                    if let (Some(_), Some((path, check, true))) = (self.checking_name, self.checking_what.clone()) {
                        self.reopening = Some((path, if check { Again::Check } else { Again::Question }));
                    }
                    self.card = None;
                    self.confirm = None;
                    self.stale();
                    if let Some(f) = &self.name {
                        f.focus(cx);
                    }
                }
                self.reopen(cx);
                cx.invalidate();
            }
            PanelMsg::Filter(k) => {
                self.panel.filter = k;
                self.refilter(cx);
            }
            PanelMsg::Save => self.save(cx),
            PanelMsg::Replace(yes) => self.replace(yes, cx),
            PanelMsg::Cancel => self.finish(PanelResult::Cancelled, cx),
            PanelMsg::Ok => self.ok(cx),
        }
    }

    /// Answered Cancelled if the window goes before an answer.
    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.put_look_away();
        if let Some(w) = self.go_to.take() {
            w.close();
        }
        if let Some(f) = self.on_done.take() {
            f(Answer {
                result: PanelResult::Cancelled,
                filter: self.filter(),
                choices: self.panel.choices.clone(),
                dir: self.panel.dir.clone(),
                replacing: None,
                card: None,
                again: false,
                note: None,
                size: self.panel.size.unwrap_or(PANEL_SIZE),
            });
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let language = crate::words::current().code;
        if self.language != language {
            self.language = language;
            if matches!(self.list.state().sort, Some((1, _))) {
                self.refilter(cx);
            }
        }
        let width = f32::from(cx.viewport_size().width) - 2.0 * m::WINDOW_INSET;

        // Top: where we are (a pop-up of the enclosing folders) and Home.
        let home_w = crate::widgets::button_width("Home", false).max(64.0);
        let path_w = width - home_w - m::SPACING;
        let dir = self.panel.dir.clone();
        let title: SharedString = dir.file_name().map_or_else(|| "/".to_string(), files::display_basename).into();
        let icon = if dir == home() { "home" } else { "folder" };
        let path_button = Button::new("").id("panel-path").min_width(path_w).on_click(cx.listener(|_: &mut Self, _: &ClickEvent, cx| {
            let at = cx.listener_bounds();
            cx.send(PanelMsg::PathMenu(at));
        }));
        let look = style::key((title.clone(), icon));
        let path_face = canvas(move |g, b| {
            let p = theme::palette();
            let ir = style::snap_centred(g, point(b.left() + px(16.0), b.center().y), 16.0, 16.0);
            icons::paint(g, ir, icon);
            style::label(g, ir.right() + px(m::TIGHT * 2.0), b.center().y, style::Align::Left, title.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::c(p.control_text));
            // A small down arrow at the right of the pop-up.
            let (ax, ay) = (b.right() - px(14.0), b.center().y);
            let mut path = PathBuilder::fill();
            path.move_to(point(ax - px(4.0), ay - px(2.0)));
            path.line_to(point(ax + px(4.0), ay - px(2.0)));
            path.line_to(point(ax, ay + px(2.0)));
            path.close();
            if let Ok(path) = path.build() {
                g.paint_path(path, style::c(p.control_text));
            }
        })
        .paint_key(look)
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .size_full();
        let top =
            div().flex().gap(px(m::SPACING)).child(div().relative().child(path_button).child(path_face)).child(Button::new("Home").min_width(home_w).on_click(cx.msg::<ClickEvent>(PanelMsg::Home)));

        // Give Name at least 120 pt. Kind gives up its extra room first.
        let (size_w, modified_w) = (size_width().max(72.0), modified_width());
        let room = (width - size_w - modified_w - SCROLL_BAR - 6.0).floor();
        let kind_w = kind_width().min((room - 120.0).max(96.0));
        let name_w = (room - kind_w).max(120.0);
        let columns = [Column::new(COLUMNS[0], name_w), Column::new(COLUMNS[1], kind_w), Column::new(COLUMNS[2], size_w).right(), Column::new(COLUMNS[3], modified_w)];
        let message = match (&self.error, self.loading) {
            (Some(e), _) => e.clone(),
            (None, true) => String::new(),
            (None, false) => crate::words::tr("No items").to_owned(),
        };
        // (A new folder's name being edited: the field over its name, inside the cell.)
        let naming = self.naming.as_ref().and_then(|n| {
            let row = self.items.iter().position(|it| it.is_dir && it.raw_name == n.folder.raw)?;
            let cell = self.list.cell_bounds(&columns, row, 0);
            let left = px(m::CELL_INSET + 16.0 + m::CELL_INSET - 4.0);
            let frame = canvas(|g, b| {
                let p = theme::palette();
                style::fill_rect(g, b, style::c(p.document_background));
                style::frame_rect(g, b, style::c(p.keyboard_navigation));
            })
            .absolute()
            .inset_0();
            let field = div()
                .absolute()
                .left(left)
                .top(px(1.0))
                .w(cell.size.width - left - px(1.0))
                .h(cell.size.height - px(2.0))
                .child(frame)
                .child(div().absolute().left(px(4.0)).right(px(1.0)).top_0().bottom_0().child(&n.field));
            Some((row, field))
        });
        let list = ColumnListView::new(cx, "file-panel", &self.list, columns, self.items.len(), |v: &PanelView, cell, g| {
            let Some(it) = v.items.get(cell.row) else { return };
            match cell.column {
                0 => {
                    let ir = style::snap_centred(g, point(cell.bounds.left() + px(m::CELL_INSET + 8.0), cell.bounds.center().y), 16.0, 16.0);
                    icons::paint(g, ir, if it.is_dir { "folder" } else { it.kind.icon() });
                    if v.naming.as_ref().is_some_and(|n| it.is_dir && n.folder.raw == it.raw_name) {
                        return;
                    }
                    // (Read by agents too, whole, as the row's name.)
                    cell.bounds = Bounds::from_corners(point(ir.right(), cell.bounds.top()), cell.bounds.bottom_right());
                    let inset = px(m::CELL_INSET);
                    let text = SharedString::from(it.name.clone());
                    style::label_distinct_name(
                        g,
                        cell.bounds.left() + inset,
                        cell.bounds.center().y,
                        cell.align,
                        text.clone(),
                        style::PLAIN_SIZE,
                        style::ui_font(FontWeight::NORMAL),
                        cell.text_color,
                        cell.bounds.size.width - inset * 2.0,
                        Some(&it.difference),
                    );
                    cell.say(text);
                }
                1 => cell.text(g, it.kind.display_name()),
                2 if !it.is_dir => cell.text(g, files::format_size(it.size)),
                2 => cell.text(g, "—"),
                _ => cell.text(g, files::format_time(it.modified)),
            }
        })
        .row_key(|v: &PanelView, row| {
            v.items
                .get(row)
                .map_or(0, |it| style::key((&it.raw_name, it.difference.key(), it.is_dir, it.size, it.modified, files::time_format(), v.naming.as_ref().is_some_and(|n| n.folder.raw == it.raw_name))))
        })
        .type_select(|v: &PanelView, row| v.items.get(row).map(|it| SharedString::from(it.name.clone())).unwrap_or_default())
        .empty_text(message)
        .on_open(self.row_action(cx, |row: &usize| PanelMsg::Open(*row)))
        .on_context(self.row_action(cx, |(_, at): &(usize, Point<Pixels>)| PanelMsg::Context(*at)))
        .on_select(self.row_action(cx, |_: &()| PanelMsg::Selected))
        .on_sort(self.row_action(cx, |_: &()| PanelMsg::Sorted));
        let list = match naming {
            Some((row, field)) => list.over_cell(row, 0, field),
            None => list,
        };

        let mut panel = div().size_full().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).child(top).child(div().flex_1().min_h_0().child(list));

        // The app's question, when one is up: it stands in for the whole
        // of the bottom (the reason, the fields, the note and the buttons).
        if let Some((card, _, _)) = &self.card {
            let tone = if card.warning { crate::widgets::Tone::Warning } else { crate::widgets::Tone::Note };
            let actions = crate::widgets::button_row()
                .child(Button::new("Cancel").on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(false))))
                .child(Button::new(card.action.clone()).default(true).enabled(!self.checking()).on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(true))));
            panel = panel.child(crate::widgets::alert_card(tone, card.title.clone(), card.detail.clone(), actions));
            return self.keys(panel, cx);
        }

        // Bottom: why it opened, the name (Save), the format and its note,
        // the app's choices and the buttons (with the Show pop-up).
        let refused = self.refused.clone().map(Reason::Refused);
        match refused.as_ref().or(self.panel.reason.as_ref()) {
            Some(Reason::Says(why)) => panel = panel.child(StringView::new(why.clone()).wrap(true)),
            Some(Reason::Refused(why)) => panel = panel.child(crate::widgets::inline_error(why.clone())),
            None => {}
        }
        let show = self.panel.filters.len() > 1 && self.panel.mode != Mode::Folder;
        let font = style::ui_font(FontWeight::NORMAL);
        // (With a format, its label and the name's share one divider: both
        // controls start at the same x.)
        let formats = self.panel.format.is_some();
        // (Measured as shown: the kit's own labels in the person's
        // language, an app's choices' as it gave them.)
        let labels: Vec<SharedString> = self
            .panel
            .choices
            .iter()
            .filter(|ch| !ch.options.is_empty())
            .map(|ch| crate::words::of(ch.label.clone()))
            .chain(show.then(|| crate::words::of("Show:")))
            .chain((formats && self.name.is_some()).then(|| crate::words::of("Save as:")))
            .collect();
        let divider = labels.iter().map(|l| f32::from(style::text_width(l.clone(), style::PLAIN_SIZE, font.clone())).ceil()).fold(0.0, f32::max) + m::LABEL_GAP;
        if let Some(field) = &self.name {
            let mut control = TextControl::new(cx, field).label("Save as:").width(width * 0.7);
            if formats {
                control = control.divider(divider);
            }
            panel = panel.child(div().w(px(width * 0.7)).child(control));
        }
        if let Some(message) = &self.panel.message {
            panel = panel.child(StringView::new(message.clone()).wrap(true));
        }
        for (i, ch) in self.panel.choices.iter().enumerate() {
            if ch.options.is_empty() {
                panel = panel.child(CheckBox::new(ch.label.clone(), ch.value == "true").id(format!("panel-choice-{i}")).on_toggle(cx.msg_with(move |on: &bool| PanelMsg::Choice(i, on.to_string()))));
            } else {
                let picked = ch.options.iter().position(|(o, _)| *o == ch.value).unwrap_or(0);
                let options: Vec<SharedString> = ch.options.iter().map(|(_, l)| l.clone().into()).collect();
                let ids: Vec<String> = ch.options.iter().map(|(o, _)| o.clone()).collect();
                panel = panel.child(
                    div().w(px(width * 0.7)).child(
                        MenuField::new(format!("panel-choice-{i}"), options, picked)
                            .label(ch.label.clone())
                            .divider(divider)
                            .on_change(cx.msg_with(move |k: &usize| PanelMsg::Choice(i, ids.get(*k).cloned().unwrap_or_default()))),
                    ),
                );
            }
            // The format's note: under its pop-up, from the pop-up's left
            // edge to the name field's right one, a tight step below it.
            if self.panel.format.as_ref().is_some_and(|(f, _)| *f == i)
                && let Some((_, note)) = self.panel.notes.iter().find(|(o, _)| *o == ch.value)
            {
                let quiet = |text: &SharedString| div().child(StringView::new(text.clone()).wrap(true).color(style::secondary_text(&theme::palette())));
                let note = match note {
                    Note::Checking(text) | Note::Keeps(text) => quiet(text),
                    Note::Loses(text) => crate::widgets::inline_warning(text.clone()),
                };
                panel = panel.child(div().w(px(width * 0.7)).pl(px(divider)).mt(px(m::TIGHT - m::SPACING)).child(note));
            }
        }
        let mut row = div().flex().items_center().gap(px(m::SPACING + 2.0)).h(px(m::CONTROL_HEIGHT));
        if let Some((existing, _, _)) = &self.confirm {
            let msg = olo_kit_base::tr!("“{}” already exists. Replace it?", files::display_basename(existing.file_name().unwrap_or_default()));
            let look = style::key(&msg);
            let said = msg.clone();
            let ask = canvas(move |g, b| {
                let p = theme::palette();
                style::label_fit(g, b.left(), b.center().y, style::Align::Left, msg.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), b.size.width);
            })
            .paint_key(look)
            .flex_1()
            .h_full()
            .agent("Alert", said);
            row = row
                .child(ask)
                .child(Button::new("Cancel").on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(false))))
                .child(Button::new("Replace").default(true).enabled(!self.checking()).on_click(cx.msg::<ClickEvent>(PanelMsg::Replace(true))));
        } else {
            let mut left = div().flex_1().flex().items_center().gap(px(m::SPACING + 2.0));
            // New Folder, at the row's left end (Save and Folder): dimmed where the folder
            // shown can't take one.
            if self.new_folder_shown() {
                let button = Button::new("New Folder").enabled(self.writable && !self.being_named()).on_click(cx.msg::<ClickEvent>(PanelMsg::NewFolder));
                let button = if self.writable { button } else { button.tip("The folder can’t be written to.") };
                left = left.child(button);
            }
            if show {
                let names: Vec<SharedString> = self.panel.filters.iter().map(|f| f.name.clone().into()).collect();
                let field_w = (width - 2.0 * m::BUTTON_MIN_WIDTH - 4.0 * m::SPACING).min(260.0);
                left = left.child(MenuField::new("panel-filter", names, self.panel.filter).label("Show:").divider(divider).width(field_w).on_change(cx.msg_with(|k: &usize| PanelMsg::Filter(*k))));
            }
            let label = self.panel.action_label.clone().unwrap_or_else(|| {
                match self.panel.mode {
                    Mode::Save => "Save",
                    Mode::Open => "Open",
                    Mode::Folder => "Select",
                }
                .into()
            });
            let single = self.list.state().single().is_some();
            let enabled = match self.panel.mode {
                Mode::Save => !self.checking() && self.name.as_ref().is_some_and(|f| self.valid_save_name(f.read(cx).text())),
                Mode::Open => {
                    if self.panel.pick_folders {
                        !self.list.state().selected.is_empty()
                    } else {
                        single
                    }
                }
                Mode::Folder => true,
            };
            row = row
                .child(left)
                .child(Button::new("Cancel").on_click(cx.msg::<ClickEvent>(PanelMsg::Cancel)))
                .child(Button::new(label).default(true).enabled(enabled).on_click(cx.msg::<ClickEvent>(PanelMsg::Ok)));
        }
        panel = panel.child(row);
        self.keys(panel, cx)
    }
}

impl PanelView {
    /// The panel with its keys: Escape cancels (or puts the question
    /// away), Space looks.
    fn keys(&mut self, panel: Element, cx: &mut Cx<Self>) -> Element {
        div()
            .size_full()
            .child(panel)
            // Go to File or Folder: its keys, wherever the keyboard is in
            // the panel; and a path begun in the list, `/` or `~` (not in
            // the middle of a name typed to select it; in Save's field a
            // `/`, which no name has).
            .capture_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                if v.confirm.is_some() || v.card.is_some() {
                    return;
                }
                let k = &e.keystroke;
                let in_field = v.name.as_ref().is_some_and(|f| f.is_focused(cx));
                let begun = match k.key.as_str() {
                    _ if crate::keys::pressed(&crate::go_to::shortcut(), k) => Some(""),
                    "/" if !k.modifiers.modified() && (in_field || !v.list.typing()) => Some("/"),
                    "~" if !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform && !in_field && !v.list.typing() => Some("~"),
                    _ => None,
                };
                if let Some(typed) = begun {
                    v.open_go_to(typed, cx);
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| match e.keystroke.key.as_str() {
                // (Escape keeps the new folder's name as it is.)
                "escape" if !e.keystroke.modifiers.modified() && v.naming.is_some() => {
                    v.name_done(false, true, cx);
                    cx.stop_propagation();
                }
                "n" if e.keystroke.modifiers.shift && (e.keystroke.modifiers.platform || e.keystroke.modifiers.control) && !e.keystroke.modifiers.alt && v.new_folder_shown() => {
                    v.new_folder(cx);
                    cx.stop_propagation();
                }
                "escape" if !e.keystroke.modifiers.modified() => {
                    if v.card.take().is_some() || v.confirm.take().is_some() {
                        cx.invalidate();
                    } else {
                        v.finish(PanelResult::Cancelled, cx);
                    }
                    cx.stop_propagation();
                }
                "space" if !e.keystroke.modifiers.modified() => {
                    // (Not while typing a name, in the list, in Save's field or a new folder's.)
                    let in_field = v.name.as_ref().is_some_and(|f| f.is_focused(cx)) || v.naming.is_some();
                    if !in_field && !v.list.typing() {
                        v.toggle_look(v.selected_file(), cx);
                        cx.stop_propagation();
                    }
                }
                _ => {}
            }))
    }
}

/// Which file a Save panel asks about replacing at `path`: the plain
/// file there, a link there followed.
pub fn replacing(path: &Path) -> Option<files::Identity> {
    match files::entry(path).ok()? {
        files::Entry::At(real) => files::Identity::at(&real).ok().flatten(),
        files::Entry::Dangling => None,
    }
}

fn read(dir: &Path, filters: &[Filter]) -> Result<Vec<Item>, String> {
    use std::os::unix::fs::PermissionsExt;
    let rd = std::fs::read_dir(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => "You don't have permission to see this folder.".to_string(),
        _ => e.to_string(),
    })?;
    let mut items: Vec<Item> = rd
        .flatten()
        .filter_map(|e| {
            let raw_name = e.file_name();
            if raw_name.as_encoded_bytes().starts_with(b".") {
                return None;
            }
            let meta = std::fs::metadata(e.path()).ok()?;
            let is_dir = meta.is_dir();
            let mut fits = 0;
            if !is_dir && !filters.is_empty() {
                let name = raw_name.to_string_lossy();
                // (Its type only when a filter asks by type.)
                let mime = if filters.iter().any(|f| !f.types.is_empty()) { olo_xdg::mime::from_name(&name).unwrap_or_else(|| "application/octet-stream".into()) } else { String::new() };
                for (i, f) in filters.iter().enumerate() {
                    if f.matches(&name, &mime) {
                        fits |= 1 << i;
                    }
                }
            }
            let name = files::display_basename(&raw_name);
            Some(Item {
                difference: Default::default(),
                fits,
                kind: files::kind_for(&e.path(), is_dir, meta.permissions().mode()),
                raw_name,
                name,
                is_dir,
                size: meta.len(),
                modified: meta.modified().ok(),
            })
        })
        .collect();
    // Compare once on the folder worker, before a header or filter reorders the rows.
    let hints = olo_kit_base::names::differences(items.iter().map(|it| it.name.as_str()));
    for (it, hint) in items.iter_mut().zip(hints) {
        it.difference = hint;
    }
    // What Open With ▸ offers for each kind here, ready for an item's menu.
    let mut kinds: Vec<String> = items.iter().map(|it| olo_xdg::open::kind_of(&it.name, it.is_dir)).collect();
    kinds.sort_unstable();
    kinds.dedup();
    olo_xdg::open::warm(kinds);
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_in_reading_order() {
        let mut names = vec!["file10", "File2", "file1", "a", "B", "file2b"];
        names.sort_by(|a, b| natural(a, b));
        assert_eq!(names, ["a", "B", "file1", "File2", "file2b", "file10"]);
    }

    #[test]
    fn going_to_another_file_in_the_same_folder_clears_the_old_choice() {
        let home = crate::test_dir::new("panel-places-home-");
        in_home(home.path(), || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-go-to-");
            for name in ["A.png", "B.txt", "C.png"] {
                std::fs::write(dir.path().join(name), "file").unwrap();
            }
            for target in ["B.txt", "C.png"] {
                let panel = FilePanel::open(dir.path()).types(&["png"]).preselect([dir.path().join("A.png")]);
                let listing = read(dir.path(), &[]).unwrap();
                let (seen, answer) = driven(&mut lint, panel, move |v, cx| {
                    let dir = v.panel.dir.clone();
                    v.message(PanelMsg::Listed(v.visit, dir.clone(), Ok(listing.clone())), cx);
                    let started_on_a = v.selected_files() == [dir.join("A.png")];
                    v.message(PanelMsg::GoTo(dir.join(target)), cx);
                    let none_while_listing = v.selected_files().is_empty();
                    v.message(PanelMsg::Listed(v.visit, dir, Ok(listing)), cx);
                    v.message(PanelMsg::Ok, cx);
                    vec![started_on_a, none_while_listing]
                });
                let expected = (target == "C.png").then(|| PanelResult::Chosen(dir.path().join(target)));
                assert_eq!((seen, answer.map(|a| a.result)), (vec![true, true], expected), "Go To {target}");
            }
        });
    }

    #[test]
    fn a_listing_reaches_the_panel_while_folder_changes_keep_arriving() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-watch-burst-");
        for name in ["first.txt", "second.txt", "last.txt"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let rows = read(dir.path(), &[]).unwrap();
        let (seen, answer) = driven(&mut lint, FilePanel::open(dir.path()), move |v, cx| {
            let dir = v.panel.dir.clone();
            v.go(dir.clone(), false, cx);
            let rested = Arc::new(AtomicBool::new(false));
            let tell = rested.clone();
            v.at_rest(Box::new(move || tell.store(true, Ordering::Relaxed)));
            let mut seen = Vec::new();
            for name in ["first.txt", "second.txt", "last.txt"] {
                let visit = v.visit;
                if name != "last.txt" {
                    for _ in 0..3 {
                        v.message(PanelMsg::Changed, cx);
                    }
                }
                let row = rows.iter().find(|it| it.name == name).unwrap().clone();
                v.message(PanelMsg::Listed(visit, dir.clone(), Ok(vec![row])), cx);
                seen.push(v.items.len() == 1 && v.items[0].name == name);
                seen.push(rested.load(Ordering::Relaxed) == (name == "last.txt"));
            }
            v.message(PanelMsg::Open(0), cx);
            seen
        });
        assert_eq!(seen, [true; 6], "each result should show before the next read, with the rest callback after the last one");
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(dir.path().join("last.txt")));
    }

    fn drawn_panel<R: Send + 'static>(window: &WindowHandle<PanelView>, f: impl FnOnce(&mut PanelView, &mut Cx<PanelView>) -> R + Send + 'static) -> R {
        crate::lint::drawn(window, move |cx| cx.update_main_view(f).unwrap())
    }

    #[test]
    fn choosing_home_in_the_location_menu_keeps_its_raw_path() {
        use std::os::unix::ffi::OsStrExt as _;

        let root = crate::test_dir::new("panel-raw-home-");
        let home = root.path().join(OsStr::from_bytes(b"Home-\xff"));
        std::fs::create_dir(&home).unwrap();
        in_home(&home, || {
            let home = super::home();
            let from = home.with_file_name("Initially");
            std::fs::create_dir(&from).unwrap();
            std::fs::create_dir(home.with_file_name("Home-\u{fffd}")).unwrap();
            let _lint = crate::lint::Lint::new();
            let panel = FilePanel::folder(&from);
            let window = crate::open_window(window_options("Open"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
            crate::lint::until_drawn(&window, "the initial folder", |v, _| !v.loading);
            drawn_panel(&window, |v, cx| {
                let at = Bounds::from_corners(point(px(10.0), px(10.0)), point(px(130.0), px(30.0)));
                v.message(PanelMsg::PathMenu(at), cx);
            });
            assert!(crate::lint::drawn(&window, |cx| {
                let popup = menu::shown(cx).unwrap();
                let command = popup
                    .items
                    .iter()
                    .find_map(|item| match item {
                        menu::MenuItem::Action(action) if action.label == "Home" => Some(&action.command),
                        _ => None,
                    })
                    .unwrap();
                menu::choose_shown(cx, command)
            }));
            assert_eq!(drawn_panel(&window, |v, _| v.panel.dir.clone()), home);
            window.close();
        });
    }

    #[test]
    fn return_on_a_stale_folder_row_cannot_save_in_the_current_folder() {
        use olo_interface::MouseButton;

        let home = crate::test_dir::new("panel-places-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-return-key-");
            let sub = dir.path().join("Subfolder");
            std::fs::create_dir(&sub).unwrap();
            let rows = read(dir.path(), &[]).unwrap();
            let panel = FilePanel::save(dir.path(), "fresh.txt");
            let (seen, results) = std::sync::mpsc::channel();
            let answered = seen.clone();
            let window = crate::open_window(window_options("Save As"), move |cx| {
                let answered = answered.clone();
                PanelView::new(
                    panel.clone(),
                    Box::new(move |a| {
                        let _ = answered.send(Some(a.result));
                    }),
                    cx,
                )
            });
            let wait = crate::lint::DRAWN_GUARD;
            crate::lint::until_drawn(&window, "the Save listing", |v, _| !v.loading);
            window.update(|v, cx| {
                v.list.state_mut().select(0);
                v.list.focus(cx);
                cx.invalidate();
            });
            drawn_panel(&window, |v, cx| assert!(v.list.is_focused(cx)));
            let stale_key = |key, rows| {
                let (sent, queued) = std::sync::mpsc::channel();
                window.update(move |v, cx| {
                    v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
                    cx.headless_key(key).recv_timeout(wait).unwrap();
                    // A targeted input after the key keeps the old tree until
                    // the looper has dispatched the key too.
                    cx.headless_button(point(px(-1.0), px(-1.0)), MouseButton::Left, false).recv_timeout(wait).unwrap();
                    sent.send(()).unwrap();
                });
                queued.recv_timeout(wait).unwrap();
            };
            stale_key("enter", rows);
            window.update(move |_, _| {
                let _ = seen.send(None);
            });
            assert_eq!(results.recv_timeout(wait).unwrap(), None, "stale Return must not reach the default Save button");
            drawn_panel(&window, |_, cx| cx.headless_key("enter")).recv_timeout(wait).unwrap();
            crate::lint::until_drawn(&window, "Return to enter the subfolder", move |v, _| v.panel.dir == sub && !v.loading);
            stale_key("escape", Vec::new());
            assert_eq!(results.recv_timeout(wait).unwrap(), Some(PanelResult::Cancelled));
        });
    }

    /// New Folder by its keys: made and named in place, Save then shows it and Folder
    /// selects it, and the panel still hears the keyboard. Another row chosen, or Home,
    /// while the name is edited takes the name and leaves the person where they went.
    /// (Faults: Save's panel heard no key once the name was given; choosing another row
    /// went into the new folder; the edit outlived the folder it was in.)
    #[test]
    fn a_new_folder_is_named_in_place_and_the_panel_keeps_the_keyboard() {
        let home = crate::test_dir::new("panel-new-folder-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-new-folder-");
            std::fs::write(dir.path().join("old.txt"), "old").unwrap();
            let opened = |panel: FilePanel| {
                let (answered, answer) = std::sync::mpsc::channel();
                let window = crate::open_window(window_options("Save As"), move |cx| {
                    let answered = answered.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
                });
                crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
                (window, answer)
            };
            let key = |window: &WindowHandle<PanelView>, key: &'static str| drawn_panel(window, move |_, cx| cx.headless_key(key)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
            let edited = |window: &WindowHandle<PanelView>| {
                key(window, "ctrl-shift-n");
                crate::lint::until_drawn(window, "a new folder’s name to edit", |v, cx| v.naming.as_ref().is_some_and(|n| n.field.is_focused(cx)));
            };

            let (window, answer) = opened(FilePanel::save(dir.path(), "fresh.txt"));
            edited(&window);
            key(&window, "m->m");
            key(&window, "enter");
            let made = dir.path().join("m");
            let shown = made.clone();
            crate::lint::until_drawn(&window, "Save to show the new folder", move |v, _| v.panel.dir == shown && !v.loading);
            // (Return in “Save as:” is Save's: a name still open is taken first, nothing saved.)
            edited(&window);
            key(&window, "n->n");
            window.update(|v, cx| v.name.as_ref().unwrap().focus(cx));
            key(&window, "enter");
            let within = made.join("n");
            crate::lint::until_drawn(&window, "Return in “Save as:” to show the new folder", move |v, _| v.panel.dir == within && !v.loading);
            assert!(answer.try_recv().is_err(), "it saved before the folder was named");
            edited(&window);
            key(&window, "x->x");
            window.update(|v, cx| v.message(PanelMsg::Home, cx));
            crate::lint::until_drawn(&window, "Home", |v, _| v.panel.dir == super::home() && !v.loading && v.naming.is_none());
            key(&window, "escape");
            assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD).unwrap(), PanelResult::Cancelled);

            let (window, _answer) = opened(FilePanel::save(dir.path(), "fresh.txt"));
            edited(&window);
            key(&window, "y->y");
            window.update(|v, cx| {
                let old = v.items.iter().position(|it| it.name == "old.txt").unwrap();
                v.list.state_mut().select(old);
                v.message(PanelMsg::Selected, cx);
            });
            let stays = dir.path().to_owned();
            crate::lint::until_drawn(&window, "the name given and the other row still chosen", move |v, cx| {
                let chosen = v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "old.txt");
                v.items.iter().any(|it| it.name == "y") && chosen && v.panel.dir == stays && v.name.as_ref().unwrap().read(cx).text() == "old.txt"
            });
            window.close();

            let (window, answer) = opened(FilePanel::folder(dir.path()));
            // (The folder's watch had a listing under way as this one was made: it comes
            // without the folder, whose name was then never edited, nor the folder chosen.)
            crate::lint::until_drawn(&window, "no listing but the test's own", |v, cx| {
                if v.listing {
                    return false;
                }
                let before = v.all.clone();
                v.listing = true;
                let late = v.panel.dir.join("late");
                std::fs::create_dir(&late).unwrap();
                v.message(PanelMsg::FolderMade(v.visit, Ok(MadeFolder::at(&v.panel.dir, "late".into()).unwrap())), cx);
                v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(before)), cx);
                true
            });
            crate::lint::until_drawn(&window, "the name of a folder made during a listing", |v, cx| v.naming.as_ref().is_some_and(|n| n.folder.raw == "late" && n.field.is_focused(cx)));
            key(&window, "escape");
            crate::lint::until_drawn(&window, "it selected", |v, _| !v.being_named() && v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "late"));

            edited(&window);
            key(&window, "z->z");
            key(&window, "enter");
            crate::lint::until_drawn(&window, "the new folder selected", |v, _| v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "z"));
            window.update(|v, cx| v.message(PanelMsg::Ok, cx));
            assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD).unwrap(), PanelResult::Chosen(dir.path().join("z")));
        });
    }

    /// A new folder given a name that is taken: the panel says so, and the name is there to
    /// edit again, all of it selected, so the next key types over it. Another row chosen
    /// instead keeps that row, with only the reason said. (Fault: what was typed was gone,
    /// and New Folder had to be found and renamed.)
    #[test]
    fn a_new_folders_name_that_is_taken_is_there_to_edit_again() {
        let home = crate::test_dir::new("panel-taken-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-taken-");
            std::fs::create_dir(dir.path().join("t")).unwrap();
            std::fs::write(dir.path().join("old.txt"), "old").unwrap();
            let panel = FilePanel::save(dir.path(), "fresh.txt");
            let window = crate::open_window(window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
            crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
            let key = |key: &'static str| drawn_panel(&window, move |_, cx| cx.headless_key(key)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
            // (A name to edit, with why the last one was refused where it was.)
            let edited = |text: &'static str, refused: bool| {
                crate::lint::until_drawn(&window, "the name to edit", move |v, cx| {
                    v.refused.is_some() == refused && v.naming.as_ref().is_some_and(|n| n.field.is_focused(cx) && n.field.read(cx).text() == text)
                })
            };
            const TAKEN: &str = "There’s already an item named “t” in this folder.";
            key("ctrl-shift-n");
            edited("New Folder", false);
            key("t->t");
            key("enter");
            edited("t", true);
            assert!(drawn_panel(&window, |v, _| v.refused.as_ref().is_some_and(|why| why.as_ref() == TAKEN)), "why wasn't said");
            window.update(|v, cx| {
                let old = v.items.iter().position(|it| it.name == "old.txt").unwrap();
                v.list.state_mut().select(old);
                v.message(PanelMsg::Selected, cx);
            });
            crate::lint::until_drawn(&window, "why, with the row chosen kept", |v, _| {
                v.refused.as_ref().is_some_and(|why| why.as_ref() == TAKEN) && v.naming.is_none() && v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "old.txt")
            });
            key("ctrl-shift-n");
            edited("New Folder 2", false);
            key("t->t");
            key("enter");
            edited("t", true);
            key("u->u");
            key("enter");
            let made = dir.path().join("u");
            crate::lint::until_drawn(&window, "the folder by the name typed over it", move |v, _| v.panel.dir == made && v.refused.is_none());
            window.close();
        });
    }

    /// A folder gone to while a new one elsewhere is still being given its name is chosen, and
    /// takes a new folder, at once. The new one itself, gone into, is chosen by the name it
    /// comes to have, also where the disk refuses the one typed. (Faults: Select waited for the
    /// answer about the other, and was forgotten where that was a refusal; New Folder did
    /// nothing till it came.)
    #[test]
    fn a_new_folders_name_holds_up_no_other_folder() {
        let home = crate::test_dir::new("panel-elsewhere-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            // (Each done before the answer about the name can be heard: the window's own thread
            // is in this till all are.)
            let named_and_gone = |typed: &'static str, to: &'static str, then: fn(&mut PanelView, &mut Cx<PanelView>)| {
                let dir = crate::test_dir::new("panel-elsewhere-");
                std::fs::create_dir(dir.path().join("elsewhere")).unwrap();
                let (panel, (answered, answer)) = (FilePanel::folder(dir.path()), std::sync::mpsc::channel());
                let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                    let answered = answered.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
                });
                crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
                window.update(|v, cx| v.message(PanelMsg::NewFolder, cx));
                crate::lint::until_drawn(&window, "a new folder’s name to edit", |v, _| v.naming.is_some());
                let to = dir.path().join(to);
                window.update(move |v, cx| {
                    v.naming.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(typed.to_owned(), cx));
                    v.message(PanelMsg::NameDone, cx);
                    v.go(to, false, cx);
                    then(v, cx);
                });
                (dir, window, answer)
            };
            let select = |v: &mut PanelView, cx: &mut Cx<PanelView>| v.message(PanelMsg::Ok, cx);
            for (typed, to, chosen) in [("a/b", "elsewhere", "elsewhere"), ("a/b", "New Folder", "New Folder"), ("trip", "New Folder", "trip")] {
                let (dir, _window, answer) = named_and_gone(typed, to, select);
                assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(dir.path().join(chosen))), "{typed:?} typed, then Select in {to:?}");
            }
            let (dir, window, _answer) = named_and_gone("a/b", "elsewhere", |v, cx| v.message(PanelMsg::NewFolder, cx));
            crate::lint::until_drawn(&window, "the name of one made in the other folder", |v, _| v.naming.is_some());
            window.close();
            assert!(dir.path().join("elsewhere/New Folder").is_dir());
        });
    }

    /// The folder New Folder made is the one chosen, by the name it was given: with Select
    /// pressed as it is being named, and where the list leaves its name out (it starts with a
    /// dot). Another folder that has had its first name since is neither renamed nor chosen,
    /// and a folder gone away from and back to while it was made or named is left as the
    /// person finds it. New Folder and Select pressed again before it is there make no second
    /// one, and take no other. (Faults: Select answered with the name it no longer had; it took
    /// the folder shown, for a moment too where the list hadn't the new one yet, or it wasn't
    /// made yet; whatever had the name was renamed, or chosen where the name was kept; Save
    /// went into the new folder after the person had gone elsewhere and back; the row of
    /// another by its first name was given the new one's, and Select answered with that; New
    /// Folder pressed again before the list had the first made a second.)
    #[test]
    fn a_new_folder_is_chosen_by_the_name_it_was_given() {
        let home = crate::test_dir::new("panel-chosen-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-chosen-");
            let opened = || {
                let panel = FilePanel::folder(dir.path());
                let (answered, answer) = std::sync::mpsc::channel();
                let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                    let answered = answered.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
                });
                crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
                window.update(|v, cx| v.message(PanelMsg::NewFolder, cx));
                crate::lint::until_drawn(&window, "a new folder’s name to edit", |v, _| v.naming.is_some());
                (window, answer)
            };
            // (Return, then Select before the disk has answered, unless `waits`.)
            let named = |window: &WindowHandle<PanelView>, name: &'static str, waits: bool| {
                window.update(move |v, cx| {
                    v.naming.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(name.to_owned(), cx));
                    v.message(PanelMsg::NameDone, cx);
                    if !waits {
                        v.message(PanelMsg::Ok, cx);
                    }
                });
            };
            let chosen = |answer: std::sync::mpsc::Receiver<PanelResult>| answer.recv_timeout(crate::lint::DRAWN_GUARD).unwrap();

            let (window, answer) = opened();
            named(&window, "trip", false);
            assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join("trip")));

            let (window, answer) = opened();
            named(&window, ".private", true);
            let hidden = dir.path().join(".private");
            crate::lint::until_drawn(&window, "the hidden folder", move |v, _| v.panel.dir == hidden && !v.loading);
            window.update(|v, cx| v.message(PanelMsg::Ok, cx));
            assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join(".private")));

            // (Named, or the name it was made with kept.)
            for (name, moved) in [("mine", "elsewhere"), ("New Folder", "elsewhere 2")] {
                let (window, _answer) = opened();
                std::fs::rename(dir.path().join("New Folder"), dir.path().join(moved)).unwrap();
                std::fs::create_dir(dir.path().join("New Folder")).unwrap();
                named(&window, name, true);
                crate::lint::until_drawn(&window, "why it isn’t the one", |v, _| {
                    let another = v.selected_row().is_some_and(|it| it.name == "New Folder");
                    v.refused.as_ref().is_some_and(|why| why.as_ref() == "It isn’t there any more.") && v.naming.is_none() && !another
                });
                window.close();
                assert!(dir.path().join("New Folder").is_dir() && !dir.path().join("mine").exists(), "another folder was renamed");
                std::fs::remove_dir(dir.path().join("New Folder")).unwrap();
            }

            // (Select pressed with the folder not in the list: a listing begun before it had its
            // name, or before it was made, comes after.)
            let (window, answer) = opened();
            let shown = dir.path().to_owned();
            crate::lint::until_drawn(&window, "no listing but the test's own", move |v, cx| {
                if v.listing {
                    return false;
                }
                let (before, visit, folder) = (v.all.clone(), v.visit, v.naming.take().unwrap().folder);
                std::fs::rename(shown.join("New Folder"), shown.join("named")).unwrap();
                v.listing = true;
                v.message(PanelMsg::FolderNamed(Named { dir: shown.clone(), visit, folder, typed: "named".into(), choose: true, refused: None, taken: false }), cx);
                v.message(PanelMsg::Listed(visit, shown.clone(), Ok(before)), cx);
                v.message(PanelMsg::Ok, cx);
                true
            });
            assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join("named")));

            let (panel, (answered, answer)) = (FilePanel::folder(dir.path()), std::sync::mpsc::channel());
            let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                let answered = answered.clone();
                PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
            });
            let shown = dir.path().to_owned();
            crate::lint::until_drawn(&window, "the folder, and no listing but the test's own", move |v, cx| {
                if v.loading || v.listing {
                    return false;
                }
                let before = v.all.clone();
                std::fs::create_dir(shown.join("made")).unwrap();
                v.listing = true;
                v.message(PanelMsg::FolderMade(v.visit, MadeFolder::at(&shown, "made".into()).map_err(|e| e.to_string())), cx);
                v.message(PanelMsg::Listed(v.visit, shown.clone(), Ok(before)), cx);
                v.message(PanelMsg::Ok, cx);
                true
            });
            crate::lint::until_drawn(&window, "the name it was made with to be taken", |v, _| !v.being_named());
            window.update(|v, cx| v.message(PanelMsg::Ok, cx));
            assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join("made")));

            // (All pressed before the disk has answered the first.)
            let folder = |at: &Path| {
                let (panel, (answered, answer)) = (FilePanel::folder(at), std::sync::mpsc::channel());
                let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                    let answered = answered.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
                });
                crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
                (window, answer)
            };
            let empty = crate::test_dir::new("panel-chosen-empty-");
            let (window, answer) = folder(empty.path());
            window.update(|v, cx| {
                for pressed in [PanelMsg::NewFolder, PanelMsg::NewFolder, PanelMsg::Ok] {
                    v.message(pressed, cx);
                }
            });
            crate::lint::until_drawn(&window, "the new folder", |v, _| !v.being_named());
            window.update(|v, cx| v.message(PanelMsg::Ok, cx));
            assert_eq!(chosen(answer), PanelResult::Chosen(empty.path().join("New Folder")));
            let made: Vec<_> = std::fs::read_dir(empty.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(made, ["New Folder"], "a second folder was made");

            // (Pressed again once it is made, with a listing begun before that still to come.)
            let once = crate::test_dir::new("panel-chosen-once-");
            let (window, answer) = folder(once.path());
            let shown = once.path().to_owned();
            crate::lint::until_drawn(&window, "no listing but the test's own", move |v, cx| {
                if v.listing {
                    return false;
                }
                std::fs::create_dir(shown.join("first")).unwrap();
                v.listing = true;
                v.message(PanelMsg::FolderMade(v.visit, MadeFolder::at(&shown, "first".into()).map_err(|e| e.to_string())), cx);
                v.message(PanelMsg::NewFolder, cx);
                v.message(PanelMsg::Ok, cx);
                v.message(PanelMsg::Listed(v.visit, shown.clone(), Ok(Vec::new())), cx);
                true
            });
            crate::lint::until_drawn(&window, "the name it was made with to be taken", |v, _| !v.being_named());
            window.update(|v, cx| v.message(PanelMsg::Ok, cx));
            assert_eq!(chosen(answer), PanelResult::Chosen(once.path().join("first")));
            let made: Vec<_> = std::fs::read_dir(once.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(made, ["first"], "a second folder was made");

            // (What the workers answer of a visit that is over, told after the return: another
            // has the first name now, and is the one selected.)
            let (window, answer) = folder(empty.path());
            let (shown, away) = (empty.path().to_owned(), dir.path().to_owned());
            let old = MadeFolder::at(&shown, "New Folder".into()).unwrap();
            window.update(move |v, cx| {
                v.go(away, false, cx);
                v.go(shown, false, cx);
            });
            crate::lint::until_drawn(&window, "the folder gone back to", |v, _| !v.loading && !v.listing && v.items.len() == 1);
            let shown = empty.path().to_owned();
            window.update(move |v, cx| {
                v.list.state_mut().select(0);
                let named = Named { dir: shown, visit: v.visit - 2, folder: old, typed: "trip".into(), choose: true, refused: None, taken: true };
                v.message(PanelMsg::FolderNamed(named), cx);
                v.message(PanelMsg::Ok, cx);
            });
            assert_eq!(chosen(answer), PanelResult::Chosen(empty.path().join("New Folder")), "another folder’s row was given the new name");
            let panel = FilePanel::save(dir.path(), "fresh.txt");
            let window = crate::open_window(window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
            crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
            let shown = dir.path().to_owned();
            window.update(move |v, cx| {
                let (visit, away) = (v.visit, shown.join("trip"));
                let made = MadeFolder::at(&shown, "trip".into()).unwrap();
                let named = Named { dir: shown.clone(), visit, folder: made.clone(), typed: "trip".into(), choose: true, refused: None, taken: false };
                v.go(away, false, cx);
                v.go(shown, false, cx);
                v.message(PanelMsg::FolderMade(visit, Ok(made)), cx);
                assert!(v.new_folder.is_none(), "its name is to be edited");
                v.message(PanelMsg::FolderNamed(named), cx);
            });
            let stays = dir.path().to_owned();
            crate::lint::until_drawn(&window, "the folder gone back to", move |v, _| {
                assert!(v.panel.dir == stays && v.naming.is_none(), "it went to the new folder");
                !v.loading && v.selected_row().is_none()
            });
            window.close();
        });
    }

    /// Select pressed in a new folder that is still being given its name takes that folder, or
    /// the row chosen in it, where it is once that is done; and nothing where another folder is
    /// at its old path by then, which is said. (Faults: the other was taken for it, also where the
    /// new one had gone, or was refused its name; the folder was taken instead of the row in it;
    /// the press did nothing, and nothing said why.)
    #[test]
    fn select_in_a_folder_being_named_never_takes_another() {
        let home = crate::test_dir::new("panel-named-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let gone = Some(("It isn’t there any more.", false));
            // (`refused`: why it hasn't the name typed. `taken`: another has its first name since.)
            for (refused, taken, row) in [(gone, true, false), (Some(("Another name.", true)), true, false), (None, true, false), (None, false, false), (None, false, true)] {
                let dir = crate::test_dir::new("panel-named-");
                let first = dir.path().join("first");
                std::fs::create_dir_all(first.join("in")).unwrap();
                let made = MadeFolder::at(dir.path(), "first".into()).unwrap();
                let (panel, (answered, answer)) = (FilePanel::folder(dir.path()), std::sync::mpsc::channel());
                let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                    let answered = answered.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
                });
                crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && !v.listing);
                let into = first.clone();
                window.update(move |v, cx| {
                    v.renaming.push(Renaming { visit: v.visit, from: into.clone() });
                    v.go(into, false, cx);
                });
                crate::lint::until_drawn(&window, "the folder gone into", |v, _| !v.loading && !v.listing && v.items.len() == 1);
                std::fs::rename(&first, dir.path().join("trip")).unwrap();
                if taken {
                    std::fs::create_dir(&first).unwrap();
                }
                let (shown, (heard, hears)) = (dir.path().to_owned(), std::sync::mpsc::channel());
                window.update(move |v, cx| {
                    if row {
                        v.list.state_mut().select(0);
                    }
                    v.message(PanelMsg::Ok, cx);
                    let refused = refused.map(|(why, again): (&str, _)| (why.to_owned(), again));
                    let named = Named { dir: shown, visit: v.visit - 1, folder: made, typed: "trip".into(), choose: false, refused, taken };
                    v.message(PanelMsg::FolderNamed(named), cx);
                    let _ = heard.send(());
                });
                hears.recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
                if taken {
                    assert_eq!(answer.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "{refused:?}");
                    crate::lint::until_drawn(&window, "the folder there now", |v, _| !v.loading && !v.listing && v.items.is_empty());
                    assert_eq!(answer.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "{refused:?}");
                    assert!(window_says(&window, "It isn’t there any more."), "{refused:?}");
                    window.close();
                } else {
                    let trip = dir.path().join("trip");
                    assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(if row { trip.join("in") } else { trip })));
                }
            }
        });
    }

    /// What happens in a folder, once, as a new one in it is given its name: right before that is
    /// `looked for`, or once it was `renamed`, or the name taken or refused (`answered`).
    type Meanwhile = Option<(PathBuf, &'static str, Box<dyn FnOnce() + Send>)>;
    static MEANWHILE: std::sync::Mutex<Meanwhile> = std::sync::Mutex::new(None);

    fn at(dir: &Path, point: &'static str, act: impl FnOnce() + Send + 'static) {
        *MEANWHILE.lock().unwrap() = Some((dir.to_owned(), point, Box::new(act)));
    }

    pub(super) fn meanwhile(dir: &Path, point: &str) {
        let act = MEANWHILE.lock().unwrap().take_if(|(of, at, _)| of == dir && *at == point);
        if let Some((.., act)) = act {
            act();
        }
    }

    /// A folder panel at `dir`, in which a new folder is `typed` a name, gone into at once where
    /// `within`, and Select pressed before the disk has answered of that: what the panel answers,
    /// too.
    fn select_in_one_being_named(dir: &Path, typed: &'static str, within: bool) -> (WindowHandle<PanelView>, std::sync::mpsc::Receiver<PanelResult>) {
        let (panel, (answered, answer)) = (FilePanel::folder(dir), std::sync::mpsc::channel());
        let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
            let answered = answered.clone();
            PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
        });
        crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
        window.update(|v, cx| v.message(PanelMsg::NewFolder, cx));
        crate::lint::until_drawn(&window, "a new folder’s name to edit", |v, _| v.naming.is_some());
        let into = dir.join("New Folder");
        window.update(move |v, cx| {
            v.naming.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(typed.to_owned(), cx));
            v.message(PanelMsg::NameDone, cx);
            if within {
                v.go(into, false, cx);
            }
            v.message(PanelMsg::Ok, cx);
        });
        (window, answer)
    }

    /// Select pressed in a new folder that keeps the name it was made with, or was refused
    /// another, takes that folder. (Fault: a name that was kept was taken for another folder's
    /// that has it by now, and the press did nothing.)
    #[test]
    fn select_in_a_folder_that_keeps_its_name_takes_it() {
        let home = crate::test_dir::new("panel-kept-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            for typed in ["New Folder", "taken"] {
                let dir = crate::test_dir::new("panel-kept-");
                std::fs::create_dir(dir.path().join("taken")).unwrap();
                let (_window, answer) = select_in_one_being_named(dir.path(), typed, true);
                assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(dir.path().join("New Folder"))), "named {typed}");
            }
        });
    }

    /// And never takes another put in its place once it was refused the name, nor one put in the
    /// place of the new folder itself, selected in its row, or a path with nothing there any more:
    /// which is said. (Faults: the other was chosen, and so was what isn't there, where the name
    /// was kept or the one typed was given.)
    #[test]
    fn select_never_takes_another_for_a_new_folder() {
        let home = crate::test_dir::new("panel-refused-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let mut ends = Vec::new();
            // (`within`: gone into meanwhile. `now`: the name it has by the time it goes.)
            for (within, typed, now, replaced) in
                [(true, "taken", "New Folder", true), (false, "New Folder", "New Folder", true), (false, "New Folder", "New Folder", false), (false, "trip", "trip", true)]
            {
                let dir = crate::test_dir::new("panel-refused-");
                std::fs::create_dir(dir.path().join("taken")).unwrap();
                let (from, aside) = (dir.path().join(now), dir.path().join("aside"));
                let goes = move || {
                    std::fs::rename(&from, aside).unwrap();
                    if replaced {
                        std::fs::create_dir(&from).unwrap();
                    }
                };
                at(dir.path(), "answered", goes);
                let (window, answer) = select_in_one_being_named(dir.path(), typed, within);
                let says = |v: &mut PanelView, _: &mut Cx<PanelView>| v.refused.as_ref().is_some_and(|why| why.as_ref() == "It isn’t there any more.");
                // (The window goes with an answer.)
                let said = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::lint::until_drawn(&window, "why it isn’t the one", says))).is_ok();
                ends.push((said, answer.try_recv().ok()));
                window.close();
            }
            assert!(ends.iter().all(|end| *end == (true, None)), "{ends:?}");
        });
    }

    /// Where another takes the place of a new folder that keeps its name, however late, Select takes
    /// the new folder or nothing; and it takes one moved away right as it was found there. (Faults:
    /// looked for twice, it was there and then it wasn't, and the other was chosen; and the folder
    /// moved away was refused as another of that name.)
    #[test]
    fn select_takes_a_new_folder_as_it_was_looked_for_once() {
        let home = crate::test_dir::new("panel-once-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-once-");
            let (at_path, made) = (dir.path().to_owned(), dir.path().join("New Folder"));
            let replaced = {
                let (made, aside) = (made.clone(), dir.path().join("aside"));
                move || {
                    std::fs::rename(&made, aside).unwrap();
                    std::fs::create_dir(&made).unwrap();
                    std::fs::write(made.join("theirs"), "").unwrap();
                }
            };
            // (At the second look from there on.)
            at(dir.path(), "answered", move || {
                let again = at_path.clone();
                at(&at_path, "looked for", move || at(&again, "looked for", replaced));
            });
            let (_window, answer) = select_in_one_being_named(dir.path(), "New Folder", false);
            assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(made.clone())));
            MEANWHILE.lock().unwrap().take_if(|(of, ..)| of == dir.path());
            assert!(!made.join("theirs").exists(), "another was chosen");
            let dir = crate::test_dir::new("panel-once-");
            let (at_path, made) = (dir.path().to_owned(), dir.path().join("New Folder"));
            let moved = made.clone();
            at(dir.path(), "answered", move || at(&at_path, "seen", move || std::fs::rename(&moved, moved.with_file_name("aside")).unwrap()));
            let (_window, answer) = select_in_one_being_named(dir.path(), "New Folder", false);
            assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(made)));
        });
    }

    /// What somebody puts at the name just given to a new folder stays there. (Fault: it was moved
    /// to the name the new folder had.)
    #[test]
    fn a_new_folder_moved_away_as_it_is_named_leaves_what_took_its_name() {
        let home = crate::test_dir::new("panel-theirs-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-theirs-");
            let (trip, aside) = (dir.path().join("trip"), dir.path().join("aside"));
            at(dir.path(), "renamed", {
                let trip = trip.clone();
                move || {
                    std::fs::rename(&trip, aside).unwrap();
                    std::fs::write(trip, "theirs").unwrap();
                }
            });
            let (window, answer) = select_in_one_being_named(dir.path(), "trip", false);
            crate::lint::until_drawn(&window, "why it isn’t the one", |v, _| v.refused.is_some());
            assert_eq!(answer.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
            window.close();
            assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Cancelled));
            assert_eq!(std::fs::read_to_string(trip).ok().as_deref(), Some("theirs"));
            assert!(!dir.path().join("New Folder").exists());
        });
    }

    /// Whether the panel says `why` something was refused.
    fn window_says(window: &WindowHandle<PanelView>, why: &'static str) -> bool {
        let (tell, told) = std::sync::mpsc::channel();
        window.update(move |v, _| {
            let _ = tell.send(v.refused.as_ref().is_some_and(|said| said.as_ref() == why));
        });
        told.recv_timeout(crate::lint::DRAWN_GUARD).unwrap()
    }

    #[test]
    fn a_context_menu_keeps_the_exact_file_through_an_identical_refresh() {
        use olo_interface::MouseButton;
        use olo_kit_base::{instance::Listener, tracker::COMMAND};

        let home = crate::test_dir::new("panel-context-menu-");
        in_home_with(
            home.path(),
            |cmd| {
                cmd.current_dir(home.path()).env("XDG_RUNTIME_DIR", ".").env("WAYLAND_DISPLAY", "panel-test").env_remove(olo_xdg::NEW_INSTANCE);
            },
            || {
                let _lint = crate::lint::Lint::new();
                let listener = Listener::new("olo.tracker").unwrap();
                let (revealed, paths) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    while let Ok(launch) = listener.wait() {
                        if revealed.send(launch.args).is_err() {
                            break;
                        }
                    }
                });
                let files = crate::test_dir::new("panel-menu-files-");
                let a = files.path().join("A.txt");
                let b = files.path().join("B.txt");
                std::fs::write(&a, "A").unwrap();
                std::fs::write(&b, "B").unwrap();
                let rows = read(files.path(), &[]).unwrap();
                let original = rows.clone();
                let b_only: Vec<_> = rows.iter().filter(|it| it.name == "B.txt").cloned().collect();
                let changed = crate::test_dir::new("panel-menu-folder-");
                std::fs::create_dir(changed.path().join("A.txt")).unwrap();
                let mut with_folder = read(changed.path(), &[]).unwrap();
                with_folder.extend(b_only.iter().cloned());
                let panel = FilePanel::open(files.path());
                let window = crate::open_window(window_options("Open"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
                let wait = crate::lint::DRAWN_GUARD;
                crate::lint::until_drawn(&window, "the row with a context menu", |v, _| !v.loading);
                let open_menu = |name| {
                    let at = drawn_panel(&window, move |v, _| {
                        let row = v.items.iter().position(|it| it.name == name).unwrap();
                        v.list.row_bounds(row).center()
                    });
                    drawn_panel(&window, move |_, cx| cx.headless_button(at, MouseButton::Right, true)).recv_timeout(wait).unwrap();
                    assert!(crate::lint::drawn(&window, |cx| menu::shown(cx).is_some()));
                };
                open_menu("A.txt");
                window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx));
                assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
                assert_eq!(paths.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), ["--reveal", a.to_str().unwrap()]);
                open_menu("A.txt");
                window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(b_only)), cx));
                crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND));
                open_menu("B.txt");
                assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
                assert_eq!(paths.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), ["--reveal", b.to_str().unwrap()], "a menu whose file disappeared must not reveal it");
                window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(original)), cx));
                open_menu("A.txt");
                window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(with_folder)), cx));
                assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
                open_menu("B.txt");
                assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
                assert_eq!(paths.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), ["--reveal", b.to_str().unwrap()], "a file's menu must not reveal its replacement directory");
                window.close();
            },
        );
    }

    #[test]
    fn a_header_click_on_the_old_listing_cannot_leave_the_rows_unsorted() {
        use olo_interface::MouseButton;

        let home = crate::test_dir::new("panel-places-home-");
        in_home(home.path(), || {
            let _lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-header-race-");
            std::fs::write(dir.path().join("A.txt"), "larger").unwrap();
            std::fs::write(dir.path().join("B.txt"), "B").unwrap();
            let rows = read(dir.path(), &[]).unwrap();
            let panel = FilePanel::open(dir.path()).app("olo.test.file-panel-header");
            let window = crate::open_window(window_options("Open"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
            let wait = crate::lint::DRAWN_GUARD;
            crate::lint::until_drawn(&window, "the list header", |v, _| !v.loading);
            window.update(|v, cx| {
                v.list.state_mut().sort = Some((0, true));
                v.refilter(cx);
            });
            let size_at =
                crate::lint::drawn(&window, |cx| cx.agent_nodes().iter().find(|n| n.role == "ColumnHeader" && n.name.as_ref().is_some_and(|name| name.as_ref() == "Size")).unwrap().bounds.center());
            let click = move |cx: &mut olo_interface::WindowCx| {
                for down in [true, false] {
                    cx.headless_button(size_at, MouseButton::Left, down).recv_timeout(wait).unwrap();
                }
            };
            window.update(move |v, cx| {
                v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
                click(cx);
            });
            let sort_and_first = |v: &mut PanelView, _: &mut Cx<PanelView>| (v.list.state().sort, v.items[0].name.clone());
            assert_eq!(drawn_panel(&window, sort_and_first), (Some((0, true)), "A.txt".into()));
            crate::lint::drawn(&window, click);
            assert_eq!(drawn_panel(&window, sort_and_first), (Some((2, true)), "B.txt".into()));
            window.close();
        });
    }

    #[test]
    fn a_press_on_an_old_painted_row_cannot_open_the_new_row_at_its_index() {
        use olo_interface::MouseButton;

        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-painted-rows-");
        for name in ["A.txt", "B.txt"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let rows = read(dir.path(), &[]).unwrap();
        let old = rows.iter().filter(|it| it.name == "B.txt").cloned().collect();
        let panel = FilePanel::open(dir.path());
        let (seen, results) = std::sync::mpsc::channel();
        let answered = seen.clone();
        let window = crate::open_window(window_options("Open"), move |cx| {
            let answered = answered.clone();
            PanelView::new(
                panel.clone(),
                Box::new(move |a| {
                    let _ = answered.send(Some(a.result));
                }),
                cx,
            )
        });
        let wait = crate::lint::DRAWN_GUARD;
        crate::lint::until_drawn(&window, "the first folder listing", |v, _| !v.loading);
        window.update(move |v, cx| {
            v.all = old;
            v.list.state_mut().sort = Some((0, true));
            v.refilter(cx);
        });
        let old_at = drawn_panel(&window, |v, _| v.list.row_bounds(0).center());
        window.update(move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
            // Queue the press before returning to the looper's draw. The
            // input fence preserves the hit targets until it is dispatched.
            cx.headless_clicks(old_at, MouseButton::Left, true, Default::default(), 2).recv_timeout(wait).unwrap();
        });
        drawn_panel(&window, move |v, cx| {
            assert_eq!(v.items[0].name, "A.txt");
            cx.headless_clicks(old_at, MouseButton::Left, false, Default::default(), 2)
        })
        .recv_timeout(wait)
        .unwrap();
        window.update(move |v, _| {
            let paths = v.selected_files();
            let _ = seen.send((!paths.is_empty()).then_some(PanelResult::Several(paths)));
        });
        let stale = results.recv_timeout(wait).unwrap();
        if stale.is_some() {
            window.close();
            assert_eq!(stale, None, "a press that landed on the old list selected or opened a different file");
        }
        let new_at = drawn_panel(&window, |v, _| v.list.row_bounds(1).center());
        for down in [true, false] {
            drawn_panel(&window, move |_, cx| cx.headless_clicks(new_at, MouseButton::Left, down, Default::default(), 2)).recv_timeout(wait).unwrap();
        }
        assert_eq!(results.recv_timeout(wait).unwrap(), Some(PanelResult::Chosen(dir.path().join("B.txt"))));
    }

    #[test]
    fn a_save_name_keeps_its_raw_bytes_until_the_field_is_edited() {
        use std::os::unix::ffi::OsStrExt as _;

        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-save-no-op-");
        let raw = dir.path().join(OsStr::from_bytes(b"Draft-\xff.txt"));
        let twin = dir.path().join("Draft-�.txt");
        std::fs::write(&raw, "raw").unwrap();
        std::fs::write(&twin, "UTF-8").unwrap();
        let wait = crate::lint::DRAWN_GUARD;
        let mut chosen = Vec::new();
        for key in [Some("delete"), Some("backspace"), None] {
            let panel = FilePanel::save(dir.path(), "initial.txt");
            let (answer, result) = std::sync::mpsc::channel();
            let window = crate::open_window(window_options("Save As"), move |cx| {
                let answer = answer.clone();
                PanelView::new(
                    panel.clone(),
                    Box::new(move |a| {
                        let _ = answer.send(a.result);
                    }),
                    cx,
                )
            });
            crate::lint::until_drawn(&window, "the Save listing", |v, _| !v.loading);
            window.update(move |v, cx| {
                let row = v.items.iter().position(|it| it.raw_name == OsStr::from_bytes(b"Draft-\xff.txt")).unwrap();
                v.list.state_mut().select(row);
                v.message(PanelMsg::Selected, cx);
                let field = v.name.as_ref().unwrap();
                let end = field.read(cx).text().len();
                let selection = match key {
                    Some("delete") => end..end,
                    Some(_) => 0..0,
                    None => 0..end,
                };
                field.update(cx, |f, cx| f.set_selection(selection, cx));
                field.focus(cx);
            });
            if let Some(key) = key {
                drawn_panel(&window, move |_, cx| cx.headless_key(key)).recv_timeout(wait).unwrap();
            } else {
                drawn_panel(&window, |_, cx| cx.headless_text_input(olo_interface::TextInputEvent::Insert("Draft-�.txt".into())));
            }
            drawn_panel(&window, |_, _| ());
            window.update(|v, cx| {
                v.message(PanelMsg::Save, cx);
                v.message(PanelMsg::Replace(true), cx);
            });
            chosen.push(result.recv_timeout(wait).unwrap());
        }
        assert_eq!(chosen, [PanelResult::Chosen(raw.clone()), PanelResult::Chosen(raw), PanelResult::Chosen(twin)]);
    }

    #[test]
    fn changing_folders_leaves_no_old_row_to_open_under_the_new_path() {
        let mut lint = crate::lint::Lint::new();
        let a = crate::test_dir::new("panel-a-");
        let b = crate::test_dir::new("panel-b-");
        let old_name = "report.txt";
        let new_name = "summary.txt";
        std::fs::write(a.path().join(old_name), "the visible file").unwrap();
        std::fs::write(b.path().join(old_name), "a different file").unwrap();
        std::fs::write(b.path().join(new_name), "the new folder").unwrap();
        let b_path = b.path().to_owned();
        let old = read(a.path(), &[]).unwrap();
        let new = read(b.path(), &[]).unwrap();
        let (_, answer) = driven(&mut lint, FilePanel::open(a.path()), move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(old)), cx);
            let row = v.items.iter().position(|it| it.name == old_name).unwrap();
            let old_open = v.row_action(cx, |row: &usize| PanelMsg::Open(*row));
            v.go(b_path.clone(), false, cx);
            v.message(PanelMsg::Open(row), cx);
            if v.on_done.is_some() {
                v.message(PanelMsg::Listed(v.visit, b_path, Ok(new)), cx);
                cx.after_flush(move |cx| {
                    old_open(&row, cx);
                    cx.update_main_view(|v: &mut PanelView, cx| {
                        let row = v.items.iter().position(|it| it.name == new_name).unwrap();
                        v.message(PanelMsg::Open(row), cx);
                    });
                });
            }
            vec![]
        });
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(b.path().join(new_name)));
    }

    #[test]
    fn returning_to_a_folder_ignores_the_listing_from_the_previous_visit() {
        let mut lint = crate::lint::Lint::new();
        let a = crate::test_dir::new("panel-return-a-");
        let b = crate::test_dir::new("panel-return-b-");
        let old_path = a.path().join("old.txt");
        let new_path = a.path().join("new.txt");
        std::fs::write(&old_path, "old contents").unwrap();
        let old = read(a.path(), &[]).unwrap();
        std::fs::rename(old_path, &new_path).unwrap();
        let new = read(a.path(), &[]).unwrap();
        let (a_path, b_path) = (a.path().to_owned(), b.path().to_owned());
        let (_, answer) = driven(&mut lint, FilePanel::open(a.path()), move |v, cx| {
            let first_request = v.visit;
            v.go(b_path, false, cx);
            v.go(a_path.clone(), false, cx);
            v.message(PanelMsg::Listed(v.visit, a_path.clone(), Ok(new)), cx);
            v.message(PanelMsg::Listed(first_request, a_path, Ok(old)), cx);
            v.message(PanelMsg::Open(0), cx);
            vec![]
        });
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(new_path));
    }

    #[test]
    fn opening_a_row_uses_its_raw_name_instead_of_its_display_twin() {
        use std::os::unix::ffi::OsStrExt as _;

        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-raw-open-");
        let raw = dir.path().join(std::ffi::OsStr::from_bytes(b"report-\xff.txt"));
        let twin = dir.path().join("report-�.txt");
        std::fs::write(&raw, "raw").unwrap();
        std::fs::write(&twin, "UTF-8").unwrap();
        let rows = read(dir.path(), &[]).unwrap();
        let refreshed = rows.clone();
        let (_, answer) = driven(&mut lint, FilePanel::open(dir.path()), move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
            let row = v.items.iter().position(|it| it.size == 3).unwrap();
            v.message(PanelMsg::Open(row), cx);
            vec![]
        });
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(raw.clone()));
        let panel = FilePanel::open(dir.path()).multiple().preselect([raw.clone()]);
        let (state, answer) = driven(&mut lint, panel, move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(refreshed.clone())), cx);
            let before_refresh = v.selected_files();
            v.message(PanelMsg::Changed, cx);
            let selection_stayed = v.selected_files() == before_refresh;
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(refreshed)), cx);
            v.message(PanelMsg::Ok, cx);
            vec![selection_stayed]
        });
        assert_eq!(state, [true]);
        assert_eq!(answer.unwrap().result, PanelResult::Several(vec![raw]));
    }

    #[test]
    fn a_folder_choice_preserves_the_selected_rows_raw_name() {
        use std::os::unix::ffi::OsStrExt as _;

        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-raw-folder-");
        let raw_name = std::ffi::OsStr::from_bytes(b"folder-\xff");
        let raw = dir.path().join(raw_name);
        std::fs::create_dir(&raw).unwrap();
        let rows = read(dir.path(), &[]).unwrap();
        std::fs::create_dir(dir.path().join("folder-�")).unwrap();
        let (_, answer) = driven(&mut lint, FilePanel::folder(dir.path()), move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
            v.list.state_mut().select(0);
            v.message(PanelMsg::Ok, cx);
            vec![]
        });
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(raw));
    }

    #[test]
    fn save_checks_and_replaces_the_spaced_name_from_the_selected_row() {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-spaced-save-");
        let name = " Notes.txt ";
        let spaced = dir.path().join(name);
        std::fs::write(&spaced, "keep its spaces").unwrap();
        std::fs::write(dir.path().join("Notes.txt"), "a separate file").unwrap();
        let (checked, paths) = std::sync::mpsc::channel();
        let panel = FilePanel::save(dir.path(), "initial.txt").check(move |p, _| {
            checked.send(p.to_owned()).unwrap();
            Verdict::Go
        });
        let rows = read(dir.path(), &[]).unwrap();
        let (state, answer) = driven(&mut lint, panel, move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
            let row = v.items.iter().position(|it| it.name == name).unwrap();
            v.list.state_mut().select(row);
            v.message(PanelMsg::Selected, cx);
            v.message(PanelMsg::Save, cx);
            let asked = v.confirm.is_some();
            v.message(PanelMsg::Replace(true), cx);
            vec![asked]
        });
        assert_eq!(state, [true]);
        assert_eq!(paths.try_recv().unwrap(), spaced);
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(spaced));
    }

    #[test]
    fn editing_a_selected_save_name_uses_the_literal_text_in_the_field() {
        use std::os::unix::ffi::OsStrExt as _;

        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-raw-save-");
        let raw = dir.path().join(std::ffi::OsStr::from_bytes(b" Draft-\xff.txt "));
        let twin = dir.path().join(" Draft-�.txt ");
        std::fs::write(&raw, "raw").unwrap();
        std::fs::write(&twin, "UTF-8").unwrap();
        let rows = read(dir.path(), &[]).unwrap();
        let panel = FilePanel::save(dir.path(), "initial.txt");
        for (edited, expected) in [(false, raw), (true, twin)] {
            let rows = rows.clone();
            let (_, answer) = driven(&mut lint, panel.clone(), move |v, cx| {
                v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
                let row = v.items.iter().position(|it| it.size == 3).unwrap();
                v.list.state_mut().select(row);
                v.message(PanelMsg::Selected, cx);
                if edited {
                    typed(v, " Draft-�.txt ", cx);
                }
                v.message(PanelMsg::Save, cx);
                v.message(PanelMsg::Replace(true), cx);
                vec![]
            });
            assert_eq!(answer.unwrap().result, PanelResult::Chosen(expected));
        }
    }

    #[test]
    fn german_folder_kinds_and_a_relisting_keep_the_open_panels_selection() {
        crate::test_language::in_language("en", || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-kinds-");
            for file in ["a.bin", "b.png", "c.zip"] {
                std::fs::write(dir.path().join(file), [0; 16]).unwrap();
            }
            let panel = FilePanel::open(dir.path()).multiple();
            let listing = read(dir.path(), &[]).unwrap();
            std::fs::remove_file(dir.path().join("c.zip")).unwrap();
            std::fs::write(dir.path().join("d.zip"), [0; 16]).unwrap();
            let refreshed = read(dir.path(), &[]).unwrap();
            let (restored, selection) = std::sync::mpsc::channel();
            let nodes = lint.tree_after(
                &window_options("Open"),
                move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
                move |view, cx| {
                    view.all = listing;
                    view.list.state_mut().sort = Some((1, true));
                    view.refilter(cx);
                    let row = |name| view.items.iter().position(|item| item.name == name).unwrap();
                    view.list.state_mut().select(row("a.bin"));
                    view.list.state_mut().selected.insert(row("b.png"));
                    view.list.focus(cx);
                    crate::words::set("de");
                    cx.invalidate();
                    cx.after_flush(move |cx| {
                        cx.update_main_view(|view: &mut PanelView, cx| {
                            let read_selection = |view: &PanelView, focused| {
                                let state = view.list.state();
                                let name_at = |row: Option<usize>| row.map(|i| view.items[i].name.clone());
                                (view.selected_files(), name_at(state.anchor), name_at(state.cursor()), focused)
                            };
                            let translated = read_selection(view, view.list.is_focused(cx));
                            view.message(PanelMsg::Listed(view.visit, view.panel.dir.clone(), Ok(refreshed)), cx);
                            let relisted = read_selection(view, view.list.is_focused(cx));
                            restored.send([translated, relisted]).unwrap();
                        });
                    });
                },
            );
            let rows = nodes.iter().filter(|node| node.role == "Row").filter_map(|node| node.name.as_deref()).collect::<Vec<_>>();
            assert_eq!(rows.len(), 3);
            for (row, kind) in rows.iter().zip(["Archiv", "Bild", "Dokument"]) {
                assert!(row.contains(kind), "expected {kind} in {row}");
            }
            for (paths, anchor, cursor, focused) in selection.try_recv().unwrap() {
                assert_eq!(paths, [dir.path().join("b.png"), dir.path().join("a.bin")]);
                assert_eq!((anchor.as_deref(), cursor.as_deref()), (Some("b.png"), Some("b.png")));
                assert!(focused);
            }
        });
    }

    /// A Save panel with Markdown, Rich Text and Plain Text, on Plain
    /// Text, with a note for each (Markdown's being worked out).
    fn formats(dir: &Path, name: &str) -> FilePanel {
        let extensions = [("md", &["md", "markdown"][..], true), ("rtf", &["rtf"][..], true), ("txt", &["txt"][..], false)]
            .map(|(option, ext, added)| Extensions { option: option.into(), extensions: ext.iter().map(|e| (*e).to_owned()).collect(), added })
            .to_vec();
        let options = [("md", "Markdown"), ("rtf", "Rich Text (RTF)"), ("txt", "Plain Text")].map(|(id, label)| (id.to_owned(), label.to_owned())).to_vec();
        let choice = Choice { id: "format".into(), label: "Format:".into(), options, value: "txt".into() };
        let notes = vec![
            ("md".to_owned(), Note::Checking("Checking what each format keeps…".into())),
            ("rtf".to_owned(), Note::Keeps("Rich Text keeps everything in this document.".into())),
            ("txt".to_owned(), Note::Loses("Plain Text keeps only the text of this document.".into())),
        ];
        FilePanel::save(dir, name).format(choice, extensions).notes(notes)
    }

    /// The name, as the field has it, and its selection.
    fn named(v: &PanelView, cx: &mut Cx<PanelView>) -> (String, std::ops::Range<usize>) {
        let field = v.name.as_ref().expect("a name field").read(cx);
        (field.text().to_owned(), field.selection())
    }

    fn typed(v: &mut PanelView, name: &str, cx: &mut Cx<PanelView>) {
        let name = name.to_owned();
        v.name.as_ref().expect("a name field").update(cx, move |f, cx| f.set_text(name, cx));
        v.message(PanelMsg::Named, cx);
    }

    /// A Save panel's name and Format pop-up agree: it opens with the
    /// name's stem selected, to type over; a format chosen gives the name
    /// its extension, a selection in the stem kept; a name typed with one
    /// of a format's extensions, in any case, chooses that format. Save
    /// waits while the chosen format's note is being worked out, so a
    /// note for older text never lets a save through. Plain Text saves a
    /// name as typed, and the question about the file there names which
    /// file it is, for the save to check it replaces only that one. The
    /// note that warns is read by agents as a Warning.
    #[test]
    fn a_save_panels_name_and_format_agree() {
        crate::test_language::in_language("en", || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-format-");
            let readme = dir.path().join("README");
            std::fs::write(&readme, "there").unwrap();
            let panel = formats(dir.path(), "Trip plan.txt");
            let (tx, rx) = std::sync::mpsc::channel();
            let nodes = lint.tree_after(
                &window_options("Save As"),
                move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
                move |v, cx| {
                    let opened = named(v, cx);
                    v.message(PanelMsg::Choice(0, "md".into()), cx);
                    let markdown = named(v, cx);
                    typed(v, "Notes.RTF", cx);
                    let rich = v.chosen_format();
                    v.message(PanelMsg::Choice(0, "md".into()), cx);
                    v.message(PanelMsg::Save, cx);
                    let held = (v.on_done.is_some(), v.confirm.is_none(), named(v, cx).0);
                    v.message(PanelMsg::Choice(0, "txt".into()), cx);
                    typed(v, "README", cx);
                    v.message(PanelMsg::Save, cx);
                    let _ = tx.send((opened, markdown, rich, held, v.confirm.clone()));
                },
            );
            let (opened, markdown, rich, held, confirm) = rx.try_recv().expect("the panel wasn't driven");
            assert_eq!(opened, ("Trip plan.txt".to_owned(), 0..9));
            assert_eq!(markdown, ("Trip plan.md".to_owned(), 0..9));
            assert_eq!(rich.as_deref(), Some("rtf"));
            assert_eq!(held, (true, true, "Notes.md".to_owned()), "Save went ahead while the note was being worked out");
            assert_eq!(confirm, Some((readme.clone(), files::Identity::at(&readme).unwrap(), false)));
            assert!(nodes.iter().any(|n| n.role == "Warning" && n.name.as_deref() == Some("Plain Text keeps only the text of this document.")), "{nodes:?}");
            // On a format whose note is being worked out, the note says so
            // and Save is off.
            let panel = formats(dir.path(), "Trip plan.txt");
            let checking = lint.tree_after(&window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx), |v, cx| v.message(PanelMsg::Choice(0, "md".into()), cx));
            assert!(checking.iter().any(|n| n.name.as_deref() == Some("Checking what each format keeps…")), "{checking:?}");
            assert!(checking.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Save") && !n.enabled), "{checking:?}");
        });
    }

    /// An app's question before a save (`Verdict::Ask`) stands in for the
    /// panel's fields as an alert card, read by agents as an Alert; a
    /// change to the note shown (the document changed under it) puts it
    /// away, and the fields come back. A refused name is said as an Error.
    #[test]
    fn a_save_panels_question_goes_when_its_document_changes() {
        crate::test_language::in_language("en", || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-card-");
            std::fs::write(dir.path().join("Minutes.txt"), "there").unwrap();
            let panel = formats(dir.path(), "Minutes.txt").check(|path, _| match path.file_name().and_then(|n| n.to_str()) {
                Some("Minutes.txt") => Verdict::Ask(Card {
                    title: "Replace “Minutes.txt”?".into(),
                    detail: "Plain Text keeps only the text of this document.\n\nThe original file will be kept in this folder as “Minutes (original).txt”.".into(),
                    warning: true,
                    action: "Replace".into(),
                    tag: "keep".into(),
                }),
                _ => Verdict::Refuse("“Elsewhere.txt” is a link to a file that isn’t there, so nothing was saved. Choose another name.".into()),
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let asked = lint.tree_after(
                &window_options("Save As"),
                {
                    let panel = panel.clone();
                    move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx)
                },
                move |v, cx| {
                    v.message(PanelMsg::Save, cx);
                    let _ = tx.send(v.card.is_some());
                },
            );
            assert!(rx.try_recv().expect("the panel wasn't driven"), "no question asked");
            assert!(asked.iter().any(|n| n.role == "Alert" && n.name.as_deref().is_some_and(|n| n.contains("Replace “Minutes.txt”?"))), "{asked:?}");
            let (tx, rx) = std::sync::mpsc::channel();
            let changed = lint.tree_after(
                &window_options("Save As"),
                move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
                move |v, cx| {
                    v.message(PanelMsg::Save, cx);
                    let notes = ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Checking("Checking what each format keeps…".into()))).to_vec();
                    v.message(PanelMsg::Notes(notes, v.panel.dir.clone()), cx);
                    let gone = v.card.is_none();
                    typed(v, "Elsewhere.txt", cx);
                    v.message(PanelMsg::Notes(vec![("txt".to_owned(), Note::Keeps("Plain Text keeps everything in this document.".into()))], v.panel.dir.clone()), cx);
                    v.message(PanelMsg::Save, cx);
                    let _ = tx.send(gone);
                },
            );
            assert!(rx.try_recv().expect("the panel wasn't driven"), "the question stayed over a document that changed");
            assert!(!changed.iter().any(|n| n.role == "Alert"), "{changed:?}");
            assert!(changed.iter().any(|n| n.role == "Error" && n.name.as_deref().is_some_and(|n| n.contains("Elsewhere.txt"))), "{changed:?}");
        });
    }

    /// The Format pop-up's notes are for the folder they were worked out
    /// for. In another folder, Save and a question's Replace wait for the
    /// app's notes for that one, and the answer carries the note shown.
    /// Before, Save answered at once under the last folder's notes, which
    /// could say the header and footer would be kept where they couldn't.
    #[test]
    fn a_save_panel_waits_for_the_notes_of_its_folder() {
        let home = crate::test_dir::new("panel-notes-home-");
        let configure = |cmd: &mut std::process::Command| {
            cmd.current_dir(home.path());
        };
        in_home_with(home.path(), configure, || {
            let mut lint = crate::lint::Lint::new();
            let dir = Path::new("/proc/self/cwd");
            let other = dir.join("Other");
            std::fs::create_dir(&other).unwrap();
            std::fs::write(other.join("Minutes.txt"), "there").unwrap();
            let visited = other.clone();
            let answer = Arc::new(std::sync::Mutex::new(None));
            let (tx, rx) = std::sync::mpsc::channel();
            let given = answer.clone();
            let notes = |said: &str| ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Loses(said.to_owned().into()))).to_vec();
            let (here, there) = (notes("Here."), notes("There."));
            let panel = formats(dir, "Minutes.txt").notes(here);
            let _ = lint.tree_after(
                &window_options("Save As"),
                move |cx| {
                    let given = given.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| *given.lock().unwrap() = Some(a)), cx)
                },
                move |v, cx| {
                    v.message(PanelMsg::GoTo(other.join("Minutes.txt")), cx);
                    v.message(PanelMsg::Save, cx);
                    let waited = v.confirm.is_none() && v.on_done.is_some();
                    v.message(PanelMsg::Notes(there, other.clone()), cx);
                    v.message(PanelMsg::Save, cx);
                    let asked = v.confirm.is_some();
                    v.message(PanelMsg::Replace(true), cx);
                    let _ = tx.send((waited, asked));
                },
            );
            assert_eq!(rx.try_recv().expect("the panel wasn't driven"), (true, true), "Save went on under another folder's notes");
            let answer = answer.lock().unwrap().take().expect("no answer");
            assert_eq!(answer.note, Some(Note::Loses("There.".into())));
            let deadline = std::time::Instant::now() + crate::lint::HANG_GUARD;
            while places::load().recent.first() != Some(&visited) {
                assert!(std::time::Instant::now() < deadline, "the navigation worker didn't write Places");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
    }

    /// The name a click in the list or Go to File or Folder gives chooses
    /// its format, as a typed one does, before Save decides. A question
    /// goes when the format changes or the name becomes another, and a
    /// double-click on another file is a new answer, never the yes to the
    /// question up. A check's answer that comes after the name changed
    /// changes nothing, and the question's Cancel gives the name the
    /// keyboard back. Before, Plain Text stayed chosen over Report.rtf, the
    /// question about A.rtf answered for A.md, and a double-click said
    /// yes to a question about another file.
    #[test]
    fn a_save_panels_question_and_format_follow_the_name_chosen() {
        crate::test_language::in_language("en", || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-chosen-");
            for name in ["A.rtf", "Report.rtf", "Notes.txt"] {
                std::fs::write(dir.path().join(name), "there").unwrap();
            }
            let keeps = ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Keeps("Keeps everything.".into()))).to_vec();
            let panel = formats(dir.path(), "A.txt").notes(keeps);
            let listing = read(dir.path(), &[]).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let answered = std::sync::Arc::new(std::sync::Mutex::new(None));
            let answer = answered.clone();
            lint.tree_after(
                &window_options("Save As"),
                move |cx| {
                    let answer = answer.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| *answer.lock().unwrap() = Some(a)), cx)
                },
                move |v, cx| {
                    v.all = listing;
                    v.refilter(cx);
                    let row = |v: &PanelView, name: &str| v.items.iter().position(|it| it.name == name).expect(name);
                    // A click on Report.rtf, from Plain Text.
                    let report = row(v, "Report.rtf");
                    v.list.state_mut().select(report);
                    v.message(PanelMsg::Selected, cx);
                    let clicked = v.chosen_format();
                    // A question about A.rtf, then Markdown chosen.
                    typed(v, "A.rtf", cx);
                    v.message(PanelMsg::Save, cx);
                    let asked = v.confirm.as_ref().map(|(p, _, _)| p.clone());
                    v.message(PanelMsg::Choice(0, "md".into()), cx);
                    let after_format = (v.confirm.is_none(), named(v, cx).0, v.on_done.is_some());
                    // Asked again about A.rtf; a double-click on Notes.txt.
                    typed(v, "A.rtf", cx);
                    v.message(PanelMsg::Save, cx);
                    let again = v.confirm.is_some();
                    let notes = row(v, "Notes.txt");
                    v.message(PanelMsg::Open(notes), cx);
                    let confirm = v.confirm.as_ref().map(|(p, _, _)| p.clone());
                    // An answer from a check that no longer answers (a
                    // name since changed) changes nothing.
                    let other = v.panel.dir.join("A.rtf");
                    v.message(PanelMsg::Checked(u64::MAX, other, Checked::Free), cx);
                    let kept = v.confirm.as_ref().map(|(p, _, _)| p.clone()) == confirm && v.on_done.is_some();
                    // Its Cancel clicked (the button had the keyboard).
                    v.list.focus(cx);
                    v.message(PanelMsg::Replace(false), cx);
                    let typing = kept && v.confirm.is_none() && v.name.as_ref().is_some_and(|f| f.is_focused(cx));
                    let _ = tx.send((clicked, asked, after_format, again, v.chosen_format(), confirm, typing));
                },
            );
            let (clicked, asked, after_format, again, opened, confirm, typing) = rx.try_recv().expect("the panel wasn't driven");
            assert_eq!(clicked.as_deref(), Some("rtf"), "a name clicked in the list didn't choose its format");
            assert_eq!(asked, Some(dir.path().join("A.rtf")));
            assert_eq!(after_format, (true, "A.md".to_owned(), true), "the question about A.rtf outlived the format");
            assert!(again);
            assert_eq!(opened.as_deref(), Some("txt"));
            assert_eq!(confirm, Some(dir.path().join("Notes.txt")), "the double-click didn't ask about the file it opened");
            // (The window's close answers Cancelled, after the test.)
            assert!(!answered.lock().unwrap().as_ref().is_some_and(|a| matches!(a.result, PanelResult::Chosen(_))), "a double-click, or a stale check, answered the question about another file");
            assert!(typing, "the name didn't take the keyboard back from the question's Cancel, or a stale check changed the question");
        });
    }

    /// A file opened from the list with the keyboard there, whose name
    /// the app's check refuses in favour of another (`Verdict::RefuseAs`),
    /// gives the name field that other name, its stem selected, and the
    /// keyboard, so Return saves the name proposed. Before, the keyboard
    /// stayed in the list, where Return opened the refused file again
    /// and typing searched the list.
    #[test]
    fn a_name_proposed_for_a_file_opened_from_the_list_takes_the_keyboard() {
        crate::test_language::in_language("en", || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-propose-");
            std::fs::write(dir.path().join("Notes.rtf"), "{\\rtf1 Notes}").unwrap();
            let listing = read(dir.path(), &[]).unwrap();
            let answered = std::sync::Arc::new(std::sync::Mutex::new(None));
            let answer = answered.clone();
            let panel = FilePanel::save(dir.path(), "Untitled.md").check(|path, _| match path.extension().and_then(|e| e.to_str()) {
                Some("rtf") => Verdict::RefuseAs("“Notes.rtf” wasn’t saved. Choose another name.".into(), "Notes.md".into()),
                _ => Verdict::Go,
            });
            let (tx, rx) = std::sync::mpsc::channel();
            lint.tree_after(
                &window_options("Save As"),
                move |cx| {
                    let answer = answer.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| *answer.lock().unwrap() = Some(a)), cx)
                },
                move |v, cx| {
                    v.all = listing;
                    v.refilter(cx);
                    let notes = v.items.iter().position(|it| it.name == "Notes.rtf").expect("Notes.rtf listed");
                    v.list.state_mut().select(notes);
                    v.list.focus(cx);
                    v.message(PanelMsg::Open(notes), cx);
                    let proposed = (named(v, cx), v.refused.is_some(), v.name.as_ref().is_some_and(|f| f.is_focused(cx)));
                    v.message(PanelMsg::Save, cx);
                    let _ = tx.send(proposed);
                },
            );
            let (named, refused, typing) = rx.try_recv().expect("the panel wasn't driven");
            assert_eq!(named, ("Notes.md".to_owned(), 0..5), "the name proposed, its stem selected");
            assert!(refused, "the refusal wasn't said");
            assert!(typing, "the keyboard stayed in the list");
            let chosen = answered.lock().unwrap().take().map(|a| a.result);
            assert!(matches!(&chosen, Some(PanelResult::Chosen(path)) if *path == dir.path().join("Notes.md")), "{chosen:?}");
        });
    }

    /// Save on the name of what isn't a file asks nothing and answers
    /// nothing: a folder (a link to one too), and a pipe, each say why in
    /// the refused look, read by agents as an Error, and the name keeps
    /// the keyboard. A folder chosen in the list while the question about
    /// a file is up puts the question away, the name kept, and the answer
    /// of the check it came from changes nothing. A question asked again
    /// on a panel opened again, whose file has gone, isn't asked. Before,
    /// a folder's name was asked about and then looped, and a folder
    /// chosen left the question up.
    #[test]
    fn a_save_panel_refuses_a_name_that_isnt_a_files() {
        use std::os::unix::ffi::OsStrExt as _;
        crate::test_language::in_language("en", || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-not-files-");
            std::fs::create_dir(dir.path().join("Notes")).unwrap();
            std::os::unix::fs::symlink(dir.path().join("Notes"), dir.path().join("Linked")).unwrap();
            std::fs::write(dir.path().join("A.txt"), "there").unwrap();
            let pipe = std::ffi::CString::new(dir.path().join("pipe").as_os_str().as_bytes()).unwrap();
            // SAFETY: a C string, alive for the call.
            assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
            let listing = read(dir.path(), &[]).unwrap();
            let answered = std::sync::Arc::new(std::sync::Mutex::new(None));
            let answer = answered.clone();
            let panel = FilePanel::save(dir.path(), "Untitled");
            let (tx, rx) = std::sync::mpsc::channel();
            let refused = lint.tree_after(
                &window_options("Save As"),
                move |cx| {
                    let answer = answer.clone();
                    PanelView::new(panel.clone(), Box::new(move |a| *answer.lock().unwrap() = Some(a)), cx)
                },
                move |v, cx| {
                    v.all = listing;
                    v.refilter(cx);
                    let mut said = Vec::new();
                    for name in ["Notes", "Linked", "pipe"] {
                        typed(v, name, cx);
                        v.message(PanelMsg::Save, cx);
                        let reason = v.refused.as_ref().map(|why| why.to_string()).unwrap_or_default();
                        said.push((reason, v.confirm.is_none(), v.name.as_ref().is_some_and(|f| f.is_focused(cx))));
                    }
                    // The question about A.txt, then the folder chosen.
                    typed(v, "A.txt", cx);
                    v.message(PanelMsg::Save, cx);
                    let (asked, check) = (v.confirm.is_some(), v.checks);
                    let folder = v.items.iter().position(|it| it.name == "Notes").unwrap();
                    v.list.state_mut().select(folder);
                    v.message(PanelMsg::Selected, cx);
                    v.message(PanelMsg::Checked(check, v.panel.dir.join("A.txt"), Checked::Exists(None)), cx);
                    let after = (asked, v.confirm.is_none(), named(v, cx).0);
                    // (The pipe's refusal again, for the tree to show.)
                    typed(v, "pipe", cx);
                    v.message(PanelMsg::Save, cx);
                    let _ = tx.send((said, after));
                },
            );
            let (said, after) = rx.try_recv().expect("the panel wasn't driven");
            assert_eq!(
                said,
                [
                    ("“Notes” is a folder. Choose another name, or open the folder to save in it.".to_owned(), true, true),
                    ("“Linked” is a folder. Choose another name, or open the folder to save in it.".to_owned(), true, true),
                    ("“pipe” isn’t a file, so it can’t be replaced. Choose another name.".to_owned(), true, true),
                ]
            );
            assert!(refused.iter().any(|n| n.role == "Error" && n.name.as_deref().is_some_and(|n| n.contains("“pipe” isn’t a file"))), "{refused:?}");
            assert_eq!(after, (true, true, "A.txt".to_owned()), "the question outlived the folder chosen, or the check before it asked again");
            assert!(answered.lock().unwrap().as_ref().is_none_or(|a| !matches!(a.result, PanelResult::Chosen(_))), "a name that isn't a file's was answered");
            // Opened again asking about a file that has gone since.
            let panel = FilePanel::save(dir.path(), "Gone.txt").asking_replace();
            let (tx, rx) = std::sync::mpsc::channel();
            lint.tree_after(
                &window_options("Save As"),
                move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
                move |v, _| {
                    let _ = tx.send((v.confirm.is_none(), v.on_done.is_some()));
                },
            );
            assert_eq!(rx.try_recv().expect("the panel wasn't driven"), (true, true), "a question about a file that has gone was asked, or answered");
            // A refusal stands in for the reason the panel opened with,
            // until the name or the folder changes.
            let panel = FilePanel::save(dir.path(), "Notes").reason(Reason::Says("Opened with this reason.".into()));
            let inside = dir.path().join("Notes");
            let (tx, rx) = std::sync::mpsc::channel();
            let back = lint.tree_after(
                &window_options("Save As"),
                move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
                move |v, cx| {
                    v.message(PanelMsg::Save, cx);
                    let refused = v.refused.is_some();
                    typed(v, "Fresh.txt", cx);
                    let renamed = v.refused.is_none();
                    typed(v, "Notes", cx);
                    v.message(PanelMsg::Save, cx);
                    let again = v.refused.is_some();
                    v.go(inside, false, cx);
                    let _ = tx.send((refused, renamed, again, v.refused.is_none()));
                },
            );
            assert_eq!(rx.try_recv().expect("the panel wasn't driven"), (true, true, true, true), "a refusal outlived the name or the folder it was about");
            assert!(back.iter().any(|n| n.name.as_deref() == Some("Opened with this reason.")) && !back.iter().any(|n| n.role == "Error"), "{back:?}");
        });
    }

    /// `panel`'s view built and `drive` run on it: what `drive` read, and
    /// the panel's answer, if it gave one before its window closed.
    fn driven(lint: &mut crate::lint::Lint, panel: FilePanel, drive: impl FnOnce(&mut PanelView, &mut Cx<PanelView>) -> Vec<bool> + Send + 'static) -> (Vec<bool>, Option<Answer>) {
        let answer = Arc::new(std::sync::Mutex::new(None));
        let given = answer.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        lint.tree_after(
            &window_options("Save As"),
            move |cx| {
                let given = given.clone();
                // (The close `tree_after` makes at the end answers Cancelled,
                // on the window's looper, before or after the answer is
                // read here. No case cancels, so that answer is left out.)
                let given = move |a: Answer| {
                    if a.result != PanelResult::Cancelled {
                        *given.lock().unwrap() = Some(a);
                    }
                };
                PanelView::new(panel.clone(), Box::new(given), cx)
            },
            move |v, cx| {
                let _ = tx.send(drive(v, cx));
            },
        );
        let read = rx.try_recv().expect("the panel wasn't driven");
        (read, answer.lock().unwrap().take())
    }

    /// Runs `run` in English with a private home and config directory.
    fn in_home(home: &Path, run: impl FnOnce()) {
        in_home_with(home, |_| {}, run);
    }

    fn in_home_with(home: &Path, configure: impl FnOnce(&mut std::process::Command), run: impl FnOnce()) {
        const CHILD: &str = "OLO_TEST_HOME_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return crate::test_language::in_language("en", run);
        }
        let name = std::thread::current().name().unwrap().to_owned();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", &name, "--nocapture"]).env(CHILD, "1").env("HOME", home).env("XDG_CONFIG_HOME", home.join(".config")).stdout(std::process::Stdio::piped());
        configure(&mut command);
        let mut child = command.spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut out = String::new();
            let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
            out
        });
        const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap()
                && reader.is_finished()
            {
                break status;
            }
            if started.elapsed() >= HANG_GUARD {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{name} did not finish within {HANG_GUARD:?}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let report = reader.join().unwrap();
        assert!(status.success() && report.contains("1 passed"), "{name} ({status})\n{report}");
    }

    /// A Save panel opened again with a question about a name in a folder
    /// that has gone opens in the home folder, and asks nothing there
    /// until Save is pressed, its notes in or not (code review's finding
    /// 12 on FIX 3). Before, it asked about the home folder's file of that
    /// name, which the person never chose.
    #[test]
    fn a_save_panel_opened_again_in_a_folder_that_has_gone_asks_nothing() {
        let home = crate::test_dir::new("panel-home-");
        std::fs::write(home.path().join("Notes.txt"), "theirs").unwrap();
        in_home(home.path(), || {
            let mut lint = crate::lint::Lint::new();
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let notes = ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Loses("Plain Text keeps only the text of this document.".into()))).to_vec();
            let card = Card { title: "Replace “Notes.txt”?".into(), detail: "The original file will be kept.".into(), warning: true, action: "Replace".into(), tag: "keep".into() };
            for check in [false, true] {
                let panel = formats(&home.join("work"), "Notes.txt").notes(notes.clone());
                let panel = match check {
                    true => panel
                        .check({
                            let card = card.clone();
                            move |_, _| Verdict::Ask(card.clone())
                        })
                        .checking_again(),
                    false => panel.asking_replace(),
                };
                let (notes, home) = (notes.clone(), home.clone());
                let (read, answer) = driven(&mut lint, panel, move |v, cx| {
                    let there = v.panel.dir.clone();
                    v.message(PanelMsg::Notes(notes, there.clone()), cx);
                    vec![there == home, v.card.is_none() && v.confirm.is_none() && v.checking_name.is_none()]
                });
                assert_eq!(read, [true, true], "check: {check}: a question was asked about the home folder’s file");
                assert!(answer.is_none());
            }
            assert_eq!(std::fs::read_to_string(home.join("Notes.txt")).unwrap(), "theirs");
        });
    }

    /// A Save panel opened again for the same save (`checking_again`)
    /// asks about its name as it is then, once the notes of its folder are
    /// in. Over the file there it shows the app's question, and Replace
    /// says it answered the question the panel opened with
    /// (`Answer::again`); after a Cancel, Save asks again and that Replace
    /// doesn't say so. Over a name whose file has gone it asks and answers
    /// nothing until Save is pressed; over a folder it gives the folder's
    /// reason; and a name typed while it waits for the notes drops it. An
    /// app's question is never shown over a name with no file. No row
    /// chosen while it waits drops it too. A note changed while a check is
    /// out on a worker leaves that check unanswered, even when its answer
    /// comes late, and a panel opened again asks once the notes are ready
    /// again. A folder chosen while it waits leaves the panel at rest only
    /// once that folder is listed. Before, a panel opened again put up a card made before it
    /// opened, whatever was at the name then, an answer didn't say which
    /// question it answered, a late answer put up a question made for the
    /// note before, and a folder chosen told the panel at rest with the
    /// old folder's listing.
    #[test]
    fn a_save_panel_opened_again_asks_about_what_is_there_now() {
        crate::test_language::in_language("en", || {
            let mut lint = crate::lint::Lint::new();
            let dir = crate::test_dir::new("panel-again-");
            let minutes = dir.path().join("Minutes.txt");
            std::fs::write(&minutes, "there").unwrap();
            let card = Card {
                title: "Replace “Minutes.txt”?".into(),
                detail: "The original file will be kept in this folder as “Minutes (original).txt”.".into(),
                warning: true,
                action: "Replace".into(),
                tag: "keep".into(),
            };
            let notes = |note: fn(SharedString) -> Note| ["md", "rtf", "txt"].map(|id| (id.to_owned(), note("Plain Text keeps only the text of this document.".into()))).to_vec();
            let again = |notes: Vec<(String, Note)>| {
                let card = card.clone();
                formats(dir.path(), "Minutes.txt").notes(notes).check(move |_, _| Verdict::Ask(card.clone())).checking_again()
            };
            let up = |v: &PanelView, asked: bool| v.card.as_ref().is_some_and(|(_, _, again)| *again == asked);
            // Replace on the question it opened with, and on one Save asked.
            let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, cx| {
                let read = vec![up(v, true)];
                v.message(PanelMsg::Replace(true), cx);
                read
            });
            let answer = answer.expect("no answer");
            assert_eq!((read, answer.card.as_deref(), answer.again), (vec![true], Some("keep"), true));
            let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, cx| {
                v.message(PanelMsg::Replace(false), cx);
                v.message(PanelMsg::Save, cx);
                let read = vec![up(v, false)];
                v.message(PanelMsg::Replace(true), cx);
                read
            });
            let answer = answer.expect("no answer");
            assert_eq!((read, answer.card.as_deref(), answer.again), (vec![true], Some("keep"), false), "a question Save asked was answered as the one the panel opened with");
            // The question waits for the notes, and a name typed meanwhile
            // drops it.
            let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
                let waited = v.card.is_none();
                v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
                vec![waited, up(v, true)]
            });
            assert_eq!(read, [true, true], "the question was asked before the notes were in");
            let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
                typed(v, "Other.txt", cx);
                typed(v, "Minutes.txt", cx);
                v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
                vec![v.card.is_none(), v.checking_name.is_none()]
            });
            assert_eq!(read, [true, true], "a question outlived the name typed while it waited");
            // No row chosen while it waits: dropped too.
            let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
                let none = v.list.state().single().is_none();
                v.message(PanelMsg::Selected, cx);
                v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
                vec![none, v.card.is_none(), v.checking_name.is_none()]
            });
            assert_eq!(read, [true, true, true], "a question outlived the row chosen while it waited");
            // The note changed while its check is still out on a worker:
            // that check no longer answers, even late, and the panel is at
            // rest only once the worker is back. (A worker still out with
            // an older check makes Save's wait for it.)
            let held = card.clone();
            let (read, _) = driven(&mut lint, formats(dir.path(), "Minutes.txt").notes(notes(Note::Loses)).check(move |_, _| Verdict::Ask(held.clone())), {
                let (card, minutes) = (card.clone(), minutes.clone());
                move |v, cx| {
                    // Only the Save check is held in this fixture.
                    v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(Vec::new())), cx);
                    v.worker = Some(0);
                    v.message(PanelMsg::Save, cx);
                    let asked = v.checking_name;
                    v.message(PanelMsg::Notes(notes(Note::Checking), v.panel.dir.clone()), cx);
                    let rested = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let told = rested.clone();
                    v.at_rest(Box::new(move || told.store(true, std::sync::atomic::Ordering::Relaxed)));
                    let early = rested.load(std::sync::atomic::Ordering::Relaxed);
                    v.message(PanelMsg::Checked(0, minutes.clone(), Checked::Exists(None)), cx);
                    let back = rested.load(std::sync::atomic::Ordering::Relaxed);
                    if let Some(asked) = asked {
                        v.message(PanelMsg::Checked(asked, minutes, Checked::Asked(card)), cx);
                    }
                    vec![asked.is_some(), !early, back, v.card.is_none() && v.confirm.is_none()]
                }
            });
            assert_eq!(read, [true, true, true, true], "a check under way answered after its note changed, or the panel rested before its worker was back");
            // So in a panel opened again: it asks once the notes are ready
            // again, and the question is still the one it opened with.
            let (read, _) = driven(&mut lint, again(notes(Note::Checking)), {
                let (card, minutes) = (card.clone(), minutes.clone());
                move |v, cx| {
                    v.worker = Some(0);
                    v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
                    let asked = v.checking_name;
                    v.message(PanelMsg::Notes(notes(Note::Checking), v.panel.dir.clone()), cx);
                    v.message(PanelMsg::Checked(0, minutes.clone(), Checked::Exists(None)), cx);
                    if let Some(asked) = asked {
                        v.message(PanelMsg::Checked(asked, minutes, Checked::Asked(card)), cx);
                    }
                    let none = v.card.is_none();
                    v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
                    vec![asked.is_some(), none, up(v, true)]
                }
            });
            assert_eq!(read, [true, true, true], "a panel opened again lost its question to a note changed under its check");
            // Another folder chosen while it waits for its notes: the
            // panel is at rest only once that folder is listed.
            let sub = dir.path().join("Archive");
            std::fs::create_dir_all(&sub).unwrap();
            let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
                v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(Vec::new())), cx);
                let rested = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let told = rested.clone();
                v.at_rest(Box::new(move || told.store(true, std::sync::atomic::Ordering::Relaxed)));
                let waited = !rested.load(std::sync::atomic::Ordering::Relaxed);
                let left = v.panel.dir.clone();
                let left_request = v.visit;
                v.go(sub.clone(), false, cx);
                let moved = !rested.load(std::sync::atomic::Ordering::Relaxed);
                v.message(PanelMsg::Listed(left_request, left, Ok(Vec::new())), cx);
                let old = !rested.load(std::sync::atomic::Ordering::Relaxed);
                v.message(PanelMsg::Listed(v.visit, sub, Ok(Vec::new())), cx);
                vec![waited, moved, old, rested.load(std::sync::atomic::Ordering::Relaxed)]
            });
            assert_eq!(read, [true, true, true, true], "the panel was at rest before the folder it went to was listed");
            // The file gone: nothing asked or answered until Save.
            std::fs::remove_file(&minutes).unwrap();
            let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, cx| {
                let read = vec![v.card.is_none(), v.on_done.is_some()];
                v.message(PanelMsg::Save, cx);
                read
            });
            let answer = answer.expect("Save didn't answer");
            assert_eq!(read, [true, true], "a question about a file that has gone was asked, or answered");
            assert_eq!((answer.result, answer.card, answer.again), (PanelResult::Chosen(minutes.clone()), None, false));
            // A folder there: its reason, never the app's question.
            std::fs::create_dir(&minutes).unwrap();
            let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, _| {
                vec![v.card.is_none(), v.refused.as_ref().is_some_and(|why| why.as_ref() == "“Minutes.txt” is a folder. Choose another name, or open the folder to save in it.")]
            });
            assert_eq!(read, [true, true], "the app's question was shown over a folder");
            assert!(answer.is_none());
        });
    }
}
