//! StyledEdit: BeOS's text editor. Plain text files with fonts, sizes,
//! colours and styles kept beside the text in attributes (doc.rs), so
//! other programs still see plain text. One window per document; Find and
//! Replace windows as in Haiku; unsaved work survives a reload. On Olo's
//! kit: the document in the kit's editor (`olo_kit::editor`), its
//! paragraphs' indents and tabs on the kit's ruler.
//!
//! A file's kind sets how it's shown ([`Mode`]): source code (by its name
//! or `#!` line) in the kit's code view (`olo_kit::code`: coloured by its
//! language, line numbers), Markdown as it looks or as its source
//! (markdown.rs), anything else as a styled document.

mod convert;
mod doc;
use olo_kit::files::entry;
mod fonts;
mod keeps;
mod markdown;
mod pages;
mod pictures;
mod save_all;
mod saving;
mod table;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use olo_kit::{
    Child, ClickEvent, ClipboardEntry, ClipboardItem, Cx, Element, ExternalPaths, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, LocalWindow, Menu, MenuBar, MenuItem,
    ParentElement as _, Pixels, Point, Styled as _, View, ViewRef, WindowHandle, WindowOptions, canvas,
    code::{self, Code},
    div,
    editor::{self, EditKey, Editor, EditorHost},
    file_panel::{self, Choice, FilePanel, Filter, PanelResult},
    instance::{self, Launch},
    metrics as m, px, style, theme,
    widgets::{
        Button, CheckBox, SCROLL_BAR, StringView, TextControl, TextField, TextFieldEvent, ToolBar, button_row, heading, open_alert, open_app_alert,
        ruler::{self, Ruler, RulerEvent},
        text_field,
    },
};
use serde::{Deserialize, Serialize};

use doc::{Align, Change, Doc, Run, Style};

const APP_ID: &str = "olo.styled-edit";

/// The Font ▸ Color menu (Black is the document's text colour, so it
/// reads in dark mode too).
const COLORS: [(&str, Option<[u8; 3]>); 7] = [
    ("Black", None),
    ("Red", Some([220, 0, 0])),
    ("Green", Some([0, 150, 0])),
    ("Blue", Some([0, 0, 220])),
    ("Cyan", Some([0, 160, 180])),
    ("Magenta", Some([190, 0, 190])),
    ("Yellow", Some([210, 170, 0])),
];

// The menus' items with numbers in them, written out: a window says its
// menus at every body, and these were made again each time
// (`menus_say_the_commands_they_always_did` checks them).
/// `doc::Kind::ALL`'s commands, in its order.
const KIND_COMMANDS: [&str; 7] = ["kind:body", "kind:title", "kind:heading-1", "kind:heading-2", "kind:heading-3", "kind:quote", "kind:code"];
/// `doc::SIZES`' items, in its order.
const SIZE_ITEMS: [(&str, &str); 10] =
    [("9", "size:9"), ("10", "size:10"), ("11", "size:11"), ("12", "size:12"), ("14", "size:14"), ("18", "size:18"), ("24", "size:24"), ("36", "size:36"), ("48", "size:48"), ("72", "size:72")];
/// `COLORS`' commands, in its order.
const COLOR_COMMANDS: [&str; 7] = ["color:0", "color:1", "color:2", "color:3", "color:4", "color:5", "color:6"];
/// Markdown's Paragraph ▸ Heading 1 to 6.
const MD_HEADINGS: [(&str, &str); 6] =
    [("Heading 1", "md:heading-1"), ("Heading 2", "md:heading-2"), ("Heading 3", "md:heading-3"), ("Heading 4", "md:heading-4"), ("Heading 5", "md:heading-5"), ("Heading 6", "md:heading-6")];

/// A document read in: its text, runs, paragraphs, header and footer,
/// and Wrap Lines.
type Imported = (String, Vec<Run>, Vec<doc::Para>, Option<doc::Page>, bool);

/// What a window (or a worker of the app's) asks of the app, through the
/// proxy, on its looper.
enum ToHub {
    Fonts(fonts::Event),
    /// A file to show in a window of its own (or its window forward).
    Open(PathBuf),
    /// A new, untitled Markdown document.
    New,
    /// A new, untitled Rich Text document (File ▸ New Rich Text).
    NewRich,
    /// A formatted document to read in as a new one, and what was read.
    /// The answer identifies the window the app expects (`Hub::import`).
    Import(PathBuf),
    /// A file read in on a worker: its path as given, the file its bytes
    /// were read from (its links followed, as that read found them), and
    /// what was read.
    Imported(PathBuf, Option<PathBuf>, Box<Result<Imported, String>>, u64),
    /// A Rich Text file opened, read as itself: one StyledEdit wrote and
    /// nothing changed since (its mark stands), or an old document at a
    /// Rich Text name. It is shown in a window of its own, as read, with
    /// its stamp from before the read.
    ReadAsItself(PathBuf, Stamp, std::io::Result<Box<doc::Loaded>>, u64),
    /// A window's document is this file now (saved under another name).
    Showing(u64, Option<PathBuf>),
    /// A window couldn't read its file: it goes, and this is said.
    Failed(u64, String),
    Closed(u64),
    /// A panel chose a name after its document closed.
    ClosedPanelRefusal(String, olo_kit::ExpectedWindow),
    /// Open documents' files changed on disk (another program wrote one).
    OnDisk(Vec<PathBuf>),
    /// Something every window shows changed (spelling on or off, a word
    /// learnt): each says what it shows again (`true`: checks its
    /// spelling again).
    Again(bool),
    /// Quit: every document of the app in one act (Save All).
    Quit,
    /// Log Out, Restart or Shut Down asks, or its act stopped.
    Session(olo_kit::SessionEndEvent),
    /// Window `.0` changed after the app agreed to end the session.
    Withdrew(u64),
    /// Window `.2`'s answer to its watch of act `.0`, round `.1`: still
    /// where its count found it.
    Watching(u64, u64, u64, bool),
    /// Deskbar's Close All for these windows, as one act.
    CloseAll(Vec<olo_kit::WindowId>),
    /// A file operation's alert that should outlive this Quit.
    KeepFileAlert(u64, olo_kit::WindowId),
    /// A window's answer to a count of act `.0`, round `.1`: window `.2`.
    Counted(u64, u64, u64, Box<save_all::Count>),
    /// What window `.2`'s own question, asked for act `.0`, came to.
    One(u64, u64, u64, save_all::OneWord),
    /// Window `.2` stayed open when act `.0` asked it to close.
    Kept(u64, u64, u64),
    /// The rows of act `.0` and its question, ready to open.
    Plans(u64, u64, std::collections::BTreeMap<u64, save_all::RowPlan>, Box<olo_kit::widgets::WordedSaveAll>),
    /// What act `.0`'s question tells the app.
    SaveAll(u64, u64, olo_kit::widgets::SaveAllEvent),
    /// A new file a row of act `.0` wrote, and what it is.
    RowFile(u64, u64, PathBuf, olo_kit::files::Identity),
    /// The folder chosen for new documents in Preferences (or the
    /// language) changed: the folder is read again.
    FolderChosen(Option<PathBuf>),
    FolderRead(Box<save_all::FolderRead>),
    /// The folder's untitled numbers were read in another language than
    /// the one chosen now: read again.
    FolderAgain,
    /// A notice of saved files was clicked or went.
    Note(olo_kit::notify::NoteEvent),
    /// A notice was shown with the receipt it reveals.
    Noted(olo_kit::notify::NoteId, String),
    /// Something a test does on the app's looper, with the hub.
    #[cfg(test)]
    Test(Box<dyn FnOnce(&mut Hub) + Send>),
}

/// What a document's window is told: by its workers, its panels and the
/// app.
enum DocMsg {
    /// The file `.0` as read, with its stamp from before the read (`.1`).
    Loaded(PathBuf, Stamp, std::io::Result<Box<doc::Loaded>>),
    /// Saved the document as it was at generation `.0` to `.1`, or not.
    Saved(u64, PathBuf, Box<saving::Outcome>),
    /// What each format keeps of document `.0` (`DocView::documents`).
    Keeps(u64, Box<keeps::Keeps>),
    /// The Save panel went to another folder (kept in its state): its
    /// notes for that one.
    PanelFolder,
    OnDisk(Vec<PathBuf>),
    /// Whether the styles `.0` stores can be read (true: they can't; an
    /// error: the file is there and couldn't be looked at), for a window
    /// restored over it with unsaved changes.
    Styles(PathBuf, Stamp, std::io::Result<doc::Seen>),
    /// A check of the file on a worker, numbered by `DocView::stamps`.
    Stamped(PathBuf, u64, StampFor, std::io::Result<Stamp>),
    /// A picture for this document, its size if readable, any text that
    /// came with a paste, and the image if its worker already decoded it.
    Picture(u64, PathBuf, Option<pictures::ImageSize>, Option<String>, Option<Arc<olo_kit::RenderImage>>),
    PicturePasteFailed(u64, std::io::Error),
    /// One of its pictures decoded: drawn from now on.
    PictureLoaded(pictures::Loaded),
    /// A copy written in another format, with its upgrade guard.
    Exported(PathBuf, Result<(), String>, Arc<AtomicBool>),
    /// The document sent to a printer (its title).
    Printed(String, Result<(), String>),
    /// The panel with this id answered. Its answer waits in the panel's
    /// box (`AnswerBox`).
    Answered(u64),
    /// Counted for act `act` (`save_all`): it answers when it is idle.
    Count {
        act: u64,
        round: u64,
    },
    /// The act's one unsaved document: its own question, in the act's
    /// words.
    AskOne {
        act: u64,
        round: u64,
        leaving: olo_kit::widgets::Leaving,
    },
    /// Its own question or Save panel put away, as cancelled (E12).
    PutAway,
    /// Its question for the act brought forward.
    Forward,
    /// The app is about to agree to end the session with the window at
    /// this revision, for act `.0`'s round `.1` (None: no longer): the
    /// window says whether it still is, and a change after it withdraws
    /// that.
    Watch(Option<(u64, u64, save_all::Token)>),
    /// A row of the act's question to save now.
    SaveRow {
        act: u64,
        round: u64,
        report: olo_kit::widgets::Report,
        plan: Box<save_all::RowPlan>,
    },
    /// A row's write ended.
    RowDone {
        act: u64,
        round: u64,
        generation: u64,
        path: PathBuf,
        new: bool,
        end: save_all::RowEnd,
        report: Box<olo_kit::widgets::Report>,
    },
    /// Closed for the act, at `token`, if nothing changed.
    CloseIf(CloseIf),
    /// The act is over: an alert that waited for it shows.
    ActOver {
        front: bool,
    },
    /// Closed, nothing asked (its file couldn't be read).
    Close,
    /// Something every window shows changed (`ToHub::Again`).
    Again(bool),
}

/// What to do once the document is saved (or its changes discarded).
#[derive(Clone, Copy, Debug, PartialEq)]
enum After {
    Nothing,
    Close,
    Revert,
    /// Its slides given in Viewer, from the one the caret is on.
    Present,
    /// A row of act `.0`, round `.1`, of Save All: nothing follows it
    /// here, and no close takes its place (the act closes the window).
    Row(u64, u64),
}

#[derive(Clone, Debug, PartialEq)]
struct CloseIf {
    act: u64,
    round: u64,
    token: save_all::Token,
    discard: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct ExportFollow {
    after: After,
    /// A confirmed discard or Revert applies to this revision.
    confirmed: Option<save_all::Token>,
    /// Save chosen in a question that was already open.
    save: Option<save_all::Token>,
    /// A Quit or Close All that counted the window before the export began.
    close: Option<CloseIf>,
}

/// What a window is doing with its file. It reads or writes one file at
/// a time, so no answer can arrive for a document the window no longer
/// holds, and no older writer can finish after a newer one. Requests
/// made while it is busy go through `save`, `load` and `leave`. A
/// confirmed action that follows a writer waits for its answer.
#[derive(Clone, Debug, PartialEq)]
enum Work {
    Idle,
    /// Reading the file at this path (`load`; `loaded` takes its answer).
    Reading(PathBuf),
    /// Writing the document as it was at `generation` to `to`, and what
    /// follows once it is written (`save`; `saved` takes its answer).
    Writing {
        to: PathBuf,
        generation: u64,
        revision: doc::Revision,
        after: After,
    },
    /// Writing a copy, with any save, close or revert waiting for it.
    Exporting {
        to: PathBuf,
        follow: ExportFollow,
    },
    /// Its file couldn't be opened, and the app is about to close the
    /// window (`cant_open`). Nothing is read or written any more.
    Closing,
}

/// Words in the selection (if any) and in the whole document.
type Words = (Option<usize>, usize);

/// How a document is shown and edited (Ben, 2026-11-05: "when opening a
/// markdown file StyledEdit should natively support the Markdown … and
/// in source mode it should be like a code editor").
// (One to a document: nothing is saved by boxing its parts.)
#[allow(clippy::large_enum_variant)]
enum Mode {
    /// A styled document: its styles its own, kept beside the file.
    Styled,
    /// Source code: the file's own text in the monospaced face, coloured
    /// by its language, with line numbers; `indent` is what Tab types.
    Code { code: Code, indent: String },
    /// Markdown: the file's own text as it looks, or as its source.
    Markdown(markdown::Look),
}

impl Mode {
    /// How a file opens: Markdown by its name, code by its name or `#!`
    /// line, otherwise (and whenever it has styles of its own) styled.
    fn for_file(path: &Path, text: &str, styled: bool) -> Mode {
        if styled {
            return Mode::Styled;
        }
        if markdown::is_markdown(path) {
            return Mode::Markdown(markdown::Look::new(false));
        }
        match code::detect(path, text.lines().next().unwrap_or("")) {
            Some(lang) => Mode::code(lang, text),
            None => Mode::Styled,
        }
    }

    fn code(lang: &'static code::Language, text: &str) -> Mode {
        Mode::Code { code: Code::new(lang, markdown::CODE), indent: indent_unit(text) }
    }

    fn is_styled(&self) -> bool {
        matches!(self, Mode::Styled)
    }

    /// Shown as code: source code, or Markdown as its source.
    fn is_source(&self) -> bool {
        match self {
            Mode::Styled => false,
            Mode::Code { .. } => true,
            Mode::Markdown(l) => l.source,
        }
    }

    /// What it's saved as across a reload ([`Mode::named`]).
    fn id(&self) -> String {
        match self {
            Mode::Styled => "styled".into(),
            Mode::Markdown(l) => if l.source { "markdown-source" } else { "markdown" }.into(),
            Mode::Code { code, .. } => code.language().id.into(),
        }
    }

    /// The mode saved as `id`, for `text`.
    fn named(id: &str, text: &str) -> Option<Mode> {
        Some(match id {
            "styled" => Mode::Styled,
            "markdown" => Mode::Markdown(markdown::Look::new(false)),
            "markdown-source" => Mode::Markdown(markdown::Look::new(true)),
            id => Mode::code(code::by_name(id)?, text),
        })
    }

    /// What the status line says it is.
    fn name(&self) -> Option<&'static str> {
        match self {
            Mode::Styled => None,
            Mode::Code { code, .. } => Some(code.language().name),
            Mode::Markdown(l) => Some(if l.source { olo_kit::words::tr("Markdown Source") } else { olo_kit::words::tr("Markdown") }),
        }
    }
}

/// What Tab types in source code: a tab if its lines are indented with
/// them, else as many spaces as its indents step by (two or four).
fn indent_unit(text: &str) -> String {
    let (mut tabs, mut spaces, mut twos) = (0, 0, 0);
    for line in text.lines().take(2000) {
        if line.starts_with('\t') {
            tabs += 1;
        } else if line.starts_with(' ') {
            spaces += 1;
            let n = line.len() - line.trim_start_matches(' ').len();
            if n % 4 == 2 {
                twos += 1;
            }
        }
    }
    if tabs > spaces {
        "\t".into()
    } else if spaces > 0 && twos * 5 > spaces {
        "  ".into()
    } else {
        "    ".into()
    }
}

/// A picture's file from what a Markdown document names (`![](file)`):
/// from its folder when relative, `%20` and the like decoded. None: on
/// the web (not fetched).
fn markdown_picture(src: &str, folder: Option<&Path>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    if src.contains("://") && !src.starts_with("file://") {
        return None;
    }
    let src = src.strip_prefix("file://").unwrap_or(src);
    let mut bytes = Vec::with_capacity(src.len());
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = src.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            bytes.push(v);
            i += 3;
            continue;
        }
        bytes.push(b[i]);
        i += 1;
    }
    let p = PathBuf::from(OsString::from_vec(bytes));
    Some(match folder {
        Some(f) if p.is_relative() => f.join(p),
        _ => p,
    })
}

/// A document's window.
struct DocView {
    id: u64,
    shared: Arc<Shared>,
    /// A save is under way (an upgrade waits: `Shared::saving`).
    saving_said: Arc<AtomicBool>,
    /// None until first saved.
    path: Option<PathBuf>,
    /// A new document's number (“Untitled 3”), and its name as it was
    /// when the window opened, in the language then: kept if the
    /// language changes.
    untitled: usize,
    untitled_name: String,
    /// The words that name was made of: its file's name, and the numbers
    /// its folder is checked for, are in that language too.
    untitled_words: olo_kit::save_folder::UntitledWords,
    /// Save and Save All can replace the file this window read or last
    /// wrote at this entry. Checking its styles never sets this.
    known: Option<(olo_kit::files::Identity, PathBuf)>,
    /// An act's count, answered once the window is idle.
    pending_count: Option<(u64, u64)>,
    /// Where the window was when the app agreed to end the session.
    session_watch: Option<save_all::Token>,
    /// Its own question about its changes, while it is up.
    question: Option<olo_kit::LocalWindow<olo_kit::widgets::Alert>>,
    /// Questions asked so far: an answer to one asked before the last,
    /// or put away, changes nothing.
    asked: u64,
    /// The act this window's Save serves (its one-document question),
    /// told once how it ended.
    act_turn: Option<(u64, u64)>,
    /// The alert about a header and footer a save couldn't keep, still
    /// owed: a Save All row's, shown once the act is over (E5), or one
    /// that couldn't be opened. Said before the window closes, and kept
    /// over a reload until it is up.
    page_alert: Option<save_all::PageAlert>,
    /// The alert owed (`page_alert`) came back with a reload: said once
    /// the file is read, as the act it waited for has gone.
    say_page_when_read: bool,
    /// The window's alerts about its header and footer and about a read
    /// of its file that failed come one at a time (`next_alert`): which
    /// is up, and which wait. The alert about the header and footer
    /// waits for a read under way, as its error comes first.
    read_error_up: bool,
    page_alert_up: bool,
    read_error_waits: Option<String>,
    page_alert_waits: bool,
    /// A Rich Text document: made by File ▸ New Rich Text, read in from
    /// a Word, OpenDocument or Rich Text file, or saved as Rich Text. Its
    /// Save proposes a .rtf, and Document ▸ Language calls it Rich Text
    /// even while it holds only words.
    rich: bool,
    /// The file an untitled copy was read in from (File ▸ Import, or a
    /// Word, OpenDocument or Rich Text file opened). Its Save panel starts
    /// in that file's folder with its name. Never `path`: Save never
    /// writes over the file a copy came from without asking.
    copied_from: Option<PathBuf>,
    /// The file the copy was read from, its links followed: never a name
    /// Save All gives a row, though the copy never writes it.
    copied_entry: Option<PathBuf>,
    /// The folder of the file this window read, its links followed: its
    /// pictures' paths are taken from there (a link to a document in
    /// another folder). None: `path`'s own folder.
    real_folder: Option<PathBuf>,
    /// The alert that a Save couldn't keep the header and footer was
    /// shown: once in a window.
    page_not_kept_said: bool,
    /// The header and footer are in this window only: the last save
    /// couldn't keep them beside the file. A window restored after an
    /// upgrade takes them back when its file has none of its own.
    page_only_here: bool,
    /// The header and footer a window takes back when its file, read
    /// again, has none (`page_only_here`): a restored window's, or its
    /// own through a read of a file another program changed.
    page_to_restore: Option<doc::Page>,
    /// The file this window read or last wrote, as it was then (its
    /// device, inode, size and time of last writing): a save that checks
    /// replaces only that file. None: not known (never read or written
    /// here, or restored from a build that kept none), which is never
    /// the file at the name.
    identity: Option<olo_kit::files::Identity>,
    /// The file this window read as its own has a Rich Text name, and
    /// no mark that stands (`doc::Loaded::marked`): another program's
    /// file, Rich Text or not, or StyledEdit's changed since it wrote it.
    /// Save asks before it replaces it (case 4c), till this window takes
    /// a file it wrote as its own (`wrote_own_file`).
    unmarked: bool,
    /// The window's own file as it read or last wrote it, its links
    /// followed: the one a save keeps beside the new file when it can't
    /// hold the document (road c), whatever the name shown leads to now.
    /// None: not known (restored from a build that kept none), and the
    /// name shown is followed when it is looked at.
    own_entry: Option<PathBuf>,
    /// The file as read holds styles in the old attributes beside it (an
    /// old document, part 4a): Save keeps it beside the new file,
    /// whatever styles the document has now. None: not known (a window
    /// restored from a build that kept none, until its file is looked at,
    /// or one whose file couldn't be), which counts as old for a window
    /// with a file (`DocView::old`).
    legacy: Option<bool>,
    /// A save through the Save panel, from its first panel to its answer.
    saving: Option<Saving>,
    /// Saves begun, counted: a Revert to Saved confirmed before one
    /// began is dropped (`RevertAsked`).
    saves: u64,
    /// What each format keeps of the document, for the Save panel's note:
    /// the last answer, and the revision a worker is working one out for.
    keeps: Option<Arc<keeps::Keeps>>,
    keeps_asked: Option<u64>,
    /// The revision whose notes the Save panel was last sent.
    noted: Option<u64>,
    /// How many documents the window has held (`reset`): a worker's
    /// answer about one it no longer holds is dropped.
    documents: u64,
    /// A first open or a reload from disk starts with an empty placeholder.
    /// A failed reread must keep the document the window already shows.
    has_document: bool,
    /// The calls a test's save makes in place of the system's.
    #[cfg(test)]
    calls: Option<Box<dyn entry::Calls + Send>>,
    doc: Doc,
    /// Shows and edits `doc` (a paragraph at a time: documents of any
    /// length stay quick).
    editor: Editor,
    ruler_view: Child<Ruler>,
    /// What the window is doing with its file: one thing at a time.
    work: Work,
    /// The next worker waits here for the tests before it touches the
    /// file (`tests::hold_next`).
    #[cfg(test)]
    held: Option<std::sync::mpsc::Receiver<()>>,
    /// The next stamp worker tells the tests here once it has taken its
    /// stamp, and before it waits for them (`tests::stamp_taken`).
    #[cfg(test)]
    stamp_taken: Option<std::sync::mpsc::Sender<()>>,
    /// Hold the next reader's reply after the file has been read.
    #[cfg(test)]
    read_reply: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    /// Told the next time a writer's answer has been taken
    /// (`tests::saved_next`).
    #[cfg(test)]
    saved_tell: Option<std::sync::mpsc::Sender<()>>,
    /// Asking about unsaved changes (one alert at a time).
    asking: bool,
    latin1: bool,
    utf8_bom: bool,
    read_only: bool,
    /// The file's stored styles couldn't be read: it shows as plain text
    /// and read-only, so no Save here writes over what is left of them.
    /// Save As is the one way to write the file again.
    styles_unreadable: bool,
    /// A window restored with unsaved changes is looking at its file's
    /// styles (`DocMsg::Styles`). Such a window isn't read from its
    /// file, so nothing else would tell it the file is one it must not
    /// write: until it knows, its Save asks where, as for a read-only
    /// file.
    checking_styles: bool,
    /// The look at a restored window's file failed (`styles_looked_at`):
    /// nothing says what it holds, so a save never replaces it, until the
    /// window reads or writes it.
    look_failed: bool,
    /// Its file couldn't be read again (`cant_read`), and the window
    /// stayed: it knows no file at that name, so its Save asks in the
    /// Save panel and a look takes no file for its own, until it reads
    /// the file or a save of its own writes one. Kept over a reload.
    unread: bool,
    /// The file needs a fresh stamp. Remember whether this window had
    /// edits when it heard about the change, even if Undo runs first.
    change_waits: Option<FileChange>,
    /// The latest stamp wanted for that look (moved on by a save or a
    /// read too, which make any stamp out no longer count), and the one a
    /// worker is out with: one at a time (`DocMsg::Stamped`).
    stamps: u64,
    stamping: Option<u64>,
    /// Selection, view and whether the snapshot counted the UTF-8 signature.
    restore: Option<(Range<usize>, (usize, f32), bool)>,
    /// The file as it was when what the window shows was read, or as
    /// our own save left it: another stamp is another program's change.
    on_disk: Stamp,
    /// Tests waiting for this window's workers (`tell_rest`).
    #[cfg(test)]
    at_rest: Vec<std::sync::mpsc::Sender<()>>,
    /// The misspelled word right-clicked. Forgotten when the text
    /// changes: its place is no longer the word's.
    spell: Option<Misspelled>,
    /// Words counted for the status line, and for which text and
    /// selection.
    words: Option<((u64, Range<usize>), Words)>,
    /// The ruler shows (Document ▸ Show Ruler).
    ruler: bool,
    /// The text is set on pages (Document ▸ Page View).
    page_view: bool,
    /// The tool bars show (Document ▸ Show Toolbars).
    tool_bars: bool,
    pictures: RefCell<pictures::Pictures>,
    /// The file panels and the Print panel it has open. They close with
    /// the window (`window_closing`).
    panels: Vec<Panel>,
    /// The id of the panel opened last.
    last_panel: u64,
    /// Its Find and Replace windows, and its Header & Footer one.
    finds: [Option<LocalWindow<FindView>>; 2],
    margins: Option<LocalWindow<MarginsView>>,
    /// A picture to put in once its paste worker has stored it.
    pasted: Option<PicturePaste>,
    /// Styled, source code or Markdown.
    mode: Mode,
    /// The link right-clicked in a Markdown document (Open Link).
    link: Option<String>,
    /// Source shows line numbers (Document ▸ Line Numbers).
    line_numbers: bool,
    /// Where a marker held on the ruler goes (a line down the text).
    guide: Option<f32>,
}

struct PicturePaste {
    offered: Option<ClipboardEntry>,
    file: Option<olo_kit::clipboard::CopiedPicture>,
    text: Option<String>,
}

/// The document as the editor sees it: its text, styles in the fonts
/// they use, and edits that keep both (and undo) in step.
struct Styled<'a> {
    doc: &'a mut Doc,
    /// Its pictures, and the folder their relative paths are from (the
    /// document's).
    pictures: &'a RefCell<pictures::Pictures>,
    folder: Option<&'a Path>,
    pasted: &'a mut Option<PicturePaste>,
    editable: bool,
    mode: &'a mut Mode,
    palette: &'a olo_theme::Palette,
    /// The text's width, for a Markdown picture's.
    width: f32,
}

fn picture_bytes(entry: &ClipboardEntry) -> Option<&[u8]> {
    match entry {
        ClipboardEntry::Image(img) => Some(&img.bytes),
        ClipboardEntry::Data(d) if d.mime.starts_with("image/") => Some(&d.bytes),
        _ => None,
    }
}

impl Styled<'_> {
    /// Source code's syntax (a Markdown document's lines) told of the
    /// text's changes.
    fn sync(&mut self) {
        sync_mode(self.mode, self.doc);
    }

    /// The file Markdown picture `src` is in: one beside the document, or
    /// one on the web, fetched there.
    fn picture_path(pictures: &RefCell<pictures::Pictures>, folder: Option<&Path>, src: &str) -> Option<PathBuf> {
        if src.starts_with("https://") || src.starts_with("http://") {
            return Some(pictures.borrow_mut().web(src));
        }
        markdown_picture(src, folder)
    }

    /// A Markdown picture's size, if it's loaded (fit to the text).
    fn picture_size(pictures: &RefCell<pictures::Pictures>, folder: Option<&Path>, width: f32, src: &str) -> Option<(f32, f32)> {
        let path = Styled::picture_path(pictures, folder, src)?;
        let (_, size) = pictures.borrow_mut().image_sized(&path)?;
        Some(pictures::fit(size, width.max(40.0), 600.0))
    }
}

impl editor::Document for Styled<'_> {
    fn text(&self) -> &str {
        self.doc.text()
    }

    fn spans(&mut self, range: Range<usize>, out: &mut Vec<editor::Span>) {
        self.sync();
        let (pictures, folder, width) = (self.pictures, self.folder, self.width);
        match &mut *self.mode {
            Mode::Styled => self.doc.spans(range, &mut fonts::font, out),
            Mode::Code { code, .. } => code.spans(self.doc.text(), range, self.palette, out),
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                look.spans(self.doc.text(), range, self.palette, &mut |src| Styled::picture_size(pictures, folder, width, src), out);
            }
        }
    }

    fn link_at(&mut self, at: usize) -> Option<String> {
        match &mut *self.mode {
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                look.link_at(at)
            }
            _ => None,
        }
    }

    fn paragraph(&mut self, range: Range<usize>) -> editor::Paragraph {
        self.sync();
        let (pictures, folder, width) = (self.pictures, self.folder, self.width);
        match &mut *self.mode {
            Mode::Styled => {}
            Mode::Code { .. } => return editor::Paragraph::default(),
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                return look.paragraph(range, self.palette, &mut |src| {
                    let size = Styled::picture_size(pictures, folder, width, src)?;
                    let path = Styled::picture_path(pictures, folder, src)?;
                    let image = pictures.borrow_mut().image(&path);
                    Some(editor::Picture { image, size })
                });
            }
        }
        let mut f = self.doc.format(self.doc.para_index(range.start), self.doc.align);
        for (at, pic) in self.doc.pictures_in(range) {
            let image = self.pictures.borrow_mut().image(&pic.resolve(self.folder));
            f.pictures.push((at, editor::Picture { image, size: (pic.width, pic.height) }));
        }
        f
    }

    fn replace(&mut self, range: Range<usize>, text: &str, selection: Range<usize>) {
        self.doc.edit(range, text, selection);
        // (A paste's name taken: none left for what's typed next.)
        self.doc.name_next(None);
        self.sync();
    }

    fn copied(&mut self, range: Range<usize>) {
        self.doc.copied(range);
    }

    fn set_columns(&mut self, range: Range<usize>, columns: Vec<f32>) {
        table::set_columns(self.doc, self.doc.para_index(range.start), columns, range.start..range.start);
    }

    fn move_text(&mut self, from: Range<usize>, to: usize, selection: Range<usize>) -> Range<usize> {
        let r = self.doc.move_text(from, to, selection);
        self.sync();
        r
    }

    /// Markdown's Return goes on with the list or quotation it's in;
    /// source code's keeps the line's indent, and its Tab types the
    /// file's own indent (⇧Tab takes one away).
    fn types(&mut self, key: EditKey, sel: Range<usize>) -> Option<(Range<usize>, String, usize)> {
        if !self.editable {
            return None;
        }
        let text = self.doc.text();
        match (&mut *self.mode, key) {
            (Mode::Markdown(look), EditKey::Enter) => {
                look.sync(text, self.doc.generation);
                look.newline(text, sel)
            }
            (Mode::Code { .. }, EditKey::Enter) => {
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let indent: String = text[start..sel.start].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                let typed = format!("\n{indent}");
                let n = typed.len();
                (!indent.is_empty()).then_some((sel, typed, n))
            }
            // Lines selected: each indented, or outdented, by one.
            (Mode::Code { indent, .. }, EditKey::Tab | EditKey::BackTab) if !sel.is_empty() => {
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let end = sel.end - usize::from(sel.end > sel.start && text[..sel.end].ends_with('\n'));
                let end = text[end..].find('\n').map_or(text.len(), |i| end + i);
                let unit = indent.clone();
                let lines: Vec<String> = text[start..end]
                    .split('\n')
                    .map(|l| {
                        if key == EditKey::Tab {
                            if l.is_empty() { String::new() } else { format!("{unit}{l}") }
                        } else {
                            let take = if l.starts_with('\t') { 1 } else { (l.len() - l.trim_start_matches(' ').len()).min(unit.len().max(1)) };
                            l[take..].to_owned()
                        }
                    })
                    .collect();
                let made = lines.join("\n");
                let n = made.len();
                Some((start..end, made, n))
            }
            (Mode::Code { indent, .. }, EditKey::Tab) if sel.is_empty() && indent.as_str() != "\t" => {
                // To the next indent stop.
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let col = text[start..sel.start].chars().count();
                let n = indent.len() - col % indent.len();
                Some((sel, " ".repeat(n), n))
            }
            (Mode::Code { indent, .. }, EditKey::BackTab) if sel.is_empty() => {
                let start = text[..sel.start].rfind('\n').map_or(0, |i| i + 1);
                let line = &text[start..sel.start];
                let take = if line.starts_with('\t') { 1 } else { line.len() - line.trim_start_matches(' ').len().min(line.len()) };
                let take = take.min(if indent.as_str() == "\t" { 1 } else { indent.len() });
                (take > 0).then(|| {
                    let rest = line[take..].to_owned();
                    let n = rest.len();
                    (start..sel.start, rest, n)
                })
            }
            _ => None,
        }
    }

    fn takes_pictures(&self) -> bool {
        self.editable && self.mode.is_styled()
    }

    fn paste(&mut self, item: &ClipboardItem, selection: Range<usize>) -> Option<String> {
        self.paste_owned(item.clone(), selection)
    }

    fn paste_owned(&mut self, item: ClipboardItem, _: Range<usize>) -> Option<String> {
        let text = item.text();
        if self.mode.is_styled() {
            let file = olo_kit::clipboard::CopiedPicture::from_item(&item);
            let offered = item.into_entries().find(|entry| picture_bytes(entry).and_then(pictures::kind).is_some());
            if offered.is_some() || file.is_some() {
                *self.pasted = Some(PicturePaste { offered, file, text });
                return None;
            }
        }
        // The editor inserts nonempty text next. While the clipboard was
        // still reading, another keystroke could have taken this name.
        if text.as_deref().is_some_and(|s| !s.is_empty()) {
            self.doc.name_next(Some("Paste"));
        }
        text
    }

    /// Keys a list item takes before the editor: Return in an empty one
    /// ends the list (or steps out a level), Tab and ⇧Tab indent it more
    /// or less, Backspace at its start takes its marker away.
    fn key(&mut self, key: EditKey, sel: Range<usize>) -> bool {
        if !self.editable || !self.mode.is_styled() {
            return false;
        }
        let i = self.doc.para_index(sel.start);
        let para = self.doc.paras()[i].clone();
        if para.list == doc::List::None {
            return false;
        }
        let range = self.doc.para_range(i);
        let empty = sel.is_empty() && range.is_empty();
        let at_start = sel.is_empty() && sel.start == range.start;
        match key {
            EditKey::Enter if empty => {
                let out = para.level == 0;
                self.doc.set_paras(sel.clone(), sel, |p| if out { p.list = doc::List::None } else { p.level -= 1 });
            }
            EditKey::Tab => self.doc.set_paras(sel.clone(), sel, |p| p.level = (p.level + 1).min(doc::MAX_LEVEL)),
            EditKey::BackTab => self.doc.set_paras(sel.clone(), sel, |p| p.level = p.level.saturating_sub(1)),
            EditKey::Backspace if at_start && !empty => self.doc.set_paras(sel.clone(), sel, |p| p.list = doc::List::None),
            _ => return false,
        }
        true
    }
}

impl EditorHost for DocView {
    fn editor(&mut self, _: usize, cx: &mut Cx<Self>, f: &mut dyn FnMut(&mut Editor, &mut dyn editor::Document, &mut Cx<Self>)) {
        let editable = self.editable();
        let folder = self.real_folder.as_deref().or_else(|| self.path.as_deref().and_then(Path::parent));
        let palette = theme::palette();
        let width = self.editor.text_span().map_or(400.0, |s| s.1);
        let mut styled = Styled { doc: &mut self.doc, pictures: &self.pictures, folder, pasted: &mut self.pasted, editable, mode: &mut self.mode, palette: &palette, width };
        f(&mut self.editor, &mut styled, cx);
        styled.sync();
    }

    fn editor_shown(&self, _: usize) -> Option<(&Editor, &str)> {
        Some((&self.editor, self.doc.text()))
    }

    fn text_moved(&mut self, _: usize, (origin, width): (f32, f32), cx: &mut Cx<Self>) {
        self.ruler_view.update(cx, |r, cx| {
            r.follow(origin, width);
            cx.invalidate();
        });
    }

    fn edited(&mut self, _: usize, cx: &mut Cx<Self>) {
        // (Typed over: the misspelled word's place is no longer its.)
        self.spell = None;
        // A picture pasted: kept as a file (on a worker), then put in.
        if let Some(PicturePaste { offered, file, text }) = self.pasted.take() {
            let to = cx.messenger();
            let document = self.documents;
            let pasted = self.pictures.borrow().pasted();
            std::thread::spawn(move || {
                // Try the file only when its offered picture can't be read.
                // A storage error leaves the selection intact.
                let fallback = file.into_iter().filter_map(|file| file.read()).filter(|item| picture_bytes(item).and_then(pictures::kind).is_some());
                for entry in offered.into_iter().chain(fallback) {
                    let Some(data) = picture_bytes(&entry) else { continue };
                    match pasted.hold(data) {
                        Ok((path, Some((image, size)))) => {
                            to.send(DocMsg::Picture(document, path, Some(size), None, Some(image)));
                            return;
                        }
                        Ok((_, None)) => {}
                        Err(e) => {
                            to.send(DocMsg::PicturePasteFailed(document, e));
                            return;
                        }
                    }
                }
                to.send(DocMsg::Picture(document, PathBuf::new(), None, Some(text.unwrap_or_default()), None));
            });
        }
        cx.invalidate();
    }

    fn open_link(&mut self, _: usize, link: String, _: &mut Cx<Self>) {
        self.open(link);
    }

    fn context_menu(&mut self, _: usize, at: Point<Pixels>, cx: &mut Cx<Self>) {
        let editable = self.editable();
        let spelling = self.shared.common().spelling;
        // On a misspelled word (the editor has put the caret in it): what
        // it might be, first.
        self.spell = None;
        if spelling
            && editable
            && let Some(checker) = olo_kit::spell::checker(&cx.invalidator())
            && let Some(r) = olo_kit::spell::word_at(self.doc.text(), self.editor.caret())
            && !checker.check(&self.doc.text()[r.clone()])
        {
            let word = self.doc.text()[r.clone()].to_owned();
            let guesses = checker.suggest(&word);
            self.spell = Some(Misspelled { at: r, word, guesses });
        }
        let selected = !self.bytes().is_empty();
        let mut menu = Menu::new("Edit");
        // On a link in a Markdown document: where it goes, first.
        self.link = match &mut self.mode {
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                look.link_at(self.editor.caret())
            }
            _ => None,
        };
        if self.link.is_some() {
            menu = menu.item("Open Link", "open-link").separator();
        }
        if let Some(Misspelled { guesses, .. }) = &self.spell {
            for (k, g) in guesses.iter().enumerate() {
                menu = menu.item(g.clone(), format!("spell:{k}"));
            }
            if guesses.is_empty() {
                menu = menu.item("No Guesses Found", "spell:none").enabled(false);
            }
            menu = menu.separator().item("Ignore Spelling", "spell:ignore").item("Learn Spelling", "spell:learn").separator();
        }
        // The Edit menu's own commands, so styles go along.
        let menu = menu
            .item("Cut", "cut")
            .enabled(selected)
            .keys("⌘X")
            .item("Copy", "copy")
            .enabled(selected)
            .keys("⌘C")
            .item("Paste", "paste")
            .keys("⌘V")
            .separator()
            .item("Select All", "select-all")
            .keys("⌘A");
        let menu = as_runs(menu, self);
        let me = cx.view_ref();
        olo_kit::menu::context_menu(cx, menu, at, move |cmd, cx| {
            let cmd = cmd.to_owned();
            me.update(cx, move |d, cx| d.run(&cmd, cx));
        });
    }
}

impl DocView {
    /// Opens link `to` (Open Link, or the command key and a click): a
    /// file from the document's folder, a URL by what opens it, on a
    /// worker (it may start an app). Not a link within the document
    /// (`#heading`).
    fn open(&self, to: String) {
        if to.starts_with('#') {
            return;
        }
        let target = match olo_xdg::open::Target::parse(&to) {
            olo_xdg::open::Target::Path(p) if p.is_relative() => olo_xdg::open::Target::Path(self.folder().map_or(p.clone(), |f| f.join(p))),
            t => t,
        };
        std::thread::spawn(move || {
            if let Err(e) = olo_xdg::open::open(&target) {
                tracing::warn!("opening {to}: {e}");
            }
        });
    }

    fn new(id: u64, shared: Arc<Shared>, path: Option<PathBuf>, untitled: usize, cx: &mut Cx<Self>) -> DocView {
        let ruler_view = cx.new_view(|_| Ruler::new());
        cx.subscribe(&ruler_view, |d: &mut DocView, e: &RulerEvent, cx| d.ruled(e, cx));
        let untitled_words = olo_kit::save_folder::UntitledWords::now().1;
        let saving_said = Arc::new(AtomicBool::new(false));
        {
            let mut saving = shared.saving.lock().unwrap_or_else(|e| e.into_inner());
            saving.retain(|s| s.strong_count() > 0);
            saving.push(Arc::downgrade(&saving_said));
        }
        // Its pictures, decoded on workers, come to it.
        let mut pictures = pictures::Pictures::default();
        let to = cx.messenger();
        pictures.set_sender(move |loaded| {
            to.send(DocMsg::PictureLoaded(loaded));
        });
        let (ruler, tool_bars) = (shared.ruler.load(Ordering::Relaxed), shared.tool_bars.load(Ordering::Relaxed));
        DocView {
            id,
            shared,
            saving_said,
            has_document: path.is_none(),
            path,
            untitled,
            untitled_name: untitled_words.name(untitled),
            untitled_words,
            known: None,
            pending_count: None,
            session_watch: None,
            question: None,
            asked: 0,
            act_turn: None,
            page_alert: None,
            say_page_when_read: false,
            read_error_up: false,
            page_alert_up: false,
            read_error_waits: None,
            page_alert_waits: false,
            doc: Doc::new(String::new(), None),
            editor: Editor::new(),
            ruler_view,
            work: Work::Idle,
            #[cfg(test)]
            held: None,
            #[cfg(test)]
            stamp_taken: None,
            #[cfg(test)]
            read_reply: None,
            #[cfg(test)]
            saved_tell: None,
            asking: false,
            latin1: false,
            utf8_bom: false,
            read_only: false,
            rich: false,
            copied_from: None,
            copied_entry: None,
            real_folder: None,
            page_not_kept_said: false,
            page_only_here: false,
            page_to_restore: None,
            identity: None,
            unmarked: false,
            own_entry: None,
            legacy: Some(false),
            saving: None,
            saves: 0,
            keeps: None,
            keeps_asked: None,
            noted: None,
            documents: 0,
            #[cfg(test)]
            calls: None,
            styles_unreadable: false,
            checking_styles: false,
            look_failed: false,
            unread: false,
            change_waits: None,
            stamps: 0,
            stamping: None,
            restore: None,
            on_disk: Stamp::Missing,
            #[cfg(test)]
            at_rest: Vec::new(),
            spell: None,
            words: None,
            ruler,
            page_view: false,
            tool_bars,
            pictures: RefCell::new(pictures),
            panels: Vec::new(),
            last_panel: 0,
            finds: [None, None],
            margins: None,
            pasted: None,
            mode: Mode::Styled,
            link: None,
            line_numbers: true,
            guide: None,
        }
    }

    /// The ruler changed the caret's paragraph's indents and tabs: the
    /// selected paragraphs take them (one step to undo).
    fn ruled(&mut self, e: &RulerEvent, cx: &mut Cx<Self>) {
        if let RulerEvent::Changed(s) = e
            && !self.read_only
            && !self.loading()
        {
            let bytes = self.bytes();
            let r = self.doc.paras_in(bytes.clone());
            let whole = self.doc.para_range(r.start).start..self.doc.para_range(r.end - 1).end;
            self.doc.set_paras(bytes.clone(), bytes, |p| {
                if p.row.is_none() {
                    p.set_ruler(s);
                }
            });
            self.editor.restyled(whole);
        }
        cx.invalidate();
    }

    /// The words in the selection (if any) and in all of it, counted again
    /// when either changes; None for a document too long to count on the
    /// way (a millisecond's worth).
    fn word_count(&mut self) -> Option<Words> {
        const MOST: usize = 1 << 20;
        if self.doc.text().len() > MOST {
            return None;
        }
        let sel = self.bytes();
        let key = (self.doc.generation, sel.clone());
        if let Some((k, w)) = &self.words
            && *k == key
        {
            return Some(*w);
        }
        // (A picture isn't a word.)
        let count = |t: &str| t.split(|c: char| c.is_whitespace() || c == editor::PICTURE).filter(|w| !w.is_empty()).count();
        let text = self.doc.text();
        let w = ((!sel.is_empty()).then(|| count(&text[sel.clone()])), count(text));
        self.words = Some((key, w));
        Some(w)
    }

    fn title(&self) -> String {
        match &self.path {
            Some(p) => file_name(p),
            None => self.untitled_name.clone(),
        }
    }

    /// The window's title, as the document is now called.
    fn set_title(&self, cx: &mut Cx<Self>) {
        cx.set_window_title(self.title());
    }

    /// The selection (bytes of the text).
    fn bytes(&self) -> Range<usize> {
        self.editor.selection()
    }

    fn selected_text(&self) -> &str {
        &self.doc.text()[self.bytes()]
    }

    /// The document changed under the editor (undo, Replace): show it,
    /// selecting `select`.
    fn changed(&mut self, change: Change, select: Range<usize>) {
        self.spell = None;
        self.sync_code();
        self.editor.replaced(self.doc.text(), change.removed, change.inserted);
        self.editor.select(self.doc.text(), select);
    }

    fn restore_view(&mut self, doc: Doc, mut select: Range<usize>, mut view: (usize, f32), old_offsets: bool) {
        if old_offsets && self.utf8_bom {
            let bytes = doc::UTF8_BOM.len_utf8();
            select.start = select.start.saturating_sub(bytes);
            select.end = select.end.saturating_sub(bytes);
            view.0 = view.0.saturating_sub(bytes);
        }
        self.reset(doc, select);
        self.editor.set_view(self.doc.text(), view);
    }

    /// Source code's syntax told of the text's changes (undo, Replace).
    fn sync_code(&mut self) {
        sync_mode(&mut self.mode, &mut self.doc);
    }

    /// Shown as `mode` from now (the text the same, its place kept).
    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.doc.keep_edits(!self.mode.is_styled());
        if let Mode::Code { code, .. } = &mut self.mode {
            code.reset();
        }
        self.editor.relayout();
    }

    /// A new document (loaded, restored), selecting `select`.
    fn reset(&mut self, doc: Doc, select: Range<usize>) {
        self.doc = doc;
        self.has_document = true;
        // (What the formats kept of the one before is no answer for it.)
        self.documents += 1;
        self.keeps = None;
        self.keeps_asked = None;
        self.noted = None;
        // A Save panel waiting for that answer to open was for the one
        // before: it doesn't open. One that is open is told the document
        // changed (its notes are worked out again, and its question goes).
        if self.saving.as_ref().is_some_and(|s| s.opening) {
            self.saving = None;
        }
        if let Some(s) = &self.saving {
            lock(&s.state).keeps = None;
        }
        self.doc.keep_edits(!self.mode.is_styled());
        if let Mode::Code { code, .. } = &mut self.mode {
            code.reset();
        }
        // (Its generations start again: the count kept was the old one's.)
        self.words = None;
        self.spell = None;
        self.editor.reset(self.doc.text());
        self.editor.select(self.doc.text(), select);
    }

    /// Document ▸ Language: shown as styled text, Markdown, or source code
    /// in language `id`.
    fn choose_language(&mut self, id: &str) {
        let mode = match id {
            "styled" => Mode::Styled,
            "markdown" => Mode::Markdown(markdown::Look::new(false)),
            id => match code::by_name(id) {
                Some(lang) => Mode::code(lang, self.doc.text()),
                None => return,
            },
        };
        // (Styles would be lost: a styled document with its own stays,
        // and so does a Rich Text file, as the menu has it.)
        if !matches!(mode, Mode::Styled) && (self.is_rich_text_file() || self.mode.is_styled() && !self.doc.is_plain()) {
            return;
        }
        self.set_mode(mode);
    }

    /// Whether the styled window's file has a Rich Text name, or the name
    /// it is being saved under now has: it is saved as Rich Text, so it
    /// is shown as that and no other language. (Switched while the first
    /// save is written, the next would write its source over the file.)
    /// A Markdown or code window's name never holds it there: its text is
    /// never written under such a name (`text_name_refused`).
    fn is_rich_text_file(&self) -> bool {
        if !self.mode.is_styled() {
            return false;
        }
        let writing = match &self.work {
            Work::Writing { to, .. } => Some(to.as_path()),
            _ => None,
        };
        self.path.as_deref().into_iter().chain(writing).any(doc::is_rich_text)
    }

    /// A Markdown document's own commands: styles and paragraphs made with
    /// its marks. Whether `command` was one.
    fn markdown_command(&mut self, command: &str) -> bool {
        if !self.editable() {
            return false;
        }
        use markdown::Make;
        match command {
            "bold" => self.md_wrap("**"),
            "italic" => self.md_wrap("*"),
            "strikeout" => self.md_wrap("~~"),
            "md:code" => self.md_wrap("`"),
            "md:link" => {
                // [the selection](), the caret where the address goes.
                let sel = self.bytes();
                let typed = format!("[{}]()", &self.doc.text()[sel.clone()]);
                let at = sel.start + typed.len() - 1;
                let change = self.doc.replace(sel.clone(), &typed, sel);
                self.changed(change, at..at);
            }
            "md:body" => self.md_lines(Make::Body),
            "md:quote" => self.md_lines(Make::Quote),
            "list-bullet" => self.md_lines(Make::Bullets),
            "list-number" => self.md_lines(Make::Numbers),
            "md:tasks" => self.md_lines(Make::Tasks),
            c => match c.strip_prefix("md:heading-").and_then(|n| n.parse::<u8>().ok()) {
                Some(n) => self.md_lines(Make::Heading(n)),
                None => return false,
            },
        }
        true
    }

    /// The selection between `mark`s (`**` bold): taken away if it's
    /// already between them.
    fn md_wrap(&mut self, mark: &str) {
        let sel = self.bytes();
        let text = self.doc.text();
        let m = mark.len();
        let around = sel.start >= m && text.get(sel.start - m..sel.start) == Some(mark) && text.get(sel.end..sel.end + m) == Some(mark);
        if around {
            if let Some(change) = self.doc.replace_all(&[sel.start - m..sel.start, sel.end..sel.end + m], "", sel.clone()) {
                self.changed(change, sel.start - m..sel.end - m);
            }
        } else {
            let typed = format!("{mark}{}{mark}", &text[sel.clone()]);
            let change = self.doc.replace(sel.clone(), &typed, sel.clone());
            self.changed(change, sel.start + m..sel.end + m);
        }
    }

    /// The selection's lines made `make` (a heading, a list), as one step.
    fn md_lines(&mut self, make: markdown::Make) {
        let sel = self.bytes();
        let r = self.doc.paras_in(sel.clone());
        let whole = self.doc.para_range(r.start).start..self.doc.para_range(r.end - 1).end;
        let was = &self.doc.text()[whole.clone()];
        let made = markdown::make_lines(was, make);
        if made == was {
            return;
        }
        let change = self.doc.replace(whole.clone(), &made, sel.clone());
        let to = if sel.is_empty() { whole.start + made.len()..whole.start + made.len() } else { whole.start..whole.start + made.len() };
        self.changed(change, to);
    }

    /// The folder its relative paths (Markdown's pictures and links) are
    /// taken from: its file's, its links followed.
    fn folder(&self) -> Option<&Path> {
        self.real_folder.as_deref().or_else(|| self.path.as_deref().and_then(Path::parent))
    }

    /// The extension a file of the document's own kind takes: Markdown's,
    /// a code language's first (Plain Text's for a language with none),
    /// and for a styled document Rich Text's, or Plain Text's while it
    /// holds only words and isn't Rich Text.
    fn text_extension(&self) -> &'static str {
        match &self.mode {
            Mode::Markdown(_) => "md",
            Mode::Code { code, .. } => code.language().extensions.first().copied().unwrap_or("txt"),
            Mode::Styled if self.rich || !self.doc.is_plain() => "rtf",
            Mode::Styled => "txt",
        }
    }

    /// Where Save As starts and the name it proposes. A file: its own
    /// folder and name. Without one, a name ending as the window would
    /// write it now (.md, a language's own, .rtf, or .txt for words
    /// alone): a copy's in the folder of the file it came from, with its
    /// name, so a copy made Markdown or code is never proposed over the
    /// Rich Text it came from; untitled, the folder for new documents as
    /// last read (`save_all::Folder`) and its title.
    fn proposed(&self) -> (PathBuf, OsString) {
        if let Some(path) = &self.path {
            return (path.parent().map_or_else(home, Path::to_path_buf), path.file_name().unwrap_or_default().to_owned());
        }
        let extension = self.text_extension();
        if let Some(source) = &self.copied_from {
            let name = Path::new(source.file_name().unwrap_or_default()).with_extension(extension).into_os_string();
            return (source.parent().map_or_else(home, Path::to_path_buf), name);
        }
        (lock(&self.shared.folder).dir.clone(), format!("{}.{extension}", self.title()).into())
    }

    /// What it's printed and exported as, if not its own styles
    /// (Markdown as it looks, code coloured).
    fn source(&self) -> Option<convert::Source> {
        match &self.mode {
            Mode::Styled => None,
            Mode::Markdown(_) => Some(convert::Source::Markdown(self.folder().map(Path::to_path_buf))),
            Mode::Code { code, .. } => Some(convert::Source::Code(code.language())),
        }
    }

    /// Select bytes `r` of the text.
    fn select_bytes(&mut self, r: Range<usize>) {
        self.editor.select(self.doc.text(), r);
    }

    /// The status line: where the caret is and what the file is.
    fn status(&mut self) -> Vec<(olo_kit::SharedString, Option<u8>)> {
        let mut info = Vec::new();
        if self.loading() {
            info.push((olo_kit::words::tr("Loading…").into(), None));
        } else {
            let (line, col) = self.editor.line_col(self.doc.text(), self.editor.caret());
            info.push((olo_kit::tr!("Line {}, Column {}", line, col).into(), Some(3)));
            if let Some((selected, all)) = self.word_count() {
                let words = match selected {
                    Some(sel) => olo_kit::words::fill(&olo_kit::words::count(all as u64, "{} of 1 word", "{} of {n} words"), &[&sel]),
                    None => olo_kit::words::count(all as u64, "1 word", "{n} words"),
                };
                info.push((words.into(), Some(1)));
            }
        }
        let activity = match self.work {
            Work::Writing { .. } => Some(olo_kit::words::tr("Saving…")),
            Work::Exporting { .. } => Some(olo_kit::words::tr("Exporting…")),
            _ => None,
        };
        if let Some(activity) = activity {
            info.push((activity.into(), None));
        }
        if self.read_only {
            info.push((olo_kit::words::tr("Read-only").into(), None));
        }
        if self.styles_unreadable {
            info.push((olo_kit::words::tr("Styles unreadable").into(), None));
        }
        if self.latin1 {
            info.push((olo_kit::words::tr("Latin-1 (saved as UTF-8)").into(), Some(0)));
        }
        if let Some(name) = self.mode.name() {
            info.push((name.into(), Some(2)));
        }
        info
    }

    /// A command about the document itself (its styles, layout, undo).
    fn edit_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        match command {
            "source" => {
                if let Mode::Markdown(look) = &mut self.mode {
                    look.source = !look.source;
                    self.editor.relayout();
                }
                return cx.invalidate();
            }
            "line-numbers" => {
                self.line_numbers = !self.line_numbers;
                return cx.invalidate();
            }
            "open-link" => {
                // A link to a file is from the document's folder; opened by
                // what opens its kind, on a worker (it may start an app).
                // (Not a link within the document, `#heading`.)
                if let Some(to) = self.link.take() {
                    self.open(to);
                }
                return;
            }
            c if c.starts_with("language:") => {
                self.choose_language(&c["language:".len()..]);
                return cx.invalidate();
            }
            _ => {}
        }
        if matches!(self.mode, Mode::Markdown(_)) && self.markdown_command(command) {
            return cx.invalidate();
        }
        // (Styles are a styled document's alone.)
        let style_command = ["bold", "italic", "underline", "strikeout", "indent-more", "indent-less", "list-bullet", "list-number"].contains(&command)
            || ["align-", "kind:", "size:", "color:", "family:", "table:", "picture:"].iter().any(|p| command.starts_with(p));
        if !self.mode.is_styled() && style_command {
            return;
        }
        // A command names the step it makes here (Edit ▸ Undo Bold).
        // A paste names its step when it arrives.
        self.doc.name_next(step_name(command));
        self.doc_command(command, cx);
        self.doc.name_next(None);
    }

    /// The document's part of `command`: undo, the clipboard, styles.
    fn doc_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        let selection = self.bytes();
        let bytes = selection.clone();
        let restyle = |d: &mut DocView, f: &dyn Fn(&mut Style)| {
            d.doc.restyle(bytes.clone(), selection.clone(), f);
            d.editor.restyled(bytes.clone());
        };
        match command {
            "undo" | "redo" => {
                let to = if command == "undo" { self.doc.undo(selection) } else { self.doc.redo(selection) };
                if let Some((to, change)) = to {
                    self.changed(change, to);
                }
            }
            "copy" | "cut" => {
                self.doc.copied(bytes.clone());
                olo_kit::clipboard::write(ClipboardItem::new_string(self.selected_text().to_owned()));
                if command == "cut" && self.editable() {
                    let change = self.doc.clear_selection(selection.clone());
                    self.changed(change, selection.start..selection.start);
                }
            }
            "paste" => {
                editor::edit(self, 0, editor::Edit::Paste, cx);
            }
            "clear" => {
                let change = self.doc.clear_selection(selection.clone());
                self.changed(change, selection.start..selection.start);
            }
            "select-all" => {
                let all = 0..self.doc.text().len();
                self.editor.select(self.doc.text(), all);
            }
            c if c.starts_with("picture:") => {
                let Some(pic) = picture_selected(&self.doc, bytes.clone()) else { return };
                let k = match c {
                    "picture:fit" => PICTURE_ROOM.0 / pic.width,
                    "picture:larger" => 1.25,
                    _ => 0.8,
                };
                restyle(self, &|s| {
                    if let Some(p) = &mut s.picture {
                        (p.width, p.height) = ((p.width * k).round().max(4.0), (p.height * k).round().max(4.0));
                    }
                });
            }
            "bold" => {
                let on = !self.doc.style_at(bytes.start).bold;
                restyle(self, &|s| s.bold = on);
            }
            "italic" => {
                let on = !self.doc.style_at(bytes.start).italic;
                restyle(self, &|s| s.italic = on);
            }
            "underline" => {
                let on = !self.doc.style_at(bytes.start).underline;
                restyle(self, &|s| s.underline = on);
            }
            "strikeout" => {
                let on = !self.doc.style_at(bytes.start).strikeout;
                restyle(self, &|s| s.strikeout = on);
            }
            "align-left" | "align-center" | "align-right" | "align-justify" => {
                let a = match command {
                    "align-center" => Align::Center,
                    "align-right" => Align::Right,
                    "align-justify" => Align::Justify,
                    _ => Align::Left,
                };
                let base = self.doc.align;
                self.doc.set_paras(bytes, selection, |p| p.align = (a != base).then_some(a));
            }
            "list-bullet" | "list-number" => {
                let list = if command == "list-bullet" { doc::List::Bullet } else { doc::List::Number };
                // On if the first paragraph isn't in this kind of list yet.
                let on = self.doc.paras()[self.doc.para_index(bytes.start)].list != list;
                self.doc.set_paras(bytes, selection, |p| p.list = if on { list } else { doc::List::None });
            }
            c if c.starts_with("spell:") => {
                // A guess for the misspelled word, in its place.
                let guess = c.strip_prefix("spell:").and_then(|k| k.parse::<usize>().ok());
                if let Some(k) = guess
                    && self.misspelled().is_some()
                    && let Some(Misspelled { at: r, guesses, .. }) = self.spell.take()
                    && let Some(g) = guesses.get(k)
                {
                    let change = self.doc.replace(r.clone(), g, selection);
                    self.changed(change, r.start + g.len()..r.start + g.len());
                }
            }
            c if c.starts_with("table:") => {
                let caret = self.editor.caret().min(self.doc.text().len());
                let i = self.doc.para_index(caret);
                let doc = &mut self.doc;
                let done = match c {
                    "table:insert" => table::insert(doc, i, 3, 3, selection),
                    "table:convert" => table::convert(doc, bytes, true, selection),
                    "table:text" => table::convert(doc, bytes, false, selection),
                    "table:header" => table::toggle_header(doc, i, selection),
                    "table:row-above" => table::add_row(doc, i, false, selection),
                    "table:row-below" => table::add_row(doc, i, true, selection),
                    "table:column-before" => table::add_column(doc, i, caret, false, selection),
                    "table:column-after" => table::add_column(doc, i, caret, true, selection),
                    "table:delete-row" => table::delete_rows(doc, i..i + 1, selection),
                    "table:delete-column" => table::delete_column(doc, i, caret, selection),
                    "table:delete" => table::table_of(doc, i).and_then(|t| table::delete_rows(doc, t, selection)),
                    "table:even" => table::even_columns(doc, i, selection),
                    _ => None,
                };
                if let Some((change, select)) = done {
                    self.changed(change, select);
                    // Rows set otherwise, beyond what the text change touched.
                    self.editor.relayout();
                }
            }
            "indent-more" => self.doc.set_paras(bytes, selection, |p| p.level = (p.level + 1).min(doc::MAX_LEVEL)),
            "indent-less" => self.doc.set_paras(bytes, selection, |p| p.level = p.level.saturating_sub(1)),
            "wrap" => {
                self.doc.wrap = !self.doc.wrap;
                self.editor.reveal_caret();
                // Layout changes are edits too (they're saved with the file).
                self.doc.layout_changed();
            }
            "ruler" => self.ruler = !self.ruler,
            "tool-bars" => self.tool_bars = !self.tool_bars,
            "page-view" => {
                self.page_view = !self.page_view;
                // Page View itself is temporary. Wrap Lines is saved.
                if self.page_view && !self.doc.wrap {
                    self.doc.wrap = true;
                    self.editor.reveal_caret();
                    self.doc.layout_changed();
                }
            }
            c if c.starts_with("kind:") => {
                let Some((kind, ..)) = doc::Kind::ALL.into_iter().find(|(_, _, id)| Some(*id) == c.strip_prefix("kind:")) else { return };
                let r = self.doc.paras_in(bytes.clone());
                let whole = self.doc.para_range(r.start).start..self.doc.para_range(r.end - 1).end;
                self.doc.set_kind(bytes, selection, kind);
                self.editor.restyled(whole);
            }
            c => {
                if let Some(size) = c.strip_prefix("size:").and_then(|s| s.parse::<f32>().ok()) {
                    restyle(self, &|s| s.size = size);
                } else if let Some(k) = c.strip_prefix("color:").and_then(|s| s.parse::<usize>().ok())
                    && let Some((_, rgb)) = COLORS.get(k)
                {
                    restyle(self, &|s| s.color = *rgb);
                } else if let Some(family) = c.strip_prefix("family:") {
                    restyle(self, &|s| s.family = family.to_owned());
                } else {
                    return;
                }
            }
        }
        cx.invalidate();
    }
}

/// What the step a command makes is called (Edit ▸ Undo *Bold*); None:
/// what the edit calls it.
fn step_name(command: &str) -> Option<&'static str> {
    Some(match command {
        "cut" => "Cut",
        "clear" => "Delete",
        "bold" => "Bold",
        "italic" => "Italic",
        "underline" => "Underline",
        "strikeout" => "Strikeout",
        "indent-more" | "indent-less" => "Indent",
        "list-bullet" | "list-number" => "List",
        c if c.starts_with("align-") => "Alignment",
        c if c.starts_with("kind:") => "Paragraph Style",
        c if c.starts_with("size:") => "Size",
        c if c.starts_with("color:") => "Color",
        c if c.starts_with("family:") => "Font",
        c if c.starts_with("table:") => "Table",
        c if c.starts_with("picture:") => "Picture Size",
        _ => return None,
    })
}

/// Font ▸ Size, checking the size where the selection starts.
fn size_menu(cur: &Style) -> Menu {
    let mut size = Menu::new("Size");
    for (s, (label, command)) in doc::SIZES.into_iter().zip(SIZE_ITEMS) {
        size = size.item(label, command).checked(cur.size == s);
    }
    size
}

/// Font ▸ Color, each with its swatch (Black the document's text colour,
/// `ink`, as it shows).
fn color_menu(cur: &Style, ink: olo_kit::Hsla) -> Menu {
    let mut color = Menu::new("Color");
    for (k, (name, rgb)) in COLORS.iter().enumerate() {
        color = color.item(*name, COLOR_COMMANDS[k]).checked(cur.color == *rgb).swatch(rgb.map_or(ink, rgb_color));
    }
    color
}

fn rgb_color([r, g, b]: [u8; 3]) -> olo_kit::Hsla {
    olo_kit::Rgba { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a: 1.0 }.into()
}

/// `menu` with the font families after it: the system font, those the
/// document uses, then all of them in alphabetical groups (menus don't
/// scroll), the one where the selection starts checked.
fn families(mut font: Menu, app: &Common, d: &DocView, cur: &Style) -> Menu {
    font = font.item("System Font", "family:").checked(cur.family.is_empty());
    let mut used: Vec<&str> = d.doc.runs().iter().map(|r| r.style.family.as_str()).filter(|f| !f.is_empty() && *f != doc::MONOSPACE).collect();
    used.sort_unstable();
    used.dedup();
    for f in &used {
        font = font.item(f.to_string(), format!("family:{f}")).checked(cur.family == *f);
    }
    if !app.fonts.groups.is_empty() {
        font = olo_kit::families::checking(font.separator(), &app.fonts.groups, Some(cur.family.as_str()).filter(|f| !f.is_empty()));
    }
    font
}

/// The tool bars: along the top, the file's and editing's commands and
/// the text's style (wrapping to a second row in a narrow window); down
/// the side, what goes in and how the document shows. Every tool is one
/// of `menus`' commands.
fn tool_bars(cx: &Cx<DocView>, d: &DocView, menus: &[Menu], ink: olo_kit::Hsla) -> (ToolBar, ToolBar) {
    let editable = d.editable();
    let cur = d.doc.style_at(d.bytes().start);
    // (The pickers' menus are made as they open, from the document then.)
    fn style_now(d: &DocView) -> Style {
        d.doc.style_at(d.bytes().start)
    }
    let fonts = cx.asks(|d: &mut DocView, _: &(), _| families(Menu::new("Font"), &d.shared.common(), d, &style_now(d)));
    let sizes = cx.asks(|d: &mut DocView, _: &(), _| size_menu(&style_now(d)));
    let colors = cx.asks(move |d: &mut DocView, _: &(), _| color_menu(&style_now(d), ink));
    let family = if cur.family.is_empty() { olo_kit::words::tr("System Font").to_owned() } else { cur.family.clone() };
    let color = COLORS.iter().find(|(_, rgb)| *rgb == cur.color).map_or("Other", |(name, _)| name);
    let top = ToolBar::new("tools", "Tools", cx.listener(|d: &mut DocView, command: &str, cx| d.run(command, cx)))
        .command("new", "new-document")
        .command("open", "folder-open")
        .command("save", "save-document")
        .command("print", "printer")
        .separator()
        .command("undo", "undo")
        .command("redo", "redo")
        .separator()
        .command("cut", "cut")
        .command("copy", "copy")
        .command("paste", "paste")
        .separator()
        .command("find", "query")
        .toggle("spelling", "spelling")
        .separator()
        .toggle("bold", "format-bold")
        .toggle("italic", "format-italic")
        .toggle("underline", "format-underline")
        .toggle("strikeout", "format-strikeout")
        .separator()
        .picker("Font", family, 132.0, move |cx| fonts(&(), cx).unwrap_or_else(|| Menu::new("Font")))
        .enabled(editable)
        .picker("Size", format!("{}", cur.size), 52.0, move |cx| sizes(&(), cx).unwrap_or_else(|| Menu::new("Size")))
        .enabled(editable)
        .colors("Color", color, Some(cur.color.map_or(ink, rgb_color)), move |cx| colors(&(), cx).unwrap_or_else(|| Menu::new("Color")))
        .enabled(editable)
        .separator()
        .toggle("align-left", "align-left")
        .toggle("align-center", "align-center")
        .toggle("align-right", "align-right")
        .toggle("align-justify", "align-justify")
        .separator()
        .toggle("list-bullet", "list-bullets")
        .toggle("list-number", "list-numbers")
        .separator()
        .command("indent-less", "indent-less")
        .command("indent-more", "indent-more")
        .rows(2)
        .menus(menus);
    let side = ToolBar::new("insert", "Insert", cx.listener(|d: &mut DocView, command: &str, cx| d.run(command, cx)))
        .vertical()
        .command("insert-picture", "image")
        .command("table:insert", "insert-table")
        .command("margins", "header-footer")
        .separator()
        .toggle("page-view", "page-view")
        .toggle("ruler", "ruler")
        .toggle("wrap", "wrap-lines")
        .menus(menus);
    (top, side)
}

/// The menus a document's window has (`ink`: the document's text colour,
/// for Font ▸ Color's Black).
fn doc_menus(app: &Common, d: &DocView, ink: olo_kit::Hsla) -> Vec<Menu> {
    let has_sel = !d.bytes().is_empty();
    let editable = d.editable();
    // (Its settings: fonts, and which app opens which documents.)
    let file = Menu::new("File")
        .app_items(Some("styled-edit"))
        .item("New", "new")
        .key("n")
        .item("New Rich Text", "new-rich")
        .shift_key("n")
        .item("Open…", "open")
        .key("o")
        .separator()
        .item("Save", "save")
        .key("s")
        .enabled(d.doc.edited() || d.path.is_none())
        .item("Save As…", "save-as")
        .shift_key("s")
        .item("Revert to Saved…", "revert")
        .enabled(d.may_revert())
        .separator()
        .item("Print…", "print")
        .key("p")
        .item("Present", "present")
        .enabled(matches!(d.mode, Mode::Markdown(_)))
        .separator()
        .item("Import…", "import")
        .submenu(
            Menu::new("Export")
                .item("PDF…", "export:pdf")
                .item("Word Document…", "export:docx")
                .item("OpenDocument Text…", "export:odt")
                .item("Rich Text (RTF)…", "export:rtf")
                .separator()
                .item("Markdown…", "export:md")
                .item("Web Page (HTML)…", "export:html"),
        )
        .separator()
        .item(olo_kit::tracker::LABEL, olo_kit::tracker::COMMAND)
        .enabled(d.path.is_some())
        .close_quit();
    // The picture selected, alone.
    let picked = picture_selected(&d.doc, d.bytes());
    // (Each step named, as every app's: Undo Typing, Redo Bold.)
    let mut edit = olo_kit::undo::edit_items_named(Menu::new("Edit"), d.doc.undo_name().filter(|_| editable), d.doc.redo_name().filter(|_| editable))
        .separator()
        .item("Cut", "cut")
        .key("x")
        .enabled(has_sel)
        .item("Copy", "copy")
        .key("c")
        .enabled(has_sel)
        .item("Paste", "paste")
        .key("v")
        .item("Clear", "clear")
        .enabled(has_sel)
        .separator()
        .item("Insert Picture…", "insert-picture")
        .submenu(all_enabled(Menu::new("Picture Size").item("Fit Page Width", "picture:fit").item("Larger", "picture:larger").item("Smaller", "picture:smaller"), picked.is_some()))
        .separator()
        .item("Select All", "select-all")
        .key("a")
        .separator()
        .find_items(!app.search.find.is_empty())
        .find_selection(has_sel)
        .item("Replace…", "replace")
        .key("r")
        .item("Replace Same", "replace-same")
        .key("t")
        .enabled(!app.search.find.is_empty())
        .separator()
        .item("Check Spelling While Typing", "spelling")
        .checked(app.spelling);
    if app.spelling
        && let Some(checker) = olo_kit::spell::loaded()
    {
        // The dictionary can differ from both the desktop language and
        // the locale requested at login.
        let language = match checker.language.as_str() {
            "en_US" => olo_kit::words::tr("English (US)").to_owned(),
            "en_GB" => olo_kit::words::tr("English (UK)").to_owned(),
            "en_AU" => olo_kit::words::tr("English (Australia)").to_owned(),
            locale => olo_kit::words::LANGUAGES.iter().find(|l| l.locale == locale).map_or_else(|| style::one_line(locale).replace('_', "-"), |l| l.name.to_owned()),
        };
        edit = edit.detail(language);
    }

    // The style where the selection starts (or what typing will use).
    let cur = d.doc.style_at(d.bytes().start);
    let font = Menu::new("Font")
        .submenu(size_menu(&cur))
        .submenu(color_menu(&cur, ink))
        .separator()
        .item("Bold", "bold")
        .key("b")
        .checked(cur.bold)
        .item("Italic", "italic")
        .key("i")
        .checked(cur.italic)
        .item("Underline", "underline")
        .key("u")
        .checked(cur.underline)
        .item("Strikeout", "strikeout")
        .checked(cur.strikeout)
        .separator();
    let font = families(font, app, d, &cur);
    // The paragraph the selection starts in.
    let para = d.doc.paras()[d.doc.para_index(d.bytes().start)].clone();
    let align = para.align.unwrap_or(d.doc.align);
    let mut kinds = Menu::new("Style");
    for ((k, label, _), command) in doc::Kind::ALL.into_iter().zip(KIND_COMMANDS) {
        kinds = kinds.item(label, command).checked(para.kind == k);
    }
    let paragraph = Menu::new("Paragraph")
        .submenu(kinds)
        .separator()
        .item("Bulleted List", "list-bullet")
        .checked(para.list == doc::List::Bullet)
        .item("Numbered List", "list-number")
        .checked(para.list == doc::List::Number)
        .separator()
        .item("Indent More", "indent-more")
        .enabled(para.level < doc::MAX_LEVEL)
        .item("Indent Less", "indent-less")
        .enabled(para.level > 0)
        .separator()
        .item("Align Left", "align-left")
        .checked(align == Align::Left)
        .item("Align Center", "align-center")
        .checked(align == Align::Center)
        .item("Align Right", "align-right")
        .checked(align == Align::Right)
        .item("Justify", "align-justify")
        .checked(align == Align::Justify);
    // The table the caret is in, if any.
    let here = d.doc.para_index(d.editor.caret().min(d.doc.text().len()));
    let in_table = table::table_of(&d.doc, here);
    let header = in_table.as_ref().is_some_and(|t| d.doc.paras()[t.start].row.as_ref().is_some_and(|r| r.header));
    let one_column = in_table.as_ref().is_none_or(|t| t.clone().all(|j| table::cells(&d.doc, j).len() <= 1));
    let t = in_table.is_some();
    let tables = Menu::new("Table")
        .item("Insert Table", "table:insert")
        .item(if t { "Convert to Text" } else { "Convert to Table" }, if t { "table:text" } else { "table:convert" })
        .separator()
        .item("Header Row", "table:header")
        .checked(header)
        .enabled(t)
        .separator()
        .item("Add Row Above", "table:row-above")
        .enabled(t)
        .item("Add Row Below", "table:row-below")
        .enabled(t)
        .item("Add Column Before", "table:column-before")
        .enabled(t)
        .item("Add Column After", "table:column-after")
        .enabled(t)
        .separator()
        .item("Delete Row", "table:delete-row")
        .enabled(t)
        .item("Delete Column", "table:delete-column")
        .enabled(t && !one_column)
        .item("Delete Table", "table:delete")
        .enabled(t)
        .separator()
        .item("Even Columns", "table:even")
        .enabled(t);
    let styled = d.mode.is_styled();
    let source = d.mode.is_source();
    let mut document = Menu::new("Document");
    if let Mode::Markdown(look) = &d.mode {
        document = document.item("Show Source", "source").key("/").checked(look.source).separator();
    }
    document = document
        .item("Wrap Lines", "wrap")
        .checked(d.doc.wrap)
        .item("Line Numbers", "line-numbers")
        .checked(source && d.line_numbers)
        .enabled(source)
        .item("Show Ruler", "ruler")
        .checked(d.ruler && d.doc.wrap && styled)
        .enabled(d.doc.wrap && styled)
        .item("Page View", "page-view")
        .checked(d.page_view && !source)
        .enabled(!source)
        .item("Show Toolbars", "tool-bars")
        .checked(d.tool_bars && styled)
        .enabled(styled)
        .separator()
        .submenu(language_menu(d))
        .separator()
        .item("Header & Footer…", "margins");
    // Markdown's own Paragraph menu: what its lines' marks make them.
    if matches!(d.mode, Mode::Markdown(_)) {
        let font = Menu::new("Font")
            .item("Bold", "bold")
            .key("b")
            .item("Italic", "italic")
            .key("i")
            .item("Strikeout", "strikeout")
            .item("Code", "md:code")
            .shift_key("e")
            .separator()
            .item("Link", "md:link")
            .key("k");
        let mut kinds = Menu::new("Paragraph").item("Body", "md:body");
        for (label, command) in MD_HEADINGS {
            kinds = kinds.item(label, command);
        }
        let paragraph = kinds.separator().item("Quote", "md:quote").separator().item("Bulleted List", "list-bullet").item("Numbered List", "list-number").item("Task List", "md:tasks");
        return [file, edit, font, paragraph, document].map(|m| as_runs(m, d)).into();
    }
    if !styled {
        return [file, edit, document].map(|m| as_runs(m, d)).into();
    }
    // Styles and layout are saved with the file, so a read-only one
    // keeps its own (as Haiku's StyledEdit has it): `as_runs` greys
    // them.
    [file, edit, font, paragraph, tables, document].map(|m| as_runs(m, d)).into()
}

// Hiding a language from the menu leaves file detection and restored
// documents alone. A command from an older menu must pass the same check.
fn offers_language(language: &code::Language) -> bool {
    language.id != "otalk" || olo_xdg::experimental::otalk_enabled()
}

/// Document ▸ Language: what the text is shown as (styled, Markdown, or
/// source code in a language). A document with styles of its own stays
/// styled (they'd be lost), and so do a Rich Text file and an old
/// document till it is saved (`DocView::other_languages`).
fn language_menu(d: &DocView) -> Menu {
    let plain = d.other_languages();
    let current = match &d.mode {
        Mode::Styled => "styled",
        Mode::Markdown(_) => "markdown",
        Mode::Code { code, .. } => code.language().id,
    };
    // (Rich Text once it has styles, or is a Rich Text file.)
    let first = if d.rich || (d.mode.is_styled() && !d.doc.is_plain()) { "Rich Text" } else { "Plain Text" };
    let mut menu = Menu::new("Language").item(first, "language:styled").checked(current == "styled").item("Markdown", "language:markdown").checked(current == "markdown").enabled(plain).separator();
    // (By the names they show under, not the ids the table is kept by.)
    let mut languages: Vec<_> = code::syntax::LANGUAGES.iter().filter(|l| offers_language(l)).collect();
    languages.sort_by_key(|l| l.name.to_lowercase());
    for l in languages {
        menu = menu.item(l.name, format!("language:{}", l.id)).checked(current == l.id).enabled(plain);
    }
    menu
}

/// The text's changes since, given to what follows them: source code's
/// syntax, a big Markdown document's lines.
fn sync_mode(mode: &mut Mode, doc: &mut Doc) {
    match mode {
        Mode::Code { code, .. } => {
            for e in doc.take_edits() {
                code.edit(&e);
            }
        }
        Mode::Markdown(look) => {
            for e in doc.take_edits() {
                look.edited(e.removed(), e.inserted().len());
            }
        }
        Mode::Styled => {}
    }
}

/// A Markdown document's look, editor, text and generation (for
/// `markdown::parse` to find them again).
fn markdown_of(d: &mut DocView) -> Option<(&mut markdown::Look, &mut Editor, &str, u64)> {
    match &mut d.mode {
        Mode::Markdown(look) => Some((look, &mut d.editor, d.doc.text(), d.doc.generation)),
        _ => None,
    }
}

/// A document's source code and text, if it's source code (for
/// `code::parse` to find them again).
fn code_of(d: &mut DocView) -> Option<(&mut Code, &str)> {
    match &mut d.mode {
        Mode::Code { code, .. } => Some((code, d.doc.text())),
        _ => None,
    }
}

/// `menu` with every item greyed that `DocView::run` would refuse now
/// (its submenus' too). An item's own condition (something selected, the
/// caret in a table) is the menu's; whether the document can take the
/// command at all is asked here, of the one function `run` asks.
fn as_runs(mut menu: Menu, d: &DocView) -> Menu {
    for item in &mut menu.items {
        match item {
            MenuItem::Action(a) => a.enabled &= d.may_run(&a.command),
            MenuItem::Submenu(m) => *m = as_runs(std::mem::take(m), d),
            MenuItem::Separator => {}
        }
    }
    menu
}

/// `menu` with every item (and its submenus') enabled only if `on`.
fn all_enabled(mut menu: Menu, on: bool) -> Menu {
    for item in &mut menu.items {
        match item {
            MenuItem::Action(a) => a.enabled &= on,
            MenuItem::Submenu(m) => *m = all_enabled(std::mem::take(m), on),
            MenuItem::Separator => {}
        }
    }
    menu
}

impl View for DocView {
    type Message = DocMsg;

    fn accepts_file_drop(&self, path: &Path) -> bool {
        !is_picture(path) || (self.editable() && self.mode.is_styled())
    }

    fn message(&mut self, message: DocMsg, cx: &mut Cx<Self>) {
        self.handle(message, cx);
        // An act's count answered once the window is idle, and its Save
        // told the act once it ended with nothing saved.
        self.answer_count();
        self.act_if_ended();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        // (Refused, it wasn't taken: an agent that asked hears so.)
        let may = self.may_run(command);
        self.run(command, cx);
        may
    }

    /// The window's close: asks about unsaved changes first.
    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        // (While a writer is out the window stays, with nothing unsaved
        // too: it closes when the file is written, and says so when it
        // couldn't be. An upgrade waits for the same answer.)
        if self.doc.edited() || self.writing() {
            self.leave(After::Close, cx);
            return false;
        }
        self.closes_now(cx)
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.saving_said.store(false, Ordering::Relaxed);
        // The app hears that the document has closed before anything
        // below reaches it. A file chosen in Open that is this
        // document's own then opens in a new window. Told afterwards,
        // the app found the file open here, raised this window as it
        // went, and no window showed the file.
        to_hub(ToHub::Closed(self.id));
        // The window's panels close with it. Each box is marked before
        // its panel is asked to close, so the cancellation the closing
        // panel sends finds the window gone and changes nothing. An
        // answer that was waiting for the window is handled here. One
        // that comes later finds its box marked, and the panel's own
        // callback handles it. Both reach the app after the line above.
        for panel in self.panels.drain(..) {
            if let Some(asked) = panel.answer.gone() {
                asked.left_behind();
            }
            panel.window.close();
        }
    }

    /// The document, kept for an upgrade (unsaved work too).
    fn save_state(&mut self, _: &mut Cx<Self>) -> Option<String> {
        let d = self;
        // A failed reread can leave this window with the only copy.
        let keep_text = d.doc.edited() || d.path.is_none() || d.unread;
        serde_json::to_string(&SavedDoc {
            path: d.path.clone(),
            untitled: d.untitled,
            known: d.known.as_ref().is_some_and(|(identity, entry)| d.identity == Some(*identity) && d.own_entry.as_ref() == Some(entry)),
            edited: keep_text.then(|| (d.doc.text().to_owned(), d.doc.runs().to_vec())),
            utf8_bom: Some(d.utf8_bom),
            paras: if keep_text { d.doc.paras().to_vec() } else { Vec::new() },
            align: d.doc.align,
            wrap: d.doc.wrap,
            selection: (d.bytes().start, d.bytes().end),
            view: d.editor.view(),
            ruler: d.ruler,
            page_view: d.page_view,
            tool_bars: d.tool_bars,
            // (Those a read still to come takes back as well.)
            page: d.doc.page.clone().or_else(|| d.page_to_restore.clone()),
            mode: Some(d.mode.id()),
            styles_unreadable: d.styles_unreadable,
            line_numbers: d.line_numbers,
            rich: d.rich,
            copied_from: d.copied_from.clone(),
            copied_entry: d.copied_entry.clone(),
            untitled_words: Some(d.untitled_words.clone()),
            unsaved: Some(d.doc.edited()),
            real_folder: d.real_folder.clone(),
            page_only_here: d.page_only_here || d.page_to_restore.is_some(),
            page_not_kept_said: d.page_not_kept_said,
            identity: d.identity,
            unmarked: Some(d.unmarked),
            own_entry: d.own_entry.clone(),
            legacy: d.legacy,
            page_alert: d.page_alert.clone(),
            unread: d.unread,
        })
        .ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // The editor has the keyboard (else the window's frame does).
        self.editor.focus_handle().focus_if_none(cx);
        self.saving_said.store(self.saving(), Ordering::Relaxed);
        self.check_watch();
        // A language change draws every window again: the first to draw
        // has the untitled numbers read again in the new language.
        if self.shared.folder_language_changed() {
            to_hub(ToHub::FolderAgain);
        }
        // (The Save panel's notes follow the document.)
        self.note_keeps(cx);
        let p = theme::palette();
        let ink = style::c(p.document_text);
        let (menus, spelling) = {
            let common = self.shared.common();
            (doc_menus(&common, self, ink), common.spelling)
        };
        let styled = self.mode.is_styled();
        let source = self.mode.is_source();
        // (Styles are a styled document's: its tool bars and ruler too.)
        let bars = (self.tool_bars && styled).then(|| tool_bars(cx, self, &menus, ink));
        let bar = MenuBar::said(cx, menus, |v: &mut Self, _| doc_menus(&v.shared.common(), v, style::c(theme::palette().document_text)), olo_kit::menu::on_command, false);
        let editable = self.editable();
        // Markdown: the lines the selection is on show their marks.
        if let Mode::Markdown(look) = &mut self.mode {
            look.set_reveal(self.editor.selection());
        }
        // Source code (a big Markdown document): parsed on a worker as it
        // changes.
        match &mut self.mode {
            Mode::Code { code, .. } => code::parse(cx, code, self.doc.text(), code_of),
            Mode::Markdown(look) => {
                look.sync(self.doc.text(), self.doc.generation);
                markdown::parse(cx, look, self.doc.text(), self.doc.generation, markdown_of);
            }
            Mode::Styled => {}
        }
        let options = editor::Options {
            editable,
            wrap: self.doc.wrap,
            align: if styled { self.doc.align.to_kit() } else { editor::Align::Left },
            justify: styled && self.doc.align == Align::Justify,
            margin: (m::TEXT_INSET, 4.0),
            background: Some(p.document_background),
            spelling: spelling && !source,
            // On the paper it prints on, with the margins it prints with.
            pages: (self.page_view && self.doc.wrap && !source).then(|| {
                let paper = olo_print::local_paper();
                editor::Pages { paper: (paper.width, paper.height), margin: pages::MARGIN, gap: PAGE_GAP }
            }),
            line_numbers: (source && self.line_numbers).then_some(markdown::CODE * 0.9),
        };
        // The ruler, over the text (when it wraps: the text is then the
        // view's width), showing the caret's paragraph's indents and tabs.
        let show_ruler = self.ruler && self.doc.wrap && styled;
        if show_ruler {
            // (Where the text was last drawn; drawn again when it moves.)
            let (origin, width) = self.editor.text_span().unwrap_or((m::TEXT_INSET, 400.0));
            let here = self.doc.para_index(self.editor.caret().min(self.doc.text().len()));
            let setting = self.doc.paras()[here].ruler();
            self.ruler_view.update(cx, |r, cx| r.set(&setting, origin, width, cx));
        }
        self.guide = self.ruler_view.read(cx).guide().filter(|_| show_ruler);
        let status = self.status();
        let body = editor::view(self, 0, options, cx);
        // Over the text: the header and footer on each sheet, as printed,
        // and where a marker held on the ruler goes.
        let overlay = cx
            .canvas(|d: &DocView, g, b| {
                let p = theme::palette();
                let (sheets, n) = d.editor.sheets();
                let ink = style::c(p.document_text).opacity(0.6);
                g.with_content_mask(Some(olo_kit::ContentMask { bounds: b }), |g| {
                    for (k, sheet) in sheets {
                        for (i, (text, y)) in pages::margin_lines(d.doc.page.as_ref(), *k, n).into_iter().enumerate() {
                            if text.trim().is_empty() {
                                continue;
                            }
                            let (x, align) = match i % 3 {
                                0 => (sheet.left() + px(pages::MARGIN), style::Align::Left),
                                1 => (sheet.center().x, style::Align::Center),
                                _ => (sheet.right() - px(pages::MARGIN), style::Align::Right),
                            };
                            // (Its baseline where print has it.)
                            let center = sheet.top() + px(y - pages::MARGIN_TEXT * style::CAP_HEIGHT / 2.0);
                            style::label(g, x, center, align, text, pages::MARGIN_TEXT, style::ui_font(FontWeight::NORMAL), ink);
                        }
                    }
                    if let Some(x) = d.guide {
                        style::vline(g, px(x), b.top(), b.bottom(), style::c(p.keyboard_navigation));
                    }
                });
            })
            .absolute()
            .inset_0();
        let status_line = canvas(move |g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline(g, b.left(), b.right(), b.top(), style::shade(&p, p.panel_background, 1.3));
            // Centred under the line along the top.
            let y = b.center().y + style::hairline(g) / 2.0;
            let font = style::ui_font(FontWeight::NORMAL);
            let inset = px(m::TIGHT + 2.0);
            let room = b.size.width - inset * 2.0;
            let gap = style::text_width("   ", style::SMALL_SIZE, font.clone());
            let text = style::status_parts(&status, gap, room).map(|part| part.as_str()).collect::<Vec<_>>().join("   ");
            let at = style::label_fit(g, b.left() + inset, y, style::Align::Left, text.clone(), style::SMALL_SIZE, font, style::c(p.panel_text), room);
            olo_kit::agent::record(g, olo_kit::agent::Node::label(text, at));
        })
        .w_full()
        .h(px(STATUS_H));
        // The side bar as tall as what's between the top one and the
        // status line.
        let (top, side) = match bars {
            Some((top, side)) => {
                let view = cx.viewport_size();
                let below = olo_kit::menu::BAR_HEIGHT + top.extent(f32::from(view.width)) + STATUS_H;
                let side = side.length(f32::from(view.height) - below);
                (Some(top), Some(side))
            }
            None => (None, None),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_drop(cx.listener(|d: &mut DocView, paths: &ExternalPaths, cx| d.dropped(paths.paths().to_vec(), cx)))
            // Present's other key: F5, as in Viewer.
            .on_key_down(cx.listener(|d: &mut DocView, e: &KeyDownEvent, cx| {
                if d.may_run("present") && olo_kit::keys::presses_another("present", &e.keystroke) {
                    if !e.is_held {
                        d.run("present", cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .child(bar)
            .children(top)
            .child(
                div().flex_1().min_h_0().flex().children(side).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .children(show_ruler.then(|| div().w_full().h(px(ruler::HEIGHT)).child(&self.ruler_view)))
                        .child(div().flex_1().min_h_0().relative().child(body).child(overlay)),
                ),
            )
            .child(status_line)
            .into_any_element()
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Purpose {
    Open,
    /// Save under a chosen name, with what should follow once it is written.
    SaveAs(After),
    /// A formatted document (Markdown) in as a new one.
    Import,
    /// A copy in another format.
    Export(Format),
    /// A picture to put in.
    Picture,
}

/// Why a save opens the Save panel (part 4 of the file-attributes design).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Why {
    /// Save As, or a document with no file of its own: no reason given.
    Asked,
    /// Its file is plain text and can't keep its styles.
    Plain,
    /// Its Rich Text file isn't the one it read or last wrote.
    Changed,
}

/// What a Revert to Saved was asked about (`DocView::revert_token`).
#[derive(Clone, Debug, PartialEq)]
struct RevertAsked {
    path: Option<PathBuf>,
    /// The document (`DocView::documents`) and its generation.
    document: (u64, u64),
    saves: u64,
}

/// What a Save panel answered.
#[derive(Clone, Debug)]
struct Chose {
    path: PathBuf,
    /// The folder it showed.
    dir: PathBuf,
    /// The format chosen (a styled document's panel has one).
    format: Option<keeps::Saved>,
    /// The file it asked about replacing, as it was then.
    replacing: Option<olo_kit::files::Identity>,
    /// The tag of the question it answered Replace, whether to keep the
    /// window's own file under a second name: the entry and the second
    /// name that question showed (`keep_card`).
    card: Option<String>,
    /// The question it answered was the one it opened again with
    /// (`file_panel::Answer::again`).
    again: bool,
    /// The note it showed for the format chosen when it answered.
    note: Option<file_panel::Note>,
    /// Its window's size.
    size: Option<(f32, f32)>,
    /// Given without the panel: the file there, if any, is replaced.
    given: bool,
}

/// A save through the Save panel, from its first panel to the end of the
/// save it answered, or a Cancel.
struct Saving {
    /// What follows once it is written.
    after: After,
    why: Why,
    /// The panel has formats, and notes that say what each loses.
    formats: bool,
    /// What the panel's check reads.
    state: Arc<Mutex<PanelState>>,
    /// The panel, while it is open.
    window: Option<WindowHandle<file_panel::PanelView>>,
    /// It opens once what each format keeps is known (`start_format`).
    opening: bool,
    /// What the panel last answered.
    last: Option<Chose>,
    /// Why the panel opened, as it says it while it says it (`why_said`):
    /// none once a refusal stands there.
    said: Option<String>,
    /// A save refused as changed (another file at the name than the one
    /// asked about, or than the window read): the panel asks again about
    /// the file there now, and a Replace of that file answers that
    /// question (`saving::Mine`).
    asked_again: Option<AskedAgain>,
}

/// What a save refused as changed asks about again.
#[derive(Clone, Debug, PartialEq)]
struct AskedAgain {
    path: PathBuf,
    /// The file the worker found at the name then.
    there: olo_kit::files::Identity,
    /// The panel opened again with the question about replacing it: only
    /// an answer to that question counts (`Chose::again`). Else (the
    /// window's own file, its panel opened with no question)
    /// the path and the file decide alone.
    question: bool,
}

impl Saving {
    /// `keeps`: what each format keeps of the document as it is, if known.
    fn new(after: After, why: Why, own: Option<saving::Own>, formats: bool, keeps: Option<Arc<keeps::Keeps>>) -> Saving {
        let state = PanelState { own, keeps, ..PanelState::default() };
        Saving { after, why, formats, state: Arc::new(Mutex::new(state)), window: None, opening: false, last: None, said: None, asked_again: None }
    }
}

/// What a Save panel's check reads on the panel's worker, and the window
/// writes: the window's own file, and what the notes are worked out from.
#[derive(Default)]
struct PanelState {
    /// The window's own file, when it can't keep the document
    /// (`DocView::own_unheld`).
    own: Option<saving::Own>,
    /// The folders where the header and footer couldn't be kept beside
    /// the file, for this save: where a save failed to keep them, and the
    /// folder the panel showed then (a link there leads elsewhere).
    page_fails: Vec<PathBuf>,
    /// The folder the panel shows (the notes are worked out for it).
    dir: Option<PathBuf>,
    /// What each format keeps.
    keeps: Option<Arc<keeps::Keeps>>,
    /// The window's own file as it is (`DocView::own_file`), whatever
    /// it holds.
    file: Option<saving::Own>,
    /// The look at the window's own file failed (`DocView::look_failed`):
    /// that file (`file`) isn't replaced.
    unread: bool,
    /// A Markdown or code window's: the extension its text takes
    /// (`DocView::text_extension`). None: a styled window, whose format
    /// the panel chooses.
    text_extension: Option<&'static str>,
}

impl PanelState {
    /// Whether the folder the panel shows is one where the header and
    /// footer couldn't be kept beside the file (design ruling 4): what
    /// its note says there, and what a save from there may lose.
    fn page_lost(&self) -> bool {
        self.dir.as_ref().is_some_and(|dir| self.page_fails.contains(dir))
    }
}

/// How the Save panel opens again after a save it answered was refused.
enum Again {
    /// As it was.
    Same,
    /// With this reason, and this name (None: the same).
    Reason(String, Option<std::ffi::OsString>),
    /// With the check Save makes of the name, run as it opens: the
    /// question that keeps the window's own file, or the ordinary one,
    /// about what is there then.
    Check,
    /// As `Check`, on the window's own name with the format that writes
    /// text (Plain Text in the styled editor): text refused under a name
    /// read as another kind of document, said as it opens.
    Text,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `name` with the extension of `format`: kept as it is when it is one
/// of the format's (in any case: “Notes.mdown”, “Notes.MD”), in place of
/// another format's, else added (Plain Text keeps a name with none as it
/// is).
fn named_for(name: &OsStr, format: keeps::Saved) -> OsString {
    let path = Path::new(name);
    let current = keeps::Saved::of_name(path);
    if current == Some(format) || (current.is_none() && format == keeps::Saved::Plain) {
        return name.to_owned();
    }
    if current.is_some() || olo_richtext::format_of(path).is_some() {
        return path.with_extension(format.extensions()[0]).into_os_string();
    }
    let mut proposed = name.to_owned();
    proposed.push(".");
    proposed.push(format.extensions()[0]);
    proposed
}

/// What the Save panel makes of `path` before it answers with it
/// (on the panel's worker): a link to nothing is refused, and the window's
/// own file, which can't keep the document, is replaced only with the
/// original kept beside it, which it asks about (road c). The name is
/// looked up once: what it leads to decides whether it is the window's
/// own file, and gives the folder and the second name the question shows.
fn check_save(path: &Path, choices: &[Choice], state: &Mutex<PanelState>) -> file_panel::Verdict {
    #[cfg(test)]
    tests::check_gate(path);
    let name = file_name(path);
    // (The files are looked at with the state let go: the document's
    // window reads it too, and waits for nothing on disk.)
    let (own, file, unread, text_extension) = {
        let state = lock(state);
        (state.own.clone(), state.file.clone(), state.unread, state.text_extension)
    };
    // Text is never written under a name StyledEdit opens as another kind
    // of document: the name of the document's own kind is proposed.
    // (Plain Text under a Rich Text name is saved as Rich Text.)
    let format = choices.iter().find(|c| c.id == "format").and_then(|c| keeps::Saved::of_id(&c.value));
    let as_text = match format {
        Some(keeps::Saved::Plain) => (olo_richtext::format_of(path) != Some("rtf")).then_some("txt"),
        Some(_) => None,
        None => text_extension,
    };
    if let Some((said, proposed)) = as_text.and_then(|extension| text_name_refused(path, extension)) {
        return file_panel::Verdict::RefuseAs(said.into(), proposed);
    }
    let entry = match entry::Entry::open_to_read(path) {
        Ok(None) => return file_panel::Verdict::Refuse(dangling_said(&name).into()),
        Ok(Some(entry)) => entry,
        // (Asked about as any name: the save looks again, and keeps the
        // window's own file all the same.)
        Err(_) => return file_panel::Verdict::Go,
    };
    // (Nothing at the name, or no file: the panel's own look says what
    // to do, and a save there replaces nothing.)
    if !matches!(entry.look(), Ok(entry::Held::File(_))) {
        return file_panel::Verdict::Go;
    }
    // The window's own file, when its look failed, whatever it is: nothing
    // says what it holds.
    if unread && file.and_then(|file| file.entry()) == Some(entry.path()) {
        return file_panel::Verdict::Refuse(unread_said(&name).into());
    }
    if own.and_then(|own| own.entry()) != Some(entry.path()) {
        return file_panel::Verdict::Go;
    }
    let elsewhere = saving::elsewhere(&entry, path.parent().unwrap_or(path));
    let Some(second) = entry.first_free(entry::second_names(entry.name())) else {
        return file_panel::Verdict::Refuse(cant_keep_said(&name, elsewhere.as_deref()).into());
    };
    let format = choices.iter().find(|c| c.id == "format").and_then(|c| keeps::Saved::of_id(&c.value));
    file_panel::Verdict::Ask(keep_card(&name, &entry.path(), &second, elsewhere.as_deref(), format, &lock(state)))
}

/// Why the window's own file `name` wasn't replaced: its original can't
/// be kept beside the new file (no hard links or exchange there, or no
/// second name free). `elsewhere`: that folder, when it isn't the one
/// the panel shows.
fn cant_keep_said(name: &str, elsewhere: Option<&Path>) -> String {
    match elsewhere {
        Some(folder) => olo_kit::tr!("“{}” wasn’t replaced. The original file can’t be kept beside the new file in “{}”. Save it under another name.", name, olo_kit::go_to::shown(folder)),
        None => olo_kit::tr!("“{}” wasn’t replaced. The original file can’t be kept beside the new file in this folder. Save it under another name.", name),
    }
}

/// Why a save that couldn't finish left another program's file under a
/// hidden name (`displaced`) in the folder of `name`, or in `elsewhere`
/// when that isn't the folder shown. `back`: the undo was made, so their
/// file is back under the name.
fn unfinished_said(name: &str, displaced: &str, back: bool, elsewhere: Option<&Path>) -> String {
    match (back, elsewhere) {
        (false, Some(folder)) => olo_kit::tr!(
            "“{}” changed while it was being saved, and StyledEdit couldn’t return the file to that name. What was there is now named “{}” in “{}”.",
            name,
            displaced,
            olo_kit::go_to::shown(folder)
        ),
        (false, None) => {
            olo_kit::tr!("“{}” changed while it was being saved, and StyledEdit couldn’t return the file to that name. What was there is now named “{}” in the same folder.", name, displaced)
        }
        (true, Some(folder)) => olo_kit::tr!(
            "“{}” changed while it was being saved, so the document wasn’t saved. What was there is back under that name. A file left over from the save, which may hold another program’s changes, is now named “{}” in “{}”.",
            name,
            displaced,
            olo_kit::go_to::shown(folder)
        ),
        (true, None) => olo_kit::tr!(
            "“{}” changed while it was being saved, so the document wasn’t saved. What was there is back under that name. A file left over from the save, which may hold another program’s changes, is now named “{}” in the same folder.",
            name,
            displaced
        ),
    }
}

/// Where a save that didn't finish kept the original, as `kept`: in
/// `elsewhere` when that isn't the folder the panel showed.
fn kept_said(kept: &str, elsewhere: Option<&Path>) -> String {
    match elsewhere {
        Some(folder) => olo_kit::tr!("The original file was kept in “{}” as “{}”.", olo_kit::go_to::shown(folder), kept),
        None => olo_kit::tr!("The original file was kept as “{}”.", kept),
    }
}

/// Why the window's own file `name` wasn't replaced: the look at it
/// failed, so nothing says what it holds.
fn unread_said(name: &str) -> String {
    olo_kit::tr!("“{}” wasn’t replaced. The file can’t be read. Save it under another name.", name)
}

/// The question whether to replace the window's own file `name` (at
/// `entry`, its links followed), keeping the original as `second`
/// (part 10), in `elsewhere` when that isn't the folder the panel shows.
/// Its tag carries the entry and `second`, their bytes in hex
/// (“keep:…:…”): the answer names what the question showed, whatever
/// question another check asked since.
fn keep_card(name: &str, entry: &Path, second: &std::ffi::OsStr, elsewhere: Option<&Path>, format: Option<keeps::Saved>, state: &PanelState) -> file_panel::Card {
    // (A window showing its source writes its text as it stands: nothing
    // is lost. With nothing lost, the original kept is all it says.)
    let lost = format.and_then(|format| state.keeps.as_ref().and_then(|k| k.lost(format, state.page_lost())));
    let kept = match elsewhere {
        Some(folder) => olo_kit::tr!("The original file will be kept in “{}” as “{}”.", olo_kit::go_to::shown(folder), second.to_string_lossy()),
        None => olo_kit::tr!("The original file will be kept in this folder as “{}”.", second.to_string_lossy()),
    };
    let detail = match &lost {
        Some(loss) => format!("{}\n\n{kept}", loss.said()),
        None => kept,
    };
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    file_panel::Card {
        title: olo_kit::tr!("Replace “{}”?", name).into(),
        detail: detail.into(),
        warning: lost.is_some(),
        action: olo_kit::words::tr("Replace").into(),
        tag: format!("keep:{}:{}", hex(entry.as_os_str().as_encoded_bytes()), hex(second.as_encoded_bytes())),
    }
}

/// The entry and the second name a question's tag carries (`keep_card`).
fn keep_of_tag(tag: &str) -> Option<(PathBuf, std::ffi::OsString)> {
    use std::os::unix::ffi::OsStringExt as _;
    let bytes = |hex: &str| {
        let bytes = (0..hex.len()).step_by(2).map(|i| hex.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok())).collect::<Option<Vec<u8>>>()?;
        (!bytes.is_empty()).then(|| std::ffi::OsString::from_vec(bytes))
    };
    let (entry, second) = tag.strip_prefix("keep:")?.split_once(':')?;
    Some((PathBuf::from(bytes(entry)?), bytes(second)?))
}

/// Why nothing was saved at `name`, a link to a file that isn't there.
fn dangling_said(name: &str) -> String {
    olo_kit::tr!("“{}” is a link to a file that isn’t there, so nothing was saved. Choose another name.", name)
}

/// Why text isn't saved at `path`: a name StyledEdit opens as another
/// kind of document (Rich Text, Word, OpenDocument), in any case. With
/// it, the name proposed in its place: the same with `extension`, the
/// one the document's own kind takes.
fn text_name_refused(path: &Path, extension: &str) -> Option<(String, OsString)> {
    olo_richtext::format_of(path)?;
    let typed = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let said = olo_kit::tr!(
        "“{}” wasn’t saved. Save writes this document as text, and a name ending in “{}” is read as another kind of document. Choose another name, or make a copy in that format with File ▸ Export.",
        file_name(path),
        typed
    );
    let name = Path::new(path.file_name()?).with_extension(extension);
    Some((said, name.into_os_string()))
}

/// Says what happened, in an alert of the app's own with the info icon:
/// `title`, and `detail` under it.
fn open_info(title: &str, detail: &str) {
    let _ = open_app_alert("StyledEdit", "info", &format!("{title}\n\n{detail}"), &["OK"], |_| {});
}

/// What one of a document's panels answered.
enum Asked {
    /// A file panel: what it was for and the file chosen (None if it was
    /// cancelled).
    File(Purpose, Option<PathBuf>),
    /// An accepted export name holds the upgrade while the answer waits.
    Export(Format, PathBuf, Option<olo_kit::files::Identity>, ExportHold),
    /// The Save panel (None if it was cancelled).
    Save(Option<Chose>),
    /// The Print panel (None if it was cancelled).
    Print(PrintFor, Option<olo_print::panel::Choice>),
}

struct PrintFor {
    name: String,
    revision: (u64, u64),
}

impl Asked {
    /// Handles an answer whose window has closed. A file to open or
    /// import goes to the app, which needs no document for it. A name
    /// chosen in Save As or Export gets an alert from the app that says
    /// the document closed, so the person who pressed Save knows that
    /// nothing was written. An accepted Print gets the same warning.
    /// A picture has no document to go into and a cancelled panel
    /// chose nothing.
    fn left_behind(self) {
        let said = match self {
            Asked::File(Purpose::Open, Some(path)) => return to_hub(ToHub::Open(path)),
            Asked::File(Purpose::Import, Some(path)) => return to_hub(ToHub::Import(path)),
            Asked::File(Purpose::SaveAs(_), Some(path)) => not_saved_closed_said(&file_name(&path)),
            Asked::Save(Some(chose)) => not_saved_closed_said(&file_name(&chose.path)),
            Asked::File(Purpose::Export(_), Some(path)) | Asked::Export(_, path, _, _) => not_exported_closed_said(&file_name(&path)),
            Asked::Print(target, Some(_)) => print_alert(&target.name, olo_kit::words::tr("The document closed before it could be printed.")),
            Asked::File(Purpose::Picture, _) | Asked::File(_, None) | Asked::Save(None) | Asked::Print(_, None) => return,
        };
        // The document or its panel still counts as a window on this
        // looper. Keep the app alive until the Hub has opened the alert.
        to_hub(ToHub::ClosedPanelRefusal(said, olo_kit::expect_window()));
    }
}

/// Where one panel's answer waits for the document's window. A panel
/// runs on a looper of its own, so its answer and the window's closing
/// can come in either order. The box makes sure the answer is handled
/// exactly once: by the window if it is still open when it takes the
/// panel's wake (`DocMsg::Answered`), otherwise without it
/// (`Asked::left_behind`). The mutex is held only inside `put`, `take`
/// and `gone`, and nothing is called while it is held.
#[derive(Clone, Default)]
struct AnswerBox(Arc<Mutex<Waiting>>);

#[derive(Default)]
enum Waiting {
    /// No answer yet, or the window has taken it.
    #[default]
    Nothing,
    Answer(Asked),
    /// The window has closed.
    Gone,
    /// The panel was put away for an act (E12): its answer changes
    /// nothing.
    PutAway,
}

impl AnswerBox {
    /// The panel's side. Leaves the answer for the window, or returns it
    /// if the window has closed.
    fn put(&self, asked: Asked) -> Option<Asked> {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match *waiting {
            Waiting::Gone => return Some(asked),
            Waiting::PutAway => return None,
            _ => {}
        }
        *waiting = Waiting::Answer(asked);
        None
    }

    /// The window's side, when the panel wakes it: the answer, if one
    /// waits.
    fn take(&self) -> Option<Asked> {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::take(&mut *waiting) {
            Waiting::Answer(asked) => Some(asked),
            other => {
                *waiting = other;
                None
            }
        }
    }

    /// The window's side, as it puts the panel away: an answer waiting,
    /// or one still to come, is dropped.
    fn put_away(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Waiting::PutAway;
    }

    /// The window's side, as it closes. Marks the box so a later `put`
    /// returns its answer, and returns an answer that was waiting.
    fn gone(&self) -> Option<Asked> {
        let mut waiting = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *waiting, Waiting::Gone) {
            Waiting::Answer(asked) => Some(asked),
            _ => None,
        }
    }
}

/// A panel a document has open.
struct Panel {
    id: u64,
    /// Its window, which closes with the document's.
    window: PanelWindow,
    answer: AnswerBox,
}

enum PanelWindow {
    File(WindowHandle<file_panel::PanelView>),
    Print(WindowHandle<olo_print::panel::kit::PrintView>),
}

impl PanelWindow {
    fn close(&self) {
        match self {
            PanelWindow::File(window) => window.close(),
            PanelWindow::Print(window) => window.close(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    Markdown,
    Html,
    Word,
    OpenDocument,
    Rtf,
    Pdf(Option<PdfSetup>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PdfSetup {
    revision: (u64, u64),
    paper: olo_print::Paper,
    pages: Option<(u32, u32)>,
}

impl Format {
    fn extension(self) -> &'static str {
        match self {
            Format::Markdown => "md",
            Format::Html => "html",
            Format::Word => "docx",
            Format::OpenDocument => "odt",
            Format::Rtf => "rtf",
            Format::Pdf(_) => "pdf",
        }
    }

    /// Export has a fixed format. Offer a corrected name before asking
    /// about replacing anything under it.
    fn check_name(self, path: &Path) -> file_panel::Verdict {
        let ext = path.extension().and_then(OsStr::to_str).unwrap_or_default().to_ascii_lowercase();
        let saved = keeps::Saved::of_name(path);
        if ext == self.extension() || (self == Self::Markdown && saved == Some(keeps::Saved::Markdown)) || (self == Self::Html && ext == "htm") {
            return file_panel::Verdict::Go;
        }
        let name = path.file_name().unwrap_or_default();
        let proposed = if saved.is_some() || olo_richtext::format_of(path).is_some() || matches!(ext.as_str(), "html" | "htm" | "pdf" | "") {
            Path::new(name).with_extension(self.extension()).into_os_string()
        } else {
            let mut proposed = name.to_owned();
            proposed.push(".");
            proposed.push(self.extension());
            proposed
        };
        file_panel::Verdict::RefuseAs(olo_kit::tr!("Use a name ending in “.{}” for this export.", self.extension()).into(), proposed)
    }
}

/// The Find and Replace windows' settings, shared by every document.
#[derive(Default, Clone)]
struct Search {
    find: String,
    replace: String,
    case: bool,
    wrap: bool,
    backwards: bool,
    all: bool,
    options_file: Option<PathBuf>,
}

/// Search text, replacement text and Replace All stay in this session.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FindOptions {
    case: bool,
    wrap: bool,
    backwards: bool,
}

impl Search {
    fn options(&self) -> FindOptions {
        FindOptions { case: self.case, wrap: self.wrap, backwards: self.backwards }
    }

    fn opening(path: PathBuf) -> Self {
        let defaults = Self { wrap: true, ..Self::default() };
        // Leave unreadable files, links and newer settings intact.
        let options = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => olo_xdg::reference::read_text(&path, 4096).and_then(|s| serde_json::from_str(&s).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(defaults.options()),
            _ => None,
        };
        let Some(FindOptions { case, wrap, backwards }) = options else { return defaults };
        Self { case, wrap, backwards, options_file: Some(path), ..defaults }
    }

    fn remember(&mut self, next: &Search) {
        if let Some(path) = &self.options_file
            && self.options() != next.options()
        {
            olo_kit::store::save(path, &next.options());
        }
        self.clone_from(next);
    }
}

/// What every document's window reads and sets.
struct Common {
    search: Search,
    /// Misspelled words are underlined (Edit ▸ Check Spelling While
    /// Typing).
    spelling: bool,
    fonts: fonts::Fonts,
}

/// What the app and its windows (each on its own looper) share.
struct Shared {
    common: Mutex<Common>,
    /// New windows show the ruler (as the last one shown or hidden).
    ruler: AtomicBool,
    /// New windows show the tool bars (as the last one shown or hidden).
    tool_bars: AtomicBool,
    /// Active saves and exports that an upgrade waits for.
    saving: Mutex<Vec<Weak<AtomicBool>>>,
    /// The app is about to restart and has stopped accepting writers.
    upgrading: AtomicBool,
    /// Queued Export answers and upgrade refusals still open.
    export_holds: AtomicUsize,
    /// The active Quit's serial, or zero.
    quitting: AtomicU64,
    /// Where new documents go, as last read on a worker.
    folder: Mutex<save_all::Folder>,
    /// A read of it in the language chosen now has been asked for.
    folder_stale: AtomicBool,
}

impl Shared {
    fn common(&self) -> MutexGuard<'_, Common> {
        self.common.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn upgrade_pending(&self, compositor_lost: bool) -> bool {
        let writers = lock(&self.saving);
        self.pending(&writers, compositor_lost)
    }

    fn pending(&self, writers: &[Weak<AtomicBool>], compositor_lost: bool) -> bool {
        writers.iter().any(|writer| writer.upgrade().is_some_and(|busy| busy.load(Ordering::Relaxed))) || (!compositor_lost && self.export_holds.load(Ordering::Acquire) != 0)
    }

    /// A move checks for pending work before it opens the executable.
    /// Close the gap between that check and the snapshot. An upgrade
    /// or a lost compositor has already stopped new writers.
    fn before_restart(&self) -> std::io::Result<Option<std::fs::File>> {
        let writers = lock(&self.saving);
        if !self.upgrading.load(Ordering::Relaxed) && self.pending(&writers, false) {
            return Err(std::io::Error::other(olo_kit::tr!("{} is busy. Try moving its windows again later.", "StyledEdit")));
        }
        self.upgrading.store(true, Ordering::Relaxed);
        Ok(None)
    }

    fn set_upgrading(&self, upgrading: bool) {
        let _writers = lock(&self.saving);
        self.upgrading.store(upgrading, Ordering::Relaxed);
    }

    fn reserve_export(self: &Arc<Self>) -> ExportHold {
        let _writers = lock(&self.saving);
        self.export_holds.fetch_add(1, Ordering::Relaxed);
        ExportHold(self.clone())
    }

    fn export_guard(&self, hold: ExportHold) -> Result<Arc<AtomicBool>, ExportHold> {
        let mut writers = lock(&self.saving);
        if self.upgrading.load(Ordering::Relaxed) {
            return Err(hold);
        }
        writers.retain(|writer| writer.strong_count() > 0);
        let busy = Arc::new(AtomicBool::new(true));
        writers.push(Arc::downgrade(&busy));
        // Register the writer before giving back the answer's hold.
        drop(hold);
        Ok(busy)
    }

    /// Whether the folder's untitled numbers were read in another
    /// language than the one chosen now, and no read in this one has been
    /// asked for yet (true once until the next read).
    fn folder_language_changed(&self) -> bool {
        let read_in = lock(&self.folder).language;
        !read_in.is_empty() && read_in != olo_kit::words::current().code && !self.folder_stale.swap(true, Ordering::Relaxed)
    }
}

struct ExportHold(Arc<Shared>);

impl Drop for ExportHold {
    fn drop(&mut self) {
        self.0.export_holds.fetch_sub(1, Ordering::Release);
    }
}

/// A window open, as the app knows it.
struct Open {
    id: u64,
    path: Option<PathBuf>,
    /// Its number while it has no file: no new document takes it.
    untitled: Option<usize>,
    window: WindowHandle<DocView>,
}

/// The app's looper: the windows open and the files they show, followed
/// as they change on disk.
struct Hub {
    docs: Vec<Open>,
    shared: Arc<Shared>,
    /// Quit and Close All, the folder for new documents, and the notices
    /// of what Save All saved.
    save_all: save_all::HubSaveAll,
    /// The open documents' files, followed as they change: one changed
    /// by another program is read again if it has no unsaved changes here.
    watch: Option<olo_kit::watch::Watch>,
    next: u64,
    /// Quit can release these windows even if a worker never answers.
    imports: BTreeMap<u64, olo_kit::ExpectedWindow>,
    next_import: u64,
    /// The tests' hold on the next import: its worker waits for their
    /// word before it reads the file, and tells them once its answer is
    /// on its way to the app.
    #[cfg(test)]
    held: Option<(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>)>,
}

#[derive(Serialize, Deserialize)]
struct SavedDoc {
    #[serde(with = "snapshot_path")]
    path: Option<PathBuf>,
    untitled: usize,
    /// Its `identity` and `own_entry` are the file it read or last
    /// wrote (`DocView::known`), not a look's. Older state has none.
    #[serde(default)]
    known: bool,
    /// Unsaved text and styles; None when the file holds it all.
    edited: Option<(String, Vec<Run>)>,
    /// Earlier snapshots included a leading UTF-8 signature in the text.
    #[serde(default)]
    utf8_bom: Option<bool>,
    /// The unsaved text's paragraphs.
    #[serde(default)]
    paras: Vec<doc::Para>,
    align: Align,
    wrap: bool,
    selection: (usize, usize),
    /// The editor's view ([`Editor::view`]).
    #[serde(default)]
    view: (usize, f32),
    #[serde(default = "shown")]
    ruler: bool,
    #[serde(default)]
    page: Option<doc::Page>,
    #[serde(default)]
    page_view: bool,
    #[serde(default = "shown")]
    tool_bars: bool,
    /// How it showed (`Mode::id`): None, as its kind has it.
    #[serde(default)]
    mode: Option<String>,
    /// Its file's stored styles couldn't be read, and the window said so.
    #[serde(default)]
    styles_unreadable: bool,
    #[serde(default = "shown")]
    line_numbers: bool,
    /// [`DocView::rich`].
    #[serde(default)]
    rich: bool,
    /// [`DocView::copied_from`].
    #[serde(default, with = "snapshot_path")]
    copied_from: Option<PathBuf>,
    /// [`DocView::copied_entry`]. Older builds kept none.
    #[serde(default, with = "snapshot_path")]
    copied_entry: Option<PathBuf>,
    /// [`DocView::untitled_words`]. Older builds kept none: the language
    /// chosen when it comes back.
    #[serde(default)]
    untitled_words: Option<olo_kit::save_folder::UntitledWords>,
    /// Whether the document had changes not saved (a copy not yet
    /// changed has none: the file it came from holds it). Older builds
    /// kept no such fact: their untitled text comes back unsaved unless
    /// it is empty, as it did.
    #[serde(default)]
    unsaved: Option<bool>,
    /// [`DocView::real_folder`].
    #[serde(default, with = "snapshot_path")]
    real_folder: Option<PathBuf>,
    /// [`DocView::page_only_here`].
    #[serde(default)]
    page_only_here: bool,
    /// [`DocView::page_not_kept_said`].
    #[serde(default)]
    page_not_kept_said: bool,
    /// [`DocView::identity`]. Older builds kept none: not known.
    #[serde(default)]
    identity: Option<olo_kit::files::Identity>,
    /// [`DocView::unmarked`]. Older builds kept none and took every Rich
    /// Text file they read for one StyledEdit wrote. A window restored
    /// from such a build at a Rich Text name, its file's identity kept,
    /// counts as unmarked, so its Save asks first. One with no identity
    /// kept asks anyway, as its file is unknown (`Refused::Changed`).
    #[serde(default)]
    unmarked: Option<bool>,
    /// [`DocView::own_entry`]. Older builds kept none: not known.
    #[serde(default, with = "snapshot_path")]
    own_entry: Option<PathBuf>,
    /// [`DocView::legacy`]. Older builds kept none: not known.
    #[serde(default)]
    legacy: Option<bool>,
    /// [`DocView::page_alert`]: said once the window is back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page_alert: Option<save_all::PageAlert>,
    /// [`DocView::unread`]. Older builds kept none: a file it read.
    #[serde(default)]
    unread: bool,
}

/// `path` from the folder StyledEdit runs in, its names kept as given
/// (a link is not followed). As it was when that can't be told.
fn whole(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// A path in a window's snapshot, kept whole: as a string when it is
/// UTF-8, as older builds wrote it, else as its bytes. (JSON has no other
/// way to keep a name with other bytes in it, and a snapshot that can't
/// be written loses the window's unsaved work at an upgrade.)
mod snapshot_path {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt as _, path::PathBuf};

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(path: &Option<PathBuf>, s: S) -> Result<S::Ok, S::Error> {
        match path.as_deref() {
            None => s.serialize_none(),
            Some(path) => file::serialize(path, s),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Kept {
        Text(String),
        Bytes(Vec<u8>),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
        Ok(Option::<Kept>::deserialize(d)?.map(Kept::into_path))
    }

    impl Kept {
        fn into_path(self) -> PathBuf {
            match self {
                Kept::Text(text) => PathBuf::from(text),
                Kept::Bytes(bytes) => PathBuf::from(OsString::from_vec(bytes)),
            }
        }
    }

    pub mod file {
        use super::*;
        use std::os::unix::ffi::OsStrExt as _;

        pub fn serialize<S: Serializer>(path: &std::path::Path, s: S) -> Result<S::Ok, S::Error> {
            match path.to_str() {
                Some(text) => s.serialize_str(text),
                None => s.serialize_bytes(path.as_os_str().as_bytes()),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
            Kept::deserialize(d).map(Kept::into_path)
        }
    }
}

fn shown() -> bool {
    true
}

/// Pages `range` (from 1, inclusive) of `pages`, or all of them.
fn chosen(pages: Vec<olo_print::Page>, range: Option<(u32, u32)>) -> Vec<olo_print::Page> {
    match range {
        Some((a, b)) => pages.into_iter().skip(a.saturating_sub(1) as usize).take((b.saturating_sub(a) + 1) as usize).collect(),
        None => pages,
    }
}

/// How to handle a change after checking the file on a worker.
enum FileChange {
    Follow,
    KeepEdits,
}

/// What the window is waiting to check against the file.
enum StampFor {
    /// Another program may have changed this document's file.
    Change(u64),
    /// The reader found no file, even during a Revert.
    Missing(Stamp),
    /// A restored window with unsaved work needs to check its styles.
    Styles(Stamp, std::io::Result<doc::Seen>),
}

/// What a look at a file found. Two looks that are equal saw the same
/// file, unchanged between them.
#[derive(Clone, Copy, Debug)]
enum Stamp {
    /// The identity includes the device, inode, size and last write.
    /// Keep the change time too, since an edit to the file's attributes
    /// can leave its contents untouched.
    There(olo_kit::files::Identity, (i64, i64)),
    /// Nothing is there: the system says so.
    Missing,
    /// It couldn't be looked at (a folder on the way can't be
    /// searched). Nothing is known of it, so this equals no look,
    /// another like it included.
    Unseen,
}

impl PartialEq for Stamp {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::There(id, changed), Self::There(i, c)) => id == i && changed == c,
            (Self::Missing, Self::Missing) => true,
            _ => false,
        }
    }
}

/// Looks at `path`: there or missing, or the error where it couldn't be
/// looked at.
fn look(path: &Path) -> std::io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(path) {
        Ok(m) => Ok(Stamp::There(olo_kit::files::Identity::of(&m), (m.ctime(), m.ctime_nsec()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Stamp::Missing),
        Err(e) => Err(e),
    }
}

/// `path` as a look finds it now.
fn stamp(path: &Path) -> Stamp {
    look(path).unwrap_or(Stamp::Unseen)
}

/// Installing the draft changes its ctime. Only take that time from
/// the file we sealed. A replacement already at the name needs a read.
fn installed_stamp(path: &Path, installed: olo_kit::files::Identity) -> Stamp {
    match stamp(path) {
        seen @ Stamp::There(id, _) if id == installed => seen,
        _ => Stamp::Unseen,
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn to_hub(message: ToHub) {
    olo_kit::proxy().send(message);
}

/// A document's id while its window is being opened: told to the app as
/// closed (`ToHub::Closed`) if the window never builds its view.
struct Opening(Option<u64>);

impl Opening {
    fn built(&mut self) {
        self.0 = None;
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            to_hub(ToHub::Closed(id));
        }
    }
}

fn app_error_window(message: &str, dismissed: impl Fn() + Send + Sync + 'static) -> olo_kit::WindowId {
    open_app_alert("StyledEdit", "warning", message, &["OK"], move |_| dismissed()).id()
}

fn file_alert(quit: u64, message: &str, dismissed: impl Fn() + Send + Sync + 'static) {
    let alert = app_error_window(message, dismissed);
    if quit != 0 {
        to_hub(ToHub::KeepFileAlert(quit, alert));
    }
}

impl Hub {
    fn new(shared: Arc<Shared>) -> Hub {
        Hub {
            docs: Vec::new(),
            shared,
            save_all: save_all::HubSaveAll::default(),
            watch: None,
            next: 0,
            imports: BTreeMap::new(),
            next_import: 0,
            #[cfg(test)]
            held: None,
        }
    }

    /// A new document: Markdown (File ▸ New, Deskbar's and Tracker's).
    fn new_doc(&mut self) {
        let n = self.next_number();
        self.add_window(None, n, |d, _| d.set_mode(Mode::Markdown(markdown::Look::new(false))));
        self.refresh_folder();
    }

    /// A new Rich Text document: styled, its Save proposing a .rtf.
    fn new_rich(&mut self) {
        let n = self.next_number();
        self.add_window(None, n, |d, _| d.rich = true);
        self.refresh_folder();
    }

    /// A window for a document (`setup` gives it its text, or starts its
    /// file's reading).
    fn add_window(&mut self, path: Option<PathBuf>, untitled: usize, setup: impl FnOnce(&mut DocView, &mut Cx<DocView>) + Send + 'static) {
        self.next += 1;
        let (id, shared, opened) = (self.next, self.shared.clone(), path.clone());
        let title = match &path {
            Some(p) => file_name(p),
            None => olo_kit::save_folder::untitled(untitled),
        };
        // (A window that can't be opened never builds its view: the app
        // hears it has gone all the same, as one closed would tell it.)
        let mut opening = Opening(Some(id));
        let window = olo_kit::open_window(WindowOptions::new(title, 560.0, 440.0).min_size(280.0, 180.0).keep_size("document"), move |cx| {
            opening.built();
            let mut d = DocView::new(id, shared, opened, untitled, cx);
            setup(&mut d, cx);
            d
        });
        let untitled = path.is_none().then_some(untitled);
        self.docs.push(Open { id, path, untitled, window });
        self.follow_files();
        self.act_opened(id);
    }

    /// Follow the open documents' files (as they are now).
    fn follow_files(&mut self) {
        let paths: Vec<PathBuf> = self.docs.iter().filter_map(|d| d.path.clone()).collect();
        match &self.watch {
            Some(w) => w.set(paths),
            None => self.watch = olo_kit::watch::watch(paths, |changed| to_hub(ToHub::OnDisk(changed.to_vec()))),
        }
    }

    fn open_file(&mut self, path: PathBuf) {
        self.docs.retain(|d| d.window.is_open());
        if let Some(d) = self.docs.iter().find(|d| d.path.as_ref() == Some(&path)) {
            olo_kit::raise(Some(&d.window));
            return;
        }
        // Word, OpenDocument and RTF aren't plain text: in as a new
        // document. (A Rich Text file StyledEdit wrote, unchanged since,
        // opens as itself: `import`.)
        if olo_richtext::format_of(&path).is_some() {
            return self.import(path, true);
        }
        // A folder (dropped, named): said so, no window opened for it.
        if path.is_dir() {
            return self.report_file_error(&olo_kit::tr!("“{}” is a folder: StyledEdit opens files.", file_name(&path)));
        }
        let file = path.clone();
        self.add_window(Some(path), 0, move |d, cx| d.load(file, cx));
    }

    /// A formatted document read in (on a worker) as a new, untitled one:
    /// a copy, which Save never writes over what it came from without
    /// asking.
    ///
    /// The document, or the alert that the file couldn't be read, opens
    /// when the worker answers. StyledEdit expects that window from
    /// here (`olo_kit::expect_window`), so it runs on if its last
    /// document closes before the answer. Without it, an import chosen
    /// as the last document closed ended StyledEdit with nothing opened
    /// and nothing said.
    ///
    /// Opened (`opened`), a Rich Text file is read as the window's own
    /// file would be (`doc::load`), and these bytes decide (part 9 of the
    /// file-attributes design): one whose mark stands, or an old document
    /// at a Rich Text name, opens as itself under its own name, and any
    /// other comes in as a copy. File ▸ Import always makes a copy.
    fn import(&mut self, path: PathBuf, opened: bool) {
        self.next_import += 1;
        let id = self.next_import;
        self.imports.insert(id, olo_kit::expect_window());
        #[cfg(test)]
        let held = self.held.take();
        std::thread::spawn(move || {
            #[cfg(test)]
            let told = held.map(|(held, told)| {
                wait_for_test(Some(held));
                told
            });
            // A Rich Text file is read once, its mark checked on the same
            // bytes (`doc::load`), opened or imported. (The stamp first, as
            // a window's own read takes it.)
            let read = doc::is_rich_text(&path).then(|| match look(&path) {
                Ok(read_at) => doc::load(&path).map(|l| (read_at, l)),
                Err(e) => Err(e),
            });
            // (The file the bytes were read from, as each read found it:
            // the copy's original, whatever the name leads to by now.)
            let mut entry = None;
            let r = match (read, olo_richtext::format_of(&path)) {
                (Some(Ok((read_at, l))), _) if opened && (l.marked == Some(true) || l.legacy || l.styles_unreadable) => {
                    to_hub(ToHub::ReadAsItself(path, read_at, Ok(Box::new(l)), id));
                    #[cfg(test)]
                    if let Some(told) = told {
                        let _ = told.send(());
                    }
                    return;
                }
                // (Rich Text imported, or opened without its mark: the
                // copy is what was read, each picture's own formatting
                // with it where the mark stands.)
                (Some(Ok((_, l))), _) if l.marked.is_some() => {
                    entry = l.entry;
                    Ok((l.text, l.runs.unwrap_or_default(), l.paras.unwrap_or_default(), l.page, l.wrap))
                }
                // (A file at a Rich Text name that isn't Rich Text, or
                // couldn't be read, is said so from that one read. A
                // second read could wait for ever on a pipe.)
                (Some(Err(e)), _) if opened && e.kind() == std::io::ErrorKind::NotFound => {
                    // An absent .rtf name starts a new file, as .md does.
                    // Recheck the name in the window before accepting edits.
                    to_hub(ToHub::ReadAsItself(path, Stamp::Missing, Err(e), id));
                    #[cfg(test)]
                    if let Some(told) = told {
                        let _ = told.send(());
                    }
                    return;
                }
                (Some(Ok(_)), _) => Err(olo_kit::words::tr("This isn’t an RTF document.").to_owned()),
                (Some(Err(e)), _) => Err(reason(&e)),
                (None, format) => doc::read_through(&path).map_err(|e| reason(&e)).and_then(|(bytes, at)| {
                    let read = match format {
                        Some(_) => olo_richtext::read_bytes(&path, &bytes).and_then(|doc| {
                            let page = convert::page_of(&doc);
                            let (text, runs, paras) = convert::from_rich(doc).map_err(|e| reason(&e))?;
                            Ok((text, runs, paras, page, true))
                        }),
                        None => {
                            // (Its pictures from its own folder, through a
                            // link.)
                            let folder = at.parent().or_else(|| path.parent());
                            let (text, runs, paras) = convert::from_markdown_in(&String::from_utf8_lossy(&bytes), folder);
                            Ok((text, runs, paras, None, true))
                        }
                    };
                    entry = read.is_ok().then_some(at);
                    read
                }),
            };
            let r = r.map_err(|why| {
                let name = file_name(&path);
                let title = if opened { olo_kit::tr!("“{}” couldn’t be opened.", style::one_line(&name)) } else { olo_kit::tr!("“{}” couldn’t be imported.", style::one_line(&name)) };
                format!("{title}\n\n{why}")
            });
            to_hub(ToHub::Imported(path, entry, Box::new(r), id));
            #[cfg(test)]
            if let Some(told) = told {
                let _ = told.send(());
            }
        });
    }

    fn handle_args(&mut self, args: &[String], cwd: Option<&Path>) {
        // A notice's Show in Tracker: no document is opened or raised.
        if self.show_saved_args(args) {
            return;
        }
        let mut opened = false;
        for a in args.iter().filter(|a| !a.starts_with("--")) {
            let p = PathBuf::from(a);
            let p = match (p.is_absolute(), cwd) {
                (false, Some(cwd)) => cwd.join(p),
                // (StyledEdit started with it: from the folder it was
                // started in.)
                _ => whole(p),
            };
            self.open_file(p);
            opened = true;
        }
        self.docs.retain(|d| d.window.is_open());
        // Tracker's New Window: always a new document.
        if !opened && args.iter().any(|a| a == "--new-window") {
            self.new_doc();
        } else if !opened {
            match self.docs.first() {
                Some(d) if args.is_empty() => olo_kit::raise_app(&d.window),
                Some(d) => {
                    olo_kit::raise(Some(&d.window));
                }
                None => self.new_doc(),
            }
        }
    }

    fn tell_all(&mut self, message: impl Fn() -> DocMsg) {
        self.docs.retain(|d| d.window.is_open());
        for d in &self.docs {
            d.window.messenger().send(message());
        }
    }

    /// Register the alert on the hub's looper before the last document
    /// can close and finish Quit.
    fn report_file_error(&mut self, message: &str) {
        let alert = app_error_window(message, || {});
        self.keep_file_alert(self.shared.quitting.load(Ordering::Relaxed), alert);
    }

    fn message(&mut self, message: Box<dyn std::any::Any + Send>) {
        let message = match message.downcast::<Launch>() {
            Ok(launch) => return self.handle_args(&launch.args, launch.cwd.as_deref()),
            Err(m) => m,
        };
        let Ok(msg) = message.downcast::<ToHub>() else { return };
        match *msg {
            ToHub::Fonts(fonts::Event::Families(f)) => {
                let mut common = self.shared.common();
                common.fonts.groups = olo_kit::families::menus(&f, "family:");
                common.fonts.families = f;
                drop(common);
                self.tell_all(|| DocMsg::Again(false));
            }
            ToHub::Open(path) => self.open_file(path),
            ToHub::New => self.new_doc(),
            ToHub::NewRich => self.new_rich(),
            ToHub::Import(path) => self.import(path, false),
            ToHub::ReadAsItself(path, read_at, loaded, id) => {
                let Some(expected) = self.imports.remove(&id) else { return };
                // (Opened twice before the first read answered: one
                // window, brought forward.)
                self.docs.retain(|d| d.window.is_open());
                if let Some(d) = self.docs.iter().find(|d| d.path.as_ref() == Some(&path)) {
                    olo_kit::raise(Some(&d.window));
                } else {
                    self.add_window(Some(path.clone()), 0, move |d, cx| d.read_as_itself(path, read_at, loaded, cx));
                }
                drop(expected);
            }
            ToHub::Imported(path, entry, result, id) => {
                let Some(expected) = self.imports.remove(&id) else { return };
                match *result {
                    Ok((text, runs, paras, page, wrap)) => {
                        let n = self.next_number();
                        // A Word, OpenDocument or Rich Text file imported
                        // is a copy. So is one opened, unless it is Rich
                        // Text that opened as itself (`ReadAsItself`). It
                        // is unsaved from its first edit, since until then
                        // the file it came from holds it.
                        let copy = olo_richtext::format_of(&path).is_some().then(|| (path.clone(), entry));
                        self.add_window(None, n, move |d, _| {
                            let mut doc = Doc::with_paras(text, Some(runs), Some(paras));
                            doc.page = page;
                            doc.wrap = wrap;
                            match copy {
                                Some((source, entry)) => {
                                    d.rich = true;
                                    d.copied_from = Some(source);
                                    d.copied_entry = entry;
                                }
                                // A Markdown file read in: not saved anywhere yet.
                                None => doc.saved_revision = None,
                            }
                            d.reset(doc, 0..0);
                        });
                    }
                    Err(e) => self.report_file_error(&e),
                }
                // The document or the alert is asked for, and counts
                // itself from here.
                drop(expected);
            }
            ToHub::Showing(id, path) => {
                if let Some(d) = self.docs.iter_mut().find(|d| d.id == id) {
                    // (Its number is free once it has a file.)
                    if path.is_some() {
                        d.untitled = None;
                    }
                    d.path = path;
                }
                self.follow_files();
            }
            // A file that couldn't be read: said (first: the app stays
            // for it), and its window goes.
            ToHub::Failed(id, message) => {
                self.report_file_error(&message);
                if let Some(d) = self.docs.iter().find(|d| d.id == id) {
                    d.window.messenger().send(DocMsg::Close);
                }
            }
            ToHub::Closed(id) => {
                self.docs.retain(|d| d.id != id);
                self.follow_files();
                self.act_window_closed(id);
            }
            ToHub::ClosedPanelRefusal(message, expected) => {
                self.report_file_error(&message);
                drop(expected);
            }
            ToHub::OnDisk(paths) => self.tell_all(|| DocMsg::OnDisk(paths.clone())),
            ToHub::Again(respell) => self.tell_all(|| DocMsg::Again(respell)),
            ToHub::Quit => self.quit(),
            ToHub::Session(event) => self.session_event(event),
            ToHub::Withdrew(id) => self.withdrew(id),
            ToHub::Watching(act, round, id, still) => self.watching(act, round, id, still),
            ToHub::CloseAll(ids) => self.close_all(ids),
            ToHub::KeepFileAlert(act, alert) => self.keep_file_alert(act, alert),
            ToHub::Counted(act, round, id, count) => self.counted(act, round, id, *count),
            ToHub::One(act, round, id, word) => self.one(act, round, id, word),
            ToHub::Kept(act, round, id) => self.kept(act, round, id),
            ToHub::Plans(act, round, plans, worded) => self.plans(act, round, plans, *worded),
            ToHub::SaveAll(act, round, event) => self.save_all_event(act, round, event),
            ToHub::RowFile(act, round, path, identity) => self.row_file(act, round, path, identity),
            ToHub::FolderChosen(chosen) => self.folder_chosen(chosen),
            ToHub::FolderRead(read) => self.folder_read(*read),
            ToHub::FolderAgain => self.refresh_folder(),
            ToHub::Note(event) => self.note_event(event),
            ToHub::Noted(id, receipt) => self.noted(id, receipt),
            #[cfg(test)]
            ToHub::Test(f) => f(self),
        }
    }

    fn restore(&mut self, docs: Vec<SavedDoc>) {
        for mut s in docs {
            // (An older build kept a name given from a shell as given: from
            // the folder StyledEdit was started in, where it still is.)
            for path in [&mut s.path, &mut s.copied_from, &mut s.copied_entry, &mut s.own_entry, &mut s.real_folder] {
                *path = path.take().map(whole);
            }
            match s.edited {
                Some((mut text, mut runs)) => {
                    let path = s.path.clone();
                    self.add_window(s.path, s.untitled, move |d, cx| {
                        d.utf8_bom = s.utf8_bom.unwrap_or_else(|| path.as_deref().is_some_and(|p| !doc::is_rich_text(p)) && doc::take_utf8_bom(&mut text, Some(&mut runs)));
                        d.ruler = s.ruler;
                        d.page_view = s.page_view;
                        d.tool_bars = s.tool_bars;
                        d.line_numbers = s.line_numbers;
                        d.rich = s.rich;
                        d.copied_from = s.copied_from;
                        d.copied_entry = s.copied_entry;
                        if let Some(words) = s.untitled_words {
                            d.untitled_name = words.name(d.untitled);
                            d.untitled_words = words;
                            d.set_title(cx);
                        }
                        d.real_folder = s.real_folder;
                        d.page_only_here = s.page_only_here;
                        d.page_not_kept_said = s.page_not_kept_said;
                        // (The act it waited for went with the program
                        // before: said once the window is up.)
                        d.page_alert = s.page_alert;
                        if d.page_alert.is_some() {
                            cx.messenger().send(DocMsg::ActOver { front: false });
                        }
                        // (Its file isn't read: the one it read or wrote
                        // before, as kept, or not known.)
                        d.identity = s.identity;
                        d.unmarked = s.unmarked.unwrap_or_else(|| d.identity.is_some() && path.as_deref().is_some_and(doc::is_rich_text));
                        // (Kept only as the file it read or wrote: an
                        // identity from a look, or from an older build,
                        // is no file Save All replaces.)
                        d.known = s.identity.zip(s.own_entry.clone()).filter(|_| s.known);
                        d.own_entry = s.own_entry;
                        d.legacy = s.legacy;
                        d.unread = s.unread;
                        let styled = runs.iter().any(|r| r.style != Style::default()) || !s.paras.is_empty();
                        d.mode = s.mode.as_deref().and_then(|m| Mode::named(m, &text)).unwrap_or_else(|| Mode::for_file(path.as_deref().unwrap_or(Path::new("")), &text, styled));
                        let mut doc = Doc::with_paras(text, Some(runs), Some(s.paras).filter(|p| !p.is_empty()));
                        doc.align = s.align;
                        doc.wrap = s.wrap;
                        doc.page = s.page;
                        // Unsaved work stays unsaved (an empty new one is
                        // clean, and so is a copy not yet changed).
                        if s.unsaved.unwrap_or(!(doc.text().is_empty() && path.is_none())) {
                            doc.saved_revision = None;
                        }
                        d.restore_view(doc, s.selection.0..s.selection.1, s.view, s.utf8_bom.is_none());
                        // Its file isn't read, so its styles are looked
                        // at: a window never comes back able to write a
                        // file whose styles it couldn't read. (As it was
                        // meanwhile, and said only if that is news.)
                        d.styles_unreadable = s.styles_unreadable;
                        d.read_only = s.styles_unreadable;
                        d.check_styles(cx);
                    });
                }
                None => {
                    let Some(path) = s.path else { continue };
                    let file = path.clone();
                    self.add_window(Some(path), s.untitled, move |d, cx| {
                        d.ruler = s.ruler;
                        d.page_view = s.page_view;
                        d.tool_bars = s.tool_bars;
                        d.line_numbers = s.line_numbers;
                        d.rich = s.rich;
                        // (As it showed; its text, read, decides the rest.)
                        if let Some(m) = s.mode.as_deref().and_then(|m| Mode::named(m, "")) {
                            d.mode = m;
                        }
                        d.restore = Some((s.selection.0..s.selection.1, s.view, s.utf8_bom.is_none()));
                        // (Said before the upgrade: not again.)
                        d.styles_unreadable = s.styles_unreadable;
                        d.page_not_kept_said = s.page_not_kept_said;
                        // (Until its file is read.)
                        d.unread = s.unread;
                        // A header and footer its file couldn't keep
                        // come back in it, unless the file has its own
                        // by now; the alert about them still to say is
                        // said once the file is read.
                        if s.page_only_here {
                            d.page_to_restore = s.page;
                            d.say_page_when_read = s.page_alert.is_some();
                            d.page_alert = s.page_alert;
                        }
                        d.load(file, cx);
                    });
                }
            }
        }
    }
}

/// The misspelled word last right-clicked: where it is in the text, what
/// it says, and what it might be.
struct Misspelled {
    at: Range<usize>,
    word: String,
    guesses: Vec<String>,
}

/// The commands a document takes whether or not it can be changed:
/// they open or leave it, look in it or copy from it. (With Print,
/// `export:`, Save and Save As, which `DocView::may_run` knows by
/// name.) Every other command needs a document that can be changed:
/// what changes it, and how it is laid out and shown (Wrap Lines, Page
/// View, the ruler), which a read-only document keeps as its file has
/// them.
const ANY_DOCUMENT: [&str; 16] =
    ["new", "new-rich", "open", "import", "close", "quit", "revert", olo_kit::tracker::COMMAND, "find", "find-again", "find-previous", "find-selection", "spelling", "copy", "select-all", "open-link"];

fn save_alert(name: &str, why: &str) -> String {
    format!("{}\n\n{why}", olo_kit::tr!("“{}” couldn’t be saved.", style::one_line(name)))
}

fn print_alert(name: &str, why: &str) -> String {
    format!("{}\n\n{why}", olo_kit::tr!("“{}” couldn’t be printed.", style::one_line(name)))
}

fn export_alert(name: &str, why: &str) -> String {
    format!("{}\n\n{why}", olo_kit::tr!("“{}” couldn’t be written.", style::one_line(name)))
}

/// Alert text shown when a name chosen in Save As couldn't be written
/// because the window was busy with the document's file. It names
/// nothing to do in the window, which a Close that followed the writer
/// can have closed before the alert is read.
fn not_saved_while_busy_said(name: &str) -> String {
    let why = olo_kit::words::tr("StyledEdit was still reading, saving or exporting the document, so the copy wasn’t saved.");
    save_alert(name, why)
}

/// Alert text shown when a name chosen in Save As reached a document
/// whose window had closed.
fn not_saved_closed_said(name: &str) -> String {
    let why = olo_kit::words::tr("The document closed before the copy could be saved.");
    save_alert(name, why)
}

/// Alert text shown when a name chosen in Save As reached a window
/// whose file couldn't be read and which waits to be closed. The read
/// that failed can be the first, with nothing in the window, or a later
/// one (Revert, a file changed on disk), with the text the window had
/// still in it. The sentence is true of both.
fn not_saved_unread_said(name: &str) -> String {
    let why = olo_kit::words::tr("The document’s file couldn’t be read, so the copy wasn’t saved.");
    save_alert(name, why)
}

/// What an Export panel says when its document's window is busy.
fn not_exported_said(name: &str) -> String {
    let why = olo_kit::words::tr("StyledEdit was still reading, saving or exporting the document, so nothing was exported.");
    export_alert(name, why)
}

fn not_exported_during_upgrade_said(name: &str) -> String {
    let why = olo_kit::words::tr("StyledEdit is about to restart for an upgrade, so nothing was exported. Export again after it restarts.");
    export_alert(name, why)
}

fn not_exported_closed_said(name: &str) -> String {
    let why = olo_kit::words::tr("The document closed before it could be exported.");
    export_alert(name, why)
}

/// Alert text shown when a name chosen in an Export panel reached a
/// window whose file couldn't be read, on the first read or a later
/// one. That window can still be open.
fn not_exported_unread_said(name: &str) -> String {
    let why = olo_kit::words::tr("The document’s file couldn’t be read, so nothing was exported.");
    export_alert(name, why)
}

/// Publish a complete export under the name the panel checked. A new
/// file needs a free name, and Replace applies only to the file shown.
fn write_export(path: &Path, replacing: Option<olo_kit::files::Identity>, bytes: &[u8]) -> Result<(), String> {
    use entry::Refused;
    let name = file_name(path);
    let failed = |e| saving::failure(path, &e, None);
    let Some(entry) = entry::Entry::open(path).map_err(failed)? else { return Err(dangling_said(&name)) };
    let mut sealed = None;
    let mut write = || -> Result<entry::Saved, Refused> {
        let mode = if let Some(asked) = replacing {
            if entry.look()? != entry::Held::File(asked) {
                return Err(Refused::Changed { kept: None });
            }
            if !entry.writable() {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into());
            }
            entry.mode()?
        } else {
            None
        };
        let mut draft = entry.draft(if replacing.is_some() { 0o600 } else { 0o666 })?;
        draft.write(bytes)?;
        sealed = Some((draft.path(), draft.seal(mode)?));
        match replacing {
            Some(asked) => entry.replace(draft, &asked, &entry::System),
            None => entry.put_new(draft, &entry::System),
        }
    };
    write().map(|_| ()).map_err(|why| match why {
        Refused::Failed { error, .. } => saving::failure(path, &error, sealed),
        Refused::NoSafeNew => olo_kit::tr!("New files can’t be saved in “{}” without the risk of replacing another file.", file_name(entry.folder())),
        Refused::Unfinished { displaced, back, .. } => {
            let elsewhere = saving::elsewhere(&entry, path.parent().unwrap_or(path));
            unfinished_said(&name, &displaced.to_string_lossy(), back, elsewhere.as_deref())
        }
        _ => olo_kit::tr!("“{}” changed outside this window.", name),
    })
}

/// A worker the tests hold before it touches the file waits for their
/// word, or for them to give up (no test waits this long).
#[cfg(test)]
fn wait_for_test(held: Option<std::sync::mpsc::Receiver<()>>) {
    if let Some(held) = held {
        let _ = held.recv_timeout(std::time::Duration::from_secs(75));
    }
}

/// After a save that couldn't keep the header and footer of the
/// document named `name` beside its file: its disk keeps no attributes,
/// or they are `too_long` to be kept beside any file (design ruling on
/// finding 12).
fn page_not_kept_said(name: &str, too_long: bool) -> String {
    let why = match too_long {
        true => olo_kit::tr!(
            "A part of them is longer than 120 characters, so they can’t be kept with “{}”. The text was saved, and the header and footer stay in this window. To keep them, shorten that part in Header & Footer or save the document as Rich Text.",
            name
        ),
        false => olo_kit::tr!(
            "This disk can’t keep them with “{}”. The text was saved, and the header and footer stay in this window. To keep them, save the document as Rich Text or on another disk.",
            name
        ),
    };
    format!("{}\n\n{why}", olo_kit::words::tr("The header and footer weren’t saved"))
}

/// Why a save as Rich Text wrote nothing: the pictures named couldn't
/// be read.
fn pictures_unread_said(unread: &[String]) -> String {
    match unread {
        [one] if !one.is_empty() => olo_kit::tr!("The picture “{}” can’t be read. Put its file back or remove it from the document, then save again.", one),
        many => olo_kit::words::count(
            many.len() as u64,
            "1 picture in this document can’t be read. Put its file back or remove it from the document, then save again.",
            "{n} pictures in this document can’t be read. Put their files back or remove them from the document, then save again.",
        ),
    }
}

/// Explain common read failures in the document's language. Keep a
/// format reader's own explanation for errors specific to that format.
fn reason(e: &std::io::Error) -> String {
    use olo_kit::words::tr;
    use std::io::ErrorKind;
    if let Some(pictures::NotStored(e)) = e.get_ref().and_then(|e| e.downcast_ref::<pictures::NotStored>()) {
        return match e.kind() {
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded => tr("Its pictures couldn’t be stored. Free some space in your home folder, then open it again.").to_owned(),
            _ => olo_kit::tr!("Its pictures couldn’t be stored. {}", picture_storage_reason(e)),
        };
    }
    match e.kind() {
        ErrorKind::PermissionDenied => tr("You don’t have permission to read this file.").to_owned(),
        ErrorKind::NotFound => tr("The file is no longer in that folder.").to_owned(),
        ErrorKind::IsADirectory => tr("This is a folder.").to_owned(),
        ErrorKind::FileTooLarge => tr("The file is too large.").to_owned(),
        _ if e.raw_os_error() == Some(libc::ENXIO) => tr("StyledEdit can only open regular files.").to_owned(),
        _ if e.raw_os_error() == Some(libc::EIO) => tr("The computer couldn’t read or write the file.").to_owned(),
        _ if e.to_string() == olo_richtext::NOT_RTF => tr("This isn’t an RTF document.").to_owned(),
        _ => system_reason(e),
    }
}

fn picture_storage_reason(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem | ErrorKind::IsADirectory | ErrorKind::NotADirectory | ErrorKind::AlreadyExists => {
            olo_kit::words::tr("The folder can’t be written to.").to_owned()
        }
        _ => system_reason(error),
    }
}

fn system_reason(error: &std::io::Error) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(_) => olo_kit::tr!("{}.", olo_kit::files::system_reason(&text)),
        None => text,
    }
}

/// What a window says when the styles its file stores can't be read.
fn styles_unreadable_said(name: &str) -> String {
    format!(
        "{}\n\n{}",
        olo_kit::tr!("The styles of “{}” couldn’t be read.", name),
        olo_kit::words::tr("They are incomplete or damaged, so the document is shown as plain text and can’t be changed here. To work on it, choose File ▸ Save As… and save a copy.")
    )
}

/// What the document's window does with its file, its panels and its
/// tool windows.
impl DocView {
    /// A message to the window ([`View::message`]).
    fn handle(&mut self, message: DocMsg, cx: &mut Cx<Self>) {
        match message {
            DocMsg::Loaded(path, read_at, result) => {
                self.loaded(path, read_at, result, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            DocMsg::Saved(generation, path, outcome) => {
                self.saved(generation, path, *outcome, cx);
                #[cfg(test)]
                {
                    if let Some(tell) = self.saved_tell.take() {
                        let _ = tell.send(());
                    }
                    self.tell_rest();
                }
            }
            DocMsg::Styles(path, looked_at, looked) => {
                self.styles_looked_at(path, looked_at, looked, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            DocMsg::Stamped(path, number, purpose, now) => {
                self.stamped(path, number, purpose, now, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            DocMsg::Keeps(document, k) => {
                self.keeps_known(document, *k, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            // (The folder is in the panel's state already, written by
            // its looper as the panel went there: the notes follow it.)
            DocMsg::PanelFolder => self.send_notes(),
            DocMsg::OnDisk(paths) => {
                if self.path.as_ref().is_some_and(|p| paths.contains(p)) {
                    // A pending check can be stale even when unsaved
                    // work prevents an ordinary read of the file.
                    if self.loading() || self.checking_styles {
                        self.stamps += 1;
                    }
                    self.read_again_if_changed(cx);
                }
            }
            DocMsg::PicturePasteFailed(document, e) => {
                if document != self.documents || !self.mode.is_styled() {
                    return;
                }
                let why = match e.kind() {
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => {
                        olo_kit::words::tr("StyledEdit couldn’t store the picture. Free some space in your home folder, then paste again.").to_owned()
                    }
                    _ => olo_kit::tr!("StyledEdit couldn’t store the picture. {}.", picture_storage_reason(&e).trim_end_matches('.')),
                };
                self.error(format!("{}\n\n{why}", olo_kit::words::tr("The picture couldn’t be pasted.")), cx);
            }
            DocMsg::Picture(document, path, size, text, decoded) => {
                if !self.editable() || !self.mode.is_styled() || document != self.documents {
                    return;
                }
                let Some(size) = size else {
                    // (Pasted with its text: the text goes in instead, as
                    // a Paste of it would put it. An empty text is none,
                    // and the alert says why nothing went in.)
                    if let Some(text) = text {
                        if !text.is_empty() {
                            return editor::paste_read(self, 0, ClipboardItem::new_string(text), cx);
                        }
                        return self.error(olo_kit::words::tr("StyledEdit couldn’t read the picture on the clipboard.").to_owned(), cx);
                    }
                    return self.error(olo_kit::tr!("“{}” isn’t a picture StyledEdit can read.", file_name(&path)), cx);
                };
                if let Some(image) = decoded {
                    self.pictures.borrow_mut().loaded(pictures::Loaded(path.clone(), Ok((image, size))));
                    self.doc.name_next(Some("Paste"));
                }
                let (width, height) = pictures::fit(size, PICTURE_ROOM.0, PICTURE_ROOM.1);
                let alt = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let sel = self.bytes();
                let pic = doc::Picture { path, width, height, alt };
                let change = self.doc.insert_picture(sel.clone(), pic, sel.clone());
                let after = sel.start + editor::PICTURE.len_utf8();
                self.changed(change, after..after);
                cx.invalidate();
            }
            DocMsg::PictureLoaded(l) => {
                self.pictures.borrow_mut().loaded(l);
                self.editor.relayout();
                cx.invalidate();
            }
            DocMsg::Exported(path, result, _guard) => self.exported(path, result, cx),
            DocMsg::Printed(title, result) => {
                if let Err(e) = result {
                    self.file_work_error(print_alert(&title, &e), Some(cx));
                }
            }
            DocMsg::Answered(id) => {
                // Only the answer of the panel that woke the window, so
                // each answer keeps its place in the window's queue.
                let Some(at) = self.panels.iter().position(|panel| panel.id == id) else { return };
                match self.panels.remove(at).answer.take() {
                    Some(Asked::File(purpose, path)) => self.chosen(purpose, path, cx),
                    Some(Asked::Export(format, path, replacing, hold)) => self.export(path, format, replacing, hold, cx),
                    Some(Asked::Save(chose)) => self.save_answered(chose, cx),
                    Some(Asked::Print(target, choice)) => self.print_chosen(target, choice, cx),
                    None => {}
                }
            }
            DocMsg::Count { act, round } => self.count(act, round),
            DocMsg::AskOne { act, round, leaving } => self.ask_one(act, round, leaving, cx),
            DocMsg::PutAway => self.put_away(cx),
            DocMsg::Forward => self.forward(cx),
            DocMsg::Watch(at) => self.watch(at),
            DocMsg::SaveRow { act, round, report, plan } => self.save_row(act, round, report, *plan, cx),
            DocMsg::RowDone { act, round, generation, path, new, end, report } => {
                self.row_done(act, round, generation, path, new, end, *report, cx);
                #[cfg(test)]
                self.tell_rest();
            }
            DocMsg::CloseIf(close) => self.close_if(close, cx),
            DocMsg::ActOver { front } => self.act_over(front, cx),
            DocMsg::Close => cx.close_window(),
            DocMsg::Again(respell) => {
                if respell {
                    self.editor.respell();
                }
                cx.invalidate();
            }
        }
    }

    fn error(&self, message: String, cx: &mut Cx<Self>) {
        let _ = open_alert(cx, "StyledEdit", "warning", &message, &["OK"], |_, _| {});
    }

    /// The file alert stays open through the Quit under way when it appeared.
    fn file_work_error(&self, message: String, owner: Option<&mut Cx<Self>>) {
        let quit = self.shared.quitting.load(Ordering::Acquire);
        if quit == 0
            && let Some(cx) = owner
        {
            return self.error(message, cx);
        }
        file_alert(quit, &message, || {});
    }

    /// `path` as the app read it for this window before it opened it
    /// (`Hub::import`): shown as this window's own read would show it.
    fn read_as_itself(&mut self, path: PathBuf, read_at: Stamp, loaded: std::io::Result<Box<doc::Loaded>>, cx: &mut Cx<Self>) {
        self.stamps += 1;
        self.work = Work::Reading(path.clone());
        self.check_watch();
        if loaded.is_err() {
            self.rich = true;
        }
        self.loaded(path, read_at, loaded, cx);
    }

    /// Reads `path` (on a worker) as this window's document.
    fn load(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        // One reader, and none beside a writer. A read asked for while
        // one is under way (Revert, confirmed twice) is served by it,
        // and it reads again if the file has changed since it began.
        if self.work != Work::Idle {
            return;
        }
        // (A change waiting is read with the rest, and a stamp out for it
        // no longer counts.)
        self.change_waits = None;
        self.stamps += 1;
        self.work = Work::Reading(path.clone());
        self.check_watch();
        // (Read whole, the file says how its styles are. An answer still
        // on its way about them is for the document this one replaces.)
        self.checking_styles = false;
        cx.invalidate();
        let to = cx.messenger();
        #[cfg(test)]
        let (held, reply) = (self.held.take(), self.read_reply.take());
        std::thread::spawn(move || {
            #[cfg(test)]
            wait_for_test(held);
            // (The stamp first: a change made while the file is read,
            // or after, then shows as another. A file that can't be
            // looked at isn't read: nothing read from it could be told
            // from a later version.)
            let (read_at, r) = match look(&path) {
                Ok(seen) => (seen, doc::load(&path).map(Box::new)),
                Err(e) => (Stamp::Unseen, Err(e)),
            };
            #[cfg(test)]
            if let Some((read, release)) = reply {
                let _ = read.send(());
                wait_for_test(Some(release));
            }
            to.send(DocMsg::Loaded(path, read_at, r));
        });
    }

    /// Check for a new version even with unsaved edits. Undo can still
    /// reach the revision that used to match the file. An open Save
    /// panel keeps its document until the save ends.
    fn read_again_if_changed(&mut self, cx: &mut Cx<Self>) {
        if self.path.is_none() || self.doc.saved_revision.is_none() {
            return;
        }
        self.change_waits.get_or_insert(FileChange::Follow);
        self.stamp_if_waiting(cx);
    }

    /// The file at `path` read again if it is there with another stamp
    /// (`now`) than what the window shows. (Gone, the window keeps what
    /// it shows: a save makes the file again. One that can't be looked
    /// at equals nothing, so it is read, and that read says it couldn't
    /// be opened.)
    fn read_again_if_stamped(&mut self, path: PathBuf, now: Stamp, cx: &mut Cx<Self>) {
        if now == Stamp::Missing || now == self.on_disk {
            return;
        }
        self.restore = Some((self.editor.selection(), self.editor.view(), false));
        // (A header and footer only this window has stay through the
        // read, unless the file has its own by now, as after a reload.)
        if self.page_only_here
            && let Some(page) = &self.doc.page
        {
            self.page_to_restore = Some(page.clone());
        }
        self.load(path, cx);
    }

    /// Keep the window in its pending read or style check through the
    /// last look. A change while that look was out needs another one.
    fn stamped(&mut self, path: PathBuf, number: u64, purpose: StampFor, now: std::io::Result<Stamp>, cx: &mut Cx<Self>) {
        match purpose {
            StampFor::Change(document) => self.change_stamped(path, document, number, now.unwrap_or(Stamp::Unseen), cx),
            _ if self.path.as_ref() != Some(&path) => {}
            StampFor::Missing(_) if !self.loading() => {}
            StampFor::Styles(..) if !self.checking_styles => {}
            pending if number != self.stamps => self.take_stamp(path, pending, cx),
            StampFor::Missing(read_at) => {
                self.missing_checked(path, read_at, now, cx);
                self.next_alert(cx);
            }
            StampFor::Styles(looked_at, looked) => self.styles_checked(path, looked_at, looked, now, cx),
        }
    }

    /// Only the latest check of this document can trigger a reload or
    /// invalidate the saved revision. A newer notification, read or save
    /// makes the worker's answer stale.
    fn change_stamped(&mut self, path: PathBuf, document: u64, number: u64, now: Stamp, cx: &mut Cx<Self>) {
        if self.stamping != Some(number) {
            return;
        }
        self.stamping = None;
        if number != self.stamps {
            return self.stamp_if_waiting(cx);
        }
        if self.path.as_ref() != Some(&path) || document != self.documents {
            return;
        }
        // A save or export may have started while the stamp was out.
        if self.work != Work::Idle || self.saving.is_some() {
            return;
        }
        let Some(change) = self.change_waits.take() else { return };
        if matches!(change, FileChange::KeepEdits) || self.doc.edited() || self.doc.redo_name().is_some() {
            // Reloading would discard the draft or its Redo step. The old
            // revision no longer matches the file. Keep the identity we read
            // so Save still asks before replacing the newer version.
            if matches!(now, Stamp::There(id, _) if Some(id) != self.identity) {
                self.doc.saved_revision = None;
                self.check_watch();
                cx.invalidate();
            }
            return;
        }
        self.read_again_if_stamped(path, now, cx);
    }

    /// A read's answer, then an alert that waited for the read to end.
    fn loaded(&mut self, path: PathBuf, read_at: Stamp, result: std::io::Result<Box<doc::Loaded>>, cx: &mut Cx<Self>) {
        self.read_answered(path, read_at, result, cx);
        self.next_alert(cx);
    }

    fn read_answered(&mut self, path: PathBuf, read_at: Stamp, result: std::io::Result<Box<doc::Loaded>>, cx: &mut Cx<Self>) {
        // (The answer of the read that is under way, and of no other.)
        if self.work != Work::Reading(path.clone()) || self.path.as_ref() != Some(&path) {
            return;
        }
        if result.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            return self.take_stamp(path, StampFor::Missing(read_at), cx);
        }
        self.work = Work::Idle;
        cx.invalidate();
        match result {
            Ok(l) => {
                // How it shows: by its kind (Markdown and code as they
                // were, when it's read again). A file with a Rich Text
                // name is Rich Text, whatever another program put there.
                // An old document opens styled, as a save treats it: one
                // with only an alignment too (design ruling on finding 8).
                let styled = l.legacy || doc::is_rich_text(&path);
                self.mode = match (std::mem::replace(&mut self.mode, Mode::Styled), Mode::for_file(&path, &l.text, styled)) {
                    (Mode::Markdown(old), Mode::Markdown(_)) => Mode::Markdown(markdown::Look::new(old.source)),
                    (Mode::Code { code, .. }, _) if !styled => Mode::code(code.language(), &l.text),
                    (_, m) => m,
                };
                let mut doc = Doc::with_paras(l.text, l.runs, l.paras);
                doc.align = l.align;
                doc.wrap = l.wrap;
                doc.page = l.page;
                // (Restored after an upgrade with a header and footer its
                // file couldn't keep: they are back, if it has none.)
                self.page_only_here = false;
                if let Some(page) = self.page_to_restore.take()
                    && doc.page.is_none()
                {
                    doc.page = Some(page);
                    self.page_only_here = true;
                }
                let (select, view, old_offsets) = self.restore.take().unwrap_or_default();
                self.utf8_bom = l.utf8_bom;
                self.restore_view(doc, select, view, old_offsets);
                self.latin1 = l.latin1;
                self.read_only = l.read_only;
                self.real_folder = l.entry.as_deref().and_then(Path::parent).map(Path::to_path_buf);
                self.identity = l.identity;
                // (Only a mark that stands says StyledEdit wrote it.)
                self.unmarked = doc::is_rich_text(&path) && l.marked != Some(true);
                self.own_entry = l.entry.clone();
                self.known = l.identity.zip(l.entry.clone());
                // (Styles that can't be read count as old, as a restored
                // window's do: what is left of them is kept by a save.)
                self.legacy = Some(l.legacy || l.styles_unreadable);
                self.look_failed = false;
                self.unread = false;
                // A Rich Text file read as it is (Save proposes its own
                // name, and the Language menu calls it Rich Text).
                if self.mode.is_styled() && doc::is_rich_text(&path) {
                    self.rich = true;
                }
                // The stamp of what was read, not of the file as it is
                // by now: a change since (changes during a read aren't
                // told) is another version, read next.
                self.on_disk = read_at;
                self.set_styles_unreadable(l.styles_unreadable, cx);
                self.read_again_if_changed(cx);
                // A header and footer with the alert about them still to
                // say, kept through the read: said now if they came back
                // with a reload (E5), else still owed (the act's end, or
                // the next Close, says it). Read without them (the file
                // has its own by now), not at all.
                if self.page_alert.is_some() {
                    match (self.page_only_here, std::mem::take(&mut self.say_page_when_read)) {
                        (false, _) => self.page_alert = None,
                        (true, true) => self.act_over(false, cx),
                        (true, false) => {}
                    }
                }
            }
            Err(e) => self.cant_read(&path, read_at, &e, cx),
        }
    }

    fn missing_checked(&mut self, path: PathBuf, read_at: Stamp, now: std::io::Result<Stamp>, cx: &mut Cx<Self>) {
        self.work = Work::Idle;
        cx.invalidate();
        match now {
            // Still nothing: a new file, made on the first save.
            // (Nothing is left then of styles that couldn't be
            // read: a window restored over a file that has gone
            // doesn't go on saying so.)
            Ok(Stamp::Missing) => {
                self.on_disk = Stamp::Missing;
                if std::mem::take(&mut self.styles_unreadable) {
                    self.read_only = false;
                }
                // (A header and footer the read was to take back are
                // all there is of them: the window keeps them, and a
                // reload's alert about them is said.)
                if let Some(page) = self.page_to_restore.take() {
                    self.doc.page = Some(page);
                    self.page_only_here = true;
                    cx.invalidate();
                }
                if std::mem::take(&mut self.say_page_when_read) {
                    self.act_over(false, cx);
                }
            }
            // A file is there by now, put there while the answer
            // was on its way (when changes aren't followed): that
            // file is read. (Straight away, whatever the window
            // holds: the read was asked for, and nothing could be
            // typed since.)
            Ok(_) => self.load(path, cx),
            Err(e) => self.cant_read(&path, read_at, &e, cx),
        }
    }

    /// A failed read closes a window that has nothing to show. Keep an
    /// existing document or a restored header and footer, and withdraw
    /// permission to overwrite the file. The read error comes before
    /// any alert about the header and footer.
    fn cant_read(&mut self, path: &Path, read_at: Stamp, e: &std::io::Error, cx: &mut Cx<Self>) {
        if !self.has_document && !self.doc.edited() && !self.page_only_here && self.page_to_restore.is_none() && self.page_alert.is_none() {
            return self.cant_open(path, e);
        }
        self.has_document = true;
        if let Some(page) = self.page_to_restore.take() {
            self.doc.page = Some(page);
        }
        self.page_only_here = self.doc.page.is_some();
        self.restore = None;
        self.unread = true;
        self.identity = None;
        self.known = None;
        self.own_entry = None;
        // (What was there when it was read: a change since is read next.)
        self.on_disk = read_at;
        cx.invalidate();
        // (One already up says this too.)
        if !self.read_error_up {
            let title = olo_kit::tr!("“{}” couldn’t be read again.", style::one_line(&file_name(path)));
            self.read_error_waits = Some(format!("{title}\n\n{}", reason(e)));
        }
        if std::mem::take(&mut self.say_page_when_read) {
            self.page_alert_waits = true;
        }
        // (A change told while it was being read is looked at now.)
        self.stamp_if_waiting(cx);
    }

    /// The window's next alert, if none is up and no read is under way:
    /// a read's error first, then the alert about the header and footer.
    /// (One that can't be opened gives way to the next.)
    pub(crate) fn next_alert(&mut self, cx: &mut Cx<Self>) {
        if self.read_error_up || self.page_alert_up || matches!(self.work, Work::Reading(_)) {
            return;
        }
        if let Some(said) = self.read_error_waits.take() {
            // Quit may close a clean window as soon as the reader
            // answers. Keep its error open until the person sees it.
            // A pending page alert keeps the window itself open.
            let quit = self.shared.quitting.load(Ordering::Acquire);
            if quit != 0 && !self.doc.edited() && self.page_alert.is_none() {
                return file_alert(quit, &said, || {});
            }
            let doc = cx.view_ref();
            self.read_error_up = open_alert(cx, "StyledEdit", "warning", &said, &["OK"], move |_, cx| doc.update(cx, |d, cx| d.alert_put_away(cx))).is_some();
            if self.read_error_up {
                return;
            }
        }
        if std::mem::take(&mut self.page_alert_waits) {
            self.say_page_alert(cx);
        }
    }

    /// The window's alert that was up is put away (only one is up): the
    /// next one that waits comes.
    pub(crate) fn alert_put_away(&mut self, cx: &mut Cx<Self>) {
        self.read_error_up = false;
        self.page_alert_up = false;
        self.next_alert(cx);
    }

    /// The file couldn't be opened (a folder on the way that can't be
    /// searched, a file that can't be read), which is not a file that
    /// isn't there: the window says so and closes. What it shows isn't
    /// the file, so until it has closed nothing here can be changed or
    /// written to it.
    fn cant_open(&mut self, path: &Path, e: &std::io::Error) {
        // The app closes the window on a later turn. Until then, start no
        // reader or writer; a name chosen in an already-open Save As or
        // Export panel is refused with an alert that says the file
        // couldn't be read.
        self.work = Work::Closing;
        self.read_only = true;
        let title = olo_kit::tr!("“{}” couldn’t be opened.", style::one_line(&file_name(path)));
        to_hub(ToHub::Failed(self.id, format!("{title}\n\n{}", reason(e))));
    }

    /// The file's stored styles can't be read (or, false, can): the
    /// document can't be changed here while they can't, and the window
    /// says why, once. Whichever way the document came in: opened, read
    /// again after another program wrote its file, or restored.
    fn set_styles_unreadable(&mut self, unreadable: bool, cx: &mut Cx<Self>) {
        let was = std::mem::replace(&mut self.styles_unreadable, unreadable);
        if unreadable {
            self.read_only = true;
        }
        cx.invalidate();
        if unreadable && !was {
            let name = self.path.as_deref().map(file_name).unwrap_or_default();
            self.error(styles_unreadable_said(&name), cx);
        }
    }

    /// A restored window's file was looked at: `looked` is what its
    /// styles were when the file was as `looked_at` says.
    fn styles_looked_at(&mut self, path: PathBuf, looked_at: Stamp, looked: std::io::Result<doc::Seen>, cx: &mut Cx<Self>) {
        if !self.checking_styles || self.path.as_ref() != Some(&path) {
            return;
        }
        self.take_stamp(path, StampFor::Styles(looked_at, looked), cx);
    }

    fn styles_checked(&mut self, path: PathBuf, looked_at: Stamp, looked: std::io::Result<doc::Seen>, now: std::io::Result<Stamp>, cx: &mut Cx<Self>) {
        let looked = match now {
            Ok(now) if now == looked_at => looked,
            // The file has changed since: its styles are looked at
            // again. The window stays as it is meanwhile, its text
            // untouched and its Save asking where.
            Ok(_) => return self.check_styles(cx),
            // It can't be looked at now, so the answer can't be
            // checked: as for a look that failed.
            Err(e) => Err(e),
        };
        self.checking_styles = false;
        match looked {
            // The look counts only when it looked at the window's own
            // file: the entry and the file it knows, where it knows them.
            // Another file there tells it nothing of its own.
            Ok(seen) if self.own_entry.as_ref().is_some_and(|own| seen.entry.as_ref() != Some(own)) || self.identity.is_some_and(|known| seen.identity != Some(known)) => {}
            Ok(doc::Seen { unreadable, legacy, identity, entry }) => {
                // (Such a window is read-only for its styles alone:
                // readable now, it can be changed again.)
                if self.styles_unreadable && !unreadable {
                    self.read_only = false;
                }
                // Whether its file is an old document, known now (it
                // counted as one till now: a Save panel open keeps the
                // original no longer, if it isn't). One known to be old
                // stays so until this window saves. Nothing else of the
                // window changes: a window in Markdown stays in Markdown
                // (design ruling on point D).
                self.legacy = Some(legacy || self.legacy == Some(true));
                // A window restored from a build that kept no entry or
                // identity takes them from the file looked at, together,
                // the identity unless it is Rich Text that isn't old.
                // This protects an original kept beside the new file from
                // changes made from now on. A look never establishes which
                // file the window read (`known`).
                // (Not one whose file couldn't be read: the file looked at
                // may not be the one it showed.)
                if self.own_entry.is_none() && !self.unread {
                    self.own_entry = entry;
                }
                // (An old document at a Rich Text name is replaced with its
                // original kept: it takes the identity too.)
                if self.identity.is_none() && !self.unread && (!doc::is_rich_text(&path) || self.legacy == Some(true)) {
                    self.identity = identity;
                }
                let (own, file) = (self.own_unheld(), self.own_file());
                if let Some(s) = &self.saving {
                    let mut state = lock(&s.state);
                    (state.own, state.file) = (own, file);
                }
                self.set_styles_unreadable(unreadable, cx);
            }
            // The file is there and couldn't be looked at, so nothing
            // says its styles can be read. The window treats it as a
            // file it may not write, keeps what it knew of the styles,
            // and never replaces it (`unread_said`).
            Err(_) => {
                self.read_only = true;
                self.look_failed = true;
                if let Some(s) = &self.saving {
                    lock(&s.state).unread = true;
                }
                cx.invalidate();
            }
        }
    }

    /// Tells the tests waiting on this window's workers, once the last
    /// has answered: no file is being read, no styles are being looked
    /// at and no save is under way.
    #[cfg(test)]
    fn tell_rest(&mut self) {
        if !(self.loading() || self.checking_styles || self.stamping.is_some() || self.writing() || self.keeps_asked.is_some()) {
            for waiting in self.at_rest.drain(..) {
                let _ = waiting.send(());
            }
        }
    }

    /// Looks at the styles this window's file stores (on a worker), for
    /// a window restored with unsaved changes.
    fn check_styles(&mut self, cx: &mut Cx<Self>) {
        let Some(path) = self.path.clone() else { return };
        self.checking_styles = true;
        let to = cx.messenger();
        std::thread::spawn(move || {
            // (The stamp first, as a read takes it.)
            let (looked_at, looked) = match look(&path) {
                Ok(seen) => (seen, doc::styles_seen(&path)),
                Err(e) => (Stamp::Unseen, Err(e)),
            };
            to.send(DocMsg::Styles(path, looked_at, looked));
        });
    }

    /// Write the document to `to` (its own file when None, or ask where):
    /// a name given as a Save panel's answer would give it.
    fn save(&mut self, to: Option<PathBuf>, after: After, cx: &mut Cx<Self>) {
        self.saves += 1;
        let Some(path) = to else { return self.save_own(after, cx) };
        let format = self.mode.is_styled().then(|| keeps::Saved::of_name(&path).unwrap_or(keeps::Saved::Plain));
        let dir = path.parent().map_or_else(home, Path::to_path_buf);
        // (What is there is looked at by the save, on its worker.)
        let chose = Chose { path, dir, format, replacing: None, card: None, again: false, note: None, size: None, given: true };
        self.save_chosen(chose, after, cx);
    }

    /// Save, to the window's own file when that can keep the document;
    /// else the Save panel, saying why (part 4 of the file-attributes
    /// design).
    fn save_own(&mut self, after: After, cx: &mut Cx<Self>) {
        // The existing panel already owns this save and what follows
        // it. Cancel or refusal then ends that request.
        if matches!(self.work, Work::Idle | Work::Exporting { .. })
            && let Some(s) = &mut self.saving
        {
            if after != After::Nothing {
                s.after = after;
            }
            olo_kit::raise(s.window.as_ref());
            return;
        }
        // One writer at a time, and none beside a reader.
        let save_at = matches!(self.work, Work::Exporting { .. }).then(|| self.token());
        match &mut self.work {
            Work::Idle => {}
            // A Save beside a writer leaves what was to follow it
            // (closing, reverting) with that writer, whose answer asks
            // again when the document has changed since.
            Work::Writing { .. } => {
                self.writer_takes(after);
                return;
            }
            Work::Exporting { follow, .. } => {
                follow.save = save_at;
                if follow.after != After::Close {
                    follow.after = after;
                }
                return;
            }
            // Nothing is written while the file is being read, or once
            // it couldn't be opened.
            Work::Reading(_) | Work::Closing => return,
        }
        // A file it couldn't read: the panel, saying StyledEdit can't
        // tell whether it changed.
        if self.unread {
            return self.save_panel(after, Why::Changed, None, cx);
        }
        // Its own file, unless it may not be written: a read-only one,
        // or one whose styles a restored window hasn't looked at yet.
        // Then it asks where, and what was to follow goes with the
        // panel's answer.
        let Some(path) = self.path.clone().filter(|_| !self.read_only && !self.checking_styles) else {
            return self.save_panel(after, Why::Asked, None, cx);
        };
        let styled = self.mode.is_styled();
        // A Rich Text file: replaced only while it is still the file
        // this window read or last wrote (road b, with that file). (An
        // old document at a Rich Text name keeps its original, and so
        // does one not known not to be old: below.)
        if styled && doc::is_rich_text(&path) && !self.old() {
            // (Another program's Rich Text, or StyledEdit's changed since
            // it wrote it: the panel, saying so, case 4c.)
            if self.unmarked {
                return self.save_panel(after, Why::Changed, None, cx);
            }
            let dir = path.parent().map_or_else(home, Path::to_path_buf);
            let mine = self.own_file().map(|file| saving::Mine { file, read: self.identity, confirmed: false });
            let job = saving::Job {
                path: path.clone(),
                dir,
                format: keeps::Saved::Rich,
                road: if self.on_disk == Stamp::Missing && !self.has_document && self.known.is_none() { saving::Road::New } else { saving::Road::Current(self.known.clone()) },
                own: None,
                mine,
                styled: true,
                shown: None,
                page_may_go: true,
                unread: self.look_failed,
            };
            return self.write(path, job, after, cx);
        }
        // An old document, or a plain file given styles: its file can't
        // keep them. (An old file under a window showing its source: the
        // panel, saying nothing, design ruling on point D. A Rich Text
        // name not known not to be old: the panel, saying nothing too.)
        if self.own_unheld().is_some() {
            let why = if styled && self.own_unheld_named().is_some() { Why::Plain } else { Why::Asked };
            return self.save_panel(after, why, None, cx);
        }
        // (Text under a name StyledEdit opens as another kind of document,
        // as an older build could leave it, in any mode: the panel opens on
        // that name, Plain Text chosen in the styled editor, and its check
        // refuses the name as Save As would, proposing one of the
        // document's own kind. What the styled editor writes here is text,
        // so its name ends in .txt. Rich Text under a Rich Text name was
        // written above.)
        let extension = if styled { "txt" } else { self.text_extension() };
        if text_name_refused(&path, extension).is_some() {
            return self.save_panel(after, Why::Asked, Some(Again::Text), cx);
        }
        // Source code, Markdown and words alone: their text, in place.
        let text = saving::file_text(self.doc.text(), self.utf8_bom);
        let (wrap, page, generation) = (self.doc.wrap, self.doc.page.clone(), self.doc.generation);
        if !self.start_writing(path.clone(), generation, after, cx) {
            return;
        }
        let to = cx.messenger();
        let known = self.known.clone();
        #[cfg(test)]
        let (held, injected) = (self.held.take(), self.calls.take());
        std::thread::spawn(move || {
            #[cfg(test)]
            wait_for_test(held);
            let calls: &dyn entry::Calls = &entry::System;
            #[cfg(test)]
            let calls = injected.as_deref().map_or(calls, |c| c as &dyn entry::Calls);
            let outcome = saving::save_text(&path, known.as_ref(), &text, wrap, page.as_ref(), calls);
            to.send(DocMsg::Saved(generation, path, Box::new(outcome)));
        });
    }

    fn start_writing(&mut self, to: PathBuf, generation: u64, after: After, cx: &mut Cx<Self>) -> bool {
        // Register the writer under the same lock that closes admission.
        {
            let writers = lock(&self.shared.saving);
            if self.shared.upgrading.load(Ordering::Relaxed) {
                drop(writers);
                if !matches!(after, After::Row(..)) {
                    let why = olo_kit::words::tr("StyledEdit is about to restart. Save again after it restarts.");
                    self.writer_error(save_alert(&file_name(&to), why), None);
                    self.save_ended(cx);
                }
                return false;
            }
            self.saving_said.store(true, Ordering::Relaxed);
        }
        self.work = Work::Writing { to, generation, revision: self.doc.revision_for_save(), after };
        self.check_watch();
        cx.invalidate();
        true
    }

    /// Its own file written whole by this window: a look that failed, or
    /// styles that couldn't be read, no longer keep it read-only.
    fn wrote_own_file(&mut self) {
        self.has_document = true;
        // (Its file is the one it wrote, whose mark stands.)
        self.unmarked = false;
        self.unread = false;
        if std::mem::take(&mut self.look_failed) | std::mem::take(&mut self.styles_unreadable) {
            self.read_only = false;
        }
    }

    /// The window's own file, whatever it holds: its entry as read or
    /// last written, else the name shown (`saving::Mine`).
    fn own_file(&self) -> Option<saving::Own> {
        match (&self.own_entry, &self.path) {
            (Some(real), _) => Some(saving::Own { path: real.clone(), real: true }),
            (None, Some(path)) => Some(saving::Own { path: path.clone(), real: false }),
            (None, None) => None,
        }
    }

    /// The window's own file, when it can't keep the document: an old
    /// document (as read, whatever its styles are now), or a plain file
    /// given styles. Saved to its own name, the file is replaced only
    /// with the original kept beside it (road c).
    ///
    /// A window showing its source whose file is old (restored so from a
    /// build that kept no answer, design ruling on point D) keeps its
    /// original the same way, and so does an old document at a Rich Text
    /// name: what makes it old is its file, not its name. A file not
    /// looked at yet counts as old at any name.
    fn own_unheld(&self) -> Option<saving::Own> {
        self.path.as_ref().filter(|path| self.old() || !doc::is_rich_text(path) && self.mode.is_styled() && !self.doc.is_plain())?;
        self.own_file()
    }

    /// `own_unheld`, as the Save panel's format and why it opens go by: a
    /// file at a Rich Text name not looked at yet is taken there for Rich
    /// Text. (Its original is kept all the same.)
    fn own_unheld_named(&self) -> Option<saving::Own> {
        self.own_unheld().filter(|_| self.legacy.is_some() || !self.path.as_deref().is_some_and(doc::is_rich_text))
    }

    /// The format a styled document's Save panel starts on (part 5).
    fn start_format(&self) -> keeps::Saved {
        use keeps::Saved;
        // New Rich Text, a Rich Text file, and a copy of a Word,
        // OpenDocument or Rich Text file.
        if self.rich {
            return Saved::Rich;
        }
        // An old document holding only words: its file's own format, by
        // its name (Markdown for a Markdown name, else Plain Text), under
        // its own name.
        if self.old_and_plain() {
            return match self.path.as_deref().is_some_and(markdown::is_markdown) {
                true => Saved::Markdown,
                false => Saved::Plain,
            };
        }
        // An old document, or a plain file given styles: Markdown when it
        // keeps everything.
        if self.own_unheld_named().is_some() {
            return match self.keeps_now() {
                Some(k) if k.lost(Saved::Markdown, false).is_none() => Saved::Markdown,
                _ => Saved::Rich,
            };
        }
        if !self.doc.is_plain() {
            return Saved::Rich;
        }
        self.path.as_deref().and_then(Saved::of_name).unwrap_or(Saved::Plain)
    }

    /// An old document (as read) whose window now holds only words: no
    /// styles, paragraph settings or alignment (design ruling on finding
    /// 14).
    fn old_and_plain(&self) -> bool {
        self.mode.is_styled() && self.old() && self.doc.is_plain() && self.own_unheld_named().is_some()
    }

    /// Whether its file is an old document, as far as is known: one not
    /// known yet (`legacy` None) counts as old, for a window with a file.
    /// A look that failed leaves `legacy` as it was, which a restored
    /// window may have kept as not old: `look_failed` guards that file
    /// (`own_unheld`'s callers and Save All's rows ask it too).
    fn old(&self) -> bool {
        self.legacy.unwrap_or(self.path.is_some())
    }

    /// Whether Document ▸ Language offers Markdown and the code
    /// languages: for a document with no styles to lose that isn't Rich
    /// Text, and, shown styled, isn't an old document before its save
    /// (design ruling B on finding 3: Markdown would lose what keeps its
    /// original).
    fn other_languages(&self) -> bool {
        (!self.mode.is_styled() || self.doc.is_plain() && !self.old()) && !self.is_rich_text_file()
    }

    /// Why the Save panel opens, said on it.
    fn why_said(&self, why: Why) -> Option<String> {
        match why {
            Why::Asked => None,
            Why::Plain if self.old_and_plain() => Some(olo_kit::tr!("“{}” still has the styles this document had when it was opened. Choose a format to save the document in.", self.title())),
            Why::Plain => Some(olo_kit::tr!("“{}” is a plain text file and can’t keep this document’s styles. Choose a format to save it in.", self.title())),
            // A window restored without a record of the file it read
            // can't tell whether it changed.
            Why::Changed if self.unread || self.known.is_none() => {
                Some(olo_kit::tr!("StyledEdit can’t tell whether “{}” changed outside this window. Save it under another name, or replace it.", self.title()))
            }
            Why::Changed => Some(olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", self.title())),
        }
    }

    /// What each format keeps of the document as it is now, if worked out.
    fn keeps_now(&self) -> Option<&keeps::Keeps> {
        self.keeps.as_deref().filter(|k| k.generation == self.doc.generation)
    }

    /// A new save's panel state: the window's own file and what each
    /// format keeps, as known now.
    fn new_saving(&self, after: After, why: Why) -> Saving {
        let keeps = self.keeps.clone().filter(|k| k.generation == self.doc.generation);
        Saving::new(after, why, self.own_unheld(), self.mode.is_styled(), keeps)
    }

    /// The Save panel's notes, one a format, for a folder where the header
    /// and footer couldn't be kept beside the file (`page_lost`) or not.
    fn notes_for(&self, page_lost: bool) -> Vec<(String, file_panel::Note)> {
        keeps::Saved::ALL
            .iter()
            .map(|&format| {
                let note = match self.keeps_now() {
                    Some(k) => k.note(format, page_lost),
                    None => keeps::checking(),
                };
                (format.id().to_owned(), note)
            })
            .collect()
    }

    /// The Save panel's notes to it, when it is open, with the folder
    /// they were worked out for.
    fn send_notes(&self) {
        let Some(s) = &self.saving else { return };
        // (The folder and what it lost read together: the notes are for
        // that folder.)
        let (dir, page_lost) = {
            let state = lock(&s.state);
            (state.dir.clone(), state.page_lost())
        };
        if let Some(window) = &s.window
            && let Some(dir) = dir
        {
            window.messenger().send(file_panel::PanelMsg::Notes(self.notes_for(page_lost), dir));
        }
    }

    /// While a Save panel with formats is open (or about to open), what
    /// each format keeps of the document is worked out on a worker, once
    /// a revision: the panel shows Checking (and holds Save) until the
    /// answer for the text it has comes.
    fn note_keeps(&mut self, cx: &mut Cx<Self>) {
        let Some(s) = &self.saving else { return };
        if !s.formats || (s.window.is_none() && !s.opening) {
            return;
        }
        let generation = self.doc.generation;
        if self.keeps_now().is_some() {
            return;
        }
        if self.noted != Some(generation) {
            self.noted = Some(generation);
            // (A plain file given styles, or an old one whose styles went,
            // is the file its question asks about from now on.)
            let own = self.own_unheld();
            if let Some(s) = &self.saving {
                lock(&s.state).own = own;
            }
            self.send_notes();
        }
        if self.keeps_asked.is_some() {
            return;
        }
        self.keeps_asked = Some(generation);
        let d = &*self;
        let (text, runs, paras, align, page) = (d.doc.text().to_owned(), d.doc.runs().to_vec(), d.doc.paras().to_vec(), d.doc.align, d.doc.page.clone());
        let (to, document) = (cx.messenger(), self.documents);
        std::thread::spawn(move || {
            let k = keeps::keeps(generation, &text, &runs, &paras, align, page.as_ref());
            to.send(DocMsg::Keeps(document, Box::new(k)));
        });
    }

    /// What each format keeps of document `document` (`documents`), as a
    /// worker worked it out.
    fn keeps_known(&mut self, document: u64, k: keeps::Keeps, cx: &mut Cx<Self>) {
        if document != self.documents {
            return;
        }
        self.keeps_asked = None;
        // (An answer for text the document no longer has is dropped: the
        // next is asked for.)
        if k.generation != self.doc.generation {
            return self.note_keeps(cx);
        }
        let k = Arc::new(k);
        self.keeps = Some(k.clone());
        let Some(s) = &mut self.saving else { return };
        lock(&s.state).keeps = Some(k);
        if std::mem::take(&mut s.opening) {
            let (after, why) = (s.after, s.why);
            return self.save_panel(after, why, None, cx);
        }
        // (Why it opened follows the document, as the notes do; where
        // Format stands doesn't move.)
        let said = self.saving.as_ref().filter(|s| s.said.is_some()).and_then(|s| self.why_said(s.why));
        if let Some(s) = &mut self.saving
            && let Some(window) = &s.window
            && s.said.is_some()
            && said != s.said
            && let Some(now) = said
        {
            window.messenger().send(file_panel::PanelMsg::Reason(file_panel::Reason::Says(now.clone().into())));
            s.said = Some(now);
        }
        self.send_notes();
    }

    /// The Save panel for this document's save (part 5): `why` it opens,
    /// and, after a save it answered was refused, how it opens again.
    fn save_panel(&mut self, after: After, why: Why, again: Option<Again>, cx: &mut Cx<Self>) {
        self.saves += 1;
        // (A new document's panel opens in the folder for new documents
        // as last read: read again for the next.)
        if self.path.is_none() && self.copied_from.is_none() {
            to_hub(ToHub::FolderAgain);
        }
        let styled = self.mode.is_styled();
        let saving = match self.saving.take() {
            // (Open: brought to the front with the keyboard, as it is.)
            Some(s) if s.window.is_some() => {
                olo_kit::raise(s.window.as_ref());
                self.saving = Some(s);
                return;
            }
            Some(s) => Saving { after, why, opening: false, ..s },
            None => self.new_saving(after, why),
        };
        self.saving = Some(saving);
        // Where it starts on Markdown when that keeps everything, it waits
        // for the answer.
        if styled && again.is_none() && self.own_unheld_named().is_some() && !self.old_and_plain() && self.keeps_now().is_none() {
            if let Some(s) = &mut self.saving {
                s.opening = true;
            }
            return self.note_keeps(cx);
        }
        let Some(s) = &mut self.saving else { return };
        let last = s.last.clone();
        let state = s.state.clone();
        let text = matches!(again, Some(Again::Text));
        let (dir, mut name, format) = match &last {
            Some(c) => (c.dir.clone(), c.path.file_name().unwrap_or_default().to_owned(), c.format),
            None => {
                let (dir, name) = self.proposed();
                let format = styled.then(|| if text { keeps::Saved::Plain } else { self.start_format() });
                (dir, format.map_or(name.clone(), |f| named_for(&name, f)), format)
            }
        };
        let said = self.why_said(why);
        let mut reason = said.clone().map(|r| file_panel::Reason::Says(r.into()));
        let mut check = false;
        match again {
            None | Some(Again::Same) => {}
            Some(Again::Reason(refused, next)) => {
                reason = Some(file_panel::Reason::Refused(refused.into()));
                if let Some(next) = next {
                    name = next;
                }
            }
            Some(Again::Check | Again::Text) => check = true,
        }
        // (The notes given the panel are for the folder it opens in, read
        // with what that folder lost; its check knows the window's own
        // file as it is now.)
        let page_lost = {
            let mut state = lock(&state);
            state.dir = Some(dir.clone());
            state.own = self.own_unheld();
            state.file = self.own_file();
            state.unread = self.look_failed;
            state.text_extension = (!styled).then(|| self.text_extension());
            state.page_lost()
        };
        let mut panel = FilePanel::save(dir, name);
        if check {
            panel = panel.checking_again();
        }
        let reason_given = reason.clone();
        if let Some(reason) = reason {
            panel = panel.reason(reason);
        }
        if let Some(format) = format {
            let order = keeps::Saved::ALL;
            // (In the person's language, as the notes are.)
            let choice = Choice {
                id: "format".into(),
                label: olo_kit::words::tr("Format:").into(),
                options: order.iter().map(|f| (f.id().to_owned(), olo_kit::words::tr(f.label()).to_owned())).collect(),
                value: format.id().into(),
            };
            let extensions = order
                .iter()
                .map(|f| file_panel::Extensions { option: f.id().into(), extensions: f.extensions().iter().map(|e| (*e).to_owned()).collect(), added: *f != keeps::Saved::Plain })
                .collect();
            let to = cx.messenger();
            let check_state = state.clone();
            let folder_state = state.clone();
            panel = panel.format(choice, extensions).notes(self.notes_for(page_lost)).check(move |path, choices| check_save(path, choices, &check_state)).on_change(move |dir, _| {
                // (Known at once to a Save pressed next, and told to the
                // window for its notes: as the panel shows it.)
                lock(&folder_state).dir = Some(dir.to_path_buf());
                to.send(DocMsg::PanelFolder);
            });
            self.noted = Some(self.doc.generation);
        } else {
            // (A window showing its source: a link to nothing refused,
            // and an old file's original kept, as a styled window's.)
            let check_state = state.clone();
            panel = panel.check(move |path, choices| check_save(path, choices, &check_state));
        }
        if let Some((w, h)) = last.as_ref().and_then(|c| c.size) {
            panel = panel.size(w, h);
        }
        let (id, answer, answered) = self.panel_answer(cx);
        let window = file_panel::show("Save As", panel, move |a| {
            let chose = match a.result {
                PanelResult::Chosen(path) => Some(Chose {
                    format: a.choices.iter().find(|c| c.id == "format").and_then(|c| keeps::Saved::of_id(&c.value)),
                    replacing: a.replacing,
                    card: a.card,
                    again: a.again,
                    note: a.note,
                    size: Some(a.size),
                    dir: a.dir,
                    path,
                    given: false,
                }),
                _ => None,
            };
            answered(Asked::Save(chose));
        });
        // (A refusal standing there isn't said over.)
        let said = said.filter(|_| matches!(reason_given, Some(file_panel::Reason::Says(_))));
        if let Some(s) = &mut self.saving {
            s.window = Some(window.clone());
            s.said = said;
        }
        self.panels.push(Panel { id, window: PanelWindow::File(window), answer });
        self.note_keeps(cx);
    }

    /// The Save panel's answer: a save, or (cancelled) none, and nothing
    /// of what was to follow it.
    fn save_answered(&mut self, chose: Option<Chose>, cx: &mut Cx<Self>) {
        let Some(s) = &mut self.saving else { return };
        s.window = None;
        let after = s.after;
        match chose {
            Some(chose) => self.save_chosen(chose, after, cx),
            None => self.save_ended(cx),
        }
    }

    /// After a canceled or failed save, check any change that arrived
    /// while the panel was open or the writer was running.
    fn save_ended(&mut self, cx: &mut Cx<Self>) {
        self.saving = None;
        self.stamp_if_waiting(cx);
        // (A Save for an act tells it the act ends.)
        self.act_if_ended();
    }

    /// Run one file check at a time. If another change arrives, discard
    /// the pending answer and check again when the worker finishes.
    fn stamp_if_waiting(&mut self, cx: &mut Cx<Self>) {
        if self.change_waits.is_none() {
            return;
        }
        if self.doc.edited() && !self.loading() {
            self.change_waits = Some(FileChange::KeepEdits);
        }
        if self.work != Work::Idle || self.saving.is_some() {
            return;
        }
        let Some(path) = self.path.clone() else { return };
        self.stamps += 1;
        if self.stamping.is_some() {
            return;
        }
        self.stamping = Some(self.stamps);
        self.take_stamp(path, StampFor::Change(self.documents), cx);
    }

    fn take_stamp(&mut self, path: PathBuf, purpose: StampFor, cx: &mut Cx<Self>) {
        let (to, number) = (cx.messenger(), self.stamps);
        #[cfg(test)]
        let (held, taken) = (self.held.take(), self.stamp_taken.take());
        std::thread::spawn(move || {
            let now = look(&path);
            #[cfg(test)]
            {
                if let Some(taken) = taken {
                    let _ = taken.send(());
                }
                wait_for_test(held);
            }
            to.send(DocMsg::Stamped(path, number, purpose, now));
        });
    }

    /// A save the Save panel answered: written by the road its answer
    /// gives, in the format it chose.
    fn save_chosen(&mut self, chose: Chose, after: After, cx: &mut Cx<Self>) {
        match &self.work {
            Work::Idle => {}
            // A name chosen in Save As once the file couldn't be read:
            // what the window holds isn't the file (nothing, or the text
            // from before a read that failed), so no copy is written,
            // and StyledEdit says the file couldn't be read.
            Work::Closing => {
                self.saving = None;
                return self.file_work_error(not_saved_unread_said(&file_name(&chose.path)), None);
            }
            // A name chosen in Save As while the window reads or writes
            // isn't written: what it holds is about to be replaced, or
            // a writer is out that could finish after this one. The
            // person pressed Save, so StyledEdit says so, in an alert of
            // the app's own: the window can close before an alert of its
            // own is read (a Close that follows the writer).
            _ => {
                self.saving = None;
                return self.file_work_error(not_saved_while_busy_said(&file_name(&chose.path)), None);
            }
        }
        if self.saving.is_none() {
            self.saving = Some(self.new_saving(after, Why::Asked));
        }
        let Some(state) = self.saving.as_ref().map(|s| s.state.clone()) else { return };
        // (The question about keeping the original, answered with a tag
        // that doesn't say what it was about: asked again, never taken for
        // a new name.)
        let keep = match chose.card.as_deref() {
            None => None,
            Some(tag) => match keep_of_tag(tag) {
                Some(keep) => Some(keep),
                None => {
                    if let Some(s) = &mut self.saving {
                        s.last = Some(chose);
                    }
                    return self.save_again(after, Again::Check, cx);
                }
            },
        };
        // (The question that keeps the original, answered once the window
        // found its file needs nothing kept, Rich Text that isn't old:
        // nothing written, and the panel asks again about the name as it
        // is now, the ordinary question with its own confirmation.)
        if keep.is_some() && self.own_unheld().is_none() {
            if let Some(s) = &mut self.saving {
                s.last = Some(chose);
            }
            return self.save_again(after, Again::Check, cx);
        }
        let road = match (keep, chose.replacing) {
            (Some((entry, second)), _) => saving::Road::Keep { read: self.identity, entry, second },
            (None, Some(asked)) => saving::Road::Replace(Some(asked)),
            (None, None) if chose.given => saving::Road::Given,
            (None, None) => saving::Road::New,
        };
        // (Where the header and footer couldn't be kept: in the folder the
        // panel answered from.)
        let page_lost = lock(&state).page_fails.contains(&chose.dir);
        // The note the panel showed for that format, against the one for
        // the document as it is now, in that folder: another (the
        // document or the folder changed since) writes nothing, and the
        // panel opens again with the notes as they are.
        if !chose.given
            && let Some(format) = chose.format
            && (self.keeps_now().map(|k| k.note(format, page_lost)) != chose.note || chose.note.is_none())
        {
            if let Some(s) = &mut self.saving {
                s.last = Some(chose);
            }
            return self.save_again(after, Again::Same, cx);
        }
        let shown = chose.format.and_then(|format| self.keeps_now().and_then(|k| k.lost(format, page_lost)));
        let page_may_go = match (chose.format, &shown) {
            // (Rich Text keeps them in the file; a document shown as its
            // source has no note, and is told as it was: `saved`.)
            (None | Some(keeps::Saved::Rich), _) => true,
            (Some(keeps::Saved::Plain), shown) => shown.is_some(),
            (Some(keeps::Saved::Markdown), Some(keeps::Loss::Markdown(lost))) => lost.contains(&keeps::Lost::HeaderFooter),
            (Some(keeps::Saved::Markdown), _) => false,
        };
        // (The window's own file as it is at the write.)
        let own = self.own_unheld();
        // (The question asked again after a save was refused as changed
        // answers for the file it asked about, once.)
        let asked_again = self.saving.as_mut().and_then(|s| s.asked_again.take());
        // (So does the question asked in the panel the Save of a window
        // that couldn't read its file opened, saying StyledEdit can't
        // tell whether the file changed: for the file it asked about,
        // which is replaced only while it is still that file.)
        let confirmed = asked_again.is_some_and(|a| a.path == chose.path && chose.replacing == Some(a.there) && (!a.question || chose.again))
            || self.unread && chose.replacing.is_some() && self.path.as_ref() == Some(&chose.path) && self.saving.as_ref().is_some_and(|s| s.why == Why::Changed);
        let mine = self.own_file().map(|file| saving::Mine { file, read: self.identity, confirmed });
        let job = saving::Job {
            path: chose.path.clone(),
            dir: chose.dir.clone(),
            format: chose.format.unwrap_or(keeps::Saved::Plain),
            road,
            own,
            mine,
            styled: self.mode.is_styled(),
            shown,
            page_may_go,
            unread: self.look_failed,
        };
        if let Some(s) = &mut self.saving {
            s.last = Some(chose);
        }
        let path = job.path.clone();
        self.write(path, job, after, cx);
    }

    /// `job` done on a worker with the document as it is now.
    /// The document as it is now, for a writer: a window showing its
    /// source writes its text alone.
    fn document(&self) -> saving::Document {
        let (d, styled) = (self, self.mode.is_styled());
        saving::Document {
            generation: d.doc.generation,
            text: d.doc.text().to_owned(),
            utf8_bom: d.utf8_bom,
            runs: if styled { d.doc.runs().to_vec() } else { Vec::new() },
            paras: if styled { d.doc.paras().to_vec() } else { Vec::new() },
            align: if styled { d.doc.align } else { Align::Left },
            wrap: d.doc.wrap,
            page: d.doc.page.clone(),
        }
    }

    fn write(&mut self, path: PathBuf, job: saving::Job, after: After, cx: &mut Cx<Self>) {
        let document = self.document();
        let generation = document.generation;
        if !self.start_writing(path.clone(), generation, after, cx) {
            return;
        }
        let to = cx.messenger();
        #[cfg(test)]
        let held = self.held.take();
        #[cfg(test)]
        let calls = self.calls.take();
        std::thread::spawn(move || {
            #[cfg(test)]
            wait_for_test(held);
            #[cfg(test)]
            let outcome = match calls {
                Some(calls) => saving::run(&document, &job, &*calls),
                None => saving::run(&document, &job, &entry::System),
            };
            #[cfg(not(test))]
            let outcome = saving::run(&document, &job, &entry::System);
            to.send(DocMsg::Saved(generation, path, Box::new(outcome)));
        });
    }

    fn saved(&mut self, generation: u64, path: PathBuf, outcome: saving::Outcome, cx: &mut Cx<Self>) {
        // (The answer of the writer that is out, and of no other.)
        let (after, revision) = match &self.work {
            Work::Writing { to, generation: written, revision, after } if *to == path && *written == generation => (*after, *revision),
            _ => return,
        };
        self.work = Work::Idle;
        self.saving_said.store(false, Ordering::Relaxed);
        cx.invalidate();
        let name = file_name(&path);
        match outcome {
            saving::Outcome::Saved { written, stamp, kept, text, elsewhere } => {
                // (A panel with formats said in its note what wouldn't be
                // kept there.)
                let noted = self.saving.take().is_some_and(|s| s.formats);
                // A change notification can arrive before this reply,
                // even while the window still counts the text as edited.
                self.change_waits = Some(FileChange::Follow);
                self.stamps += 1;
                self.on_disk = stamp;
                self.identity = Some(written.identity);
                self.known = Some((written.identity, written.entry.clone()));
                // (A file of this save's own now: no old attributes.)
                self.own_entry = Some(written.entry.clone());
                self.legacy = Some(false);
                // (Written whole: whatever its styles were, or whether they
                // could be looked at, the file now holds what the window
                // shows.)
                self.wrote_own_file();
                self.checking_styles = false;
                if self.path.as_ref() != Some(&path) {
                    self.path = Some(path.clone());
                    self.read_only = false;
                    // (A file of its own now, read from where it is.)
                    self.copied_from = None;
                    self.copied_entry = None;
                    self.set_title(cx);
                    // Plain text saved as Markdown or code shows as that
                    // now. (Under a Rich Text name it stays Rich Text,
                    // whatever its first line looks like.)
                    if self.mode.is_styled() && self.doc.is_plain() && !doc::is_rich_text(&path) && text.is_none() {
                        let mode = Mode::for_file(&path, self.doc.text(), false);
                        if !mode.is_styled() {
                            self.set_mode(mode);
                        }
                    }
                }
                // Its pictures and links are found where the file is, its
                // links followed (a save through a link writes the file it
                // leads to, and leaves the link).
                self.real_folder = written.entry.parent().filter(|real| Some(*real) != path.parent()).map(Path::to_path_buf);
                self.latin1 = false;
                match text {
                    // A styled document saved as Markdown or Plain Text: the
                    // window shows what the file holds, as a Markdown or
                    // plain window, and its undo starts again. (Changed
                    // while the worker wrote it, it stays as it is, styled
                    // and unsaved: the change is in neither the file nor
                    // the text written.)
                    Some(text) if self.mode.is_styled() && self.doc.generation == generation => {
                        let mut doc = Doc::new(text, None);
                        doc.wrap = self.doc.wrap;
                        doc.page = self.doc.page.clone();
                        self.mode = Mode::for_file(&path, doc.text(), false);
                        self.rich = false;
                        self.reset(doc, 0..0);
                        self.editor.relayout();
                    }
                    Some(_) if self.mode.is_styled() => {
                        self.rich = false;
                        self.doc.saved_revision = None;
                    }
                    _ => {
                        self.doc.saved_revision = Some(revision);
                        if self.mode.is_styled() && doc::is_rich_text(&path) {
                            self.rich = true;
                        }
                    }
                }
                to_hub(ToHub::Showing(self.id, self.path.clone()));
                self.page_only_here = written.page != doc::PageKept::Yes;
                if let entry::Saved::KeptElsewhere(second) = &kept {
                    let said = match &elsewhere {
                        Some(folder) => olo_kit::tr!("The original file was kept in “{}” as “{}”.", olo_kit::go_to::shown(folder), second.to_string_lossy()),
                        None => olo_kit::tr!("The original file was kept in this folder as “{}”.", second.to_string_lossy()),
                    };
                    open_info(&olo_kit::tr!("Saved “{}”.", name), &said);
                }
                // (An alert still owed, a Save All row's, is settled by
                // this save: the file keeps them now, or the Save panel's
                // note said it, or this save's own alert takes its place.)
                if written.page == doc::PageKept::Yes || noted {
                    self.page_alert = None;
                }
                // The file's disk couldn't keep the header and footer
                // beside it: the text is saved, and that is said once in
                // this window, unless the Save panel's note said it, and
                // counted as said only once its alert is up (else it is
                // owed, as a Save All row's is). What was to follow
                // (closing, reverting, a Quit) stops there: the window
                // stays, with them in it, for the person to read why. The
                // next Close closes.
                if written.page != doc::PageKept::Yes && !noted && !self.page_not_kept_said {
                    // (Too long for any file only by a part's length is
                    // said so; else, as a disk that keeps none.)
                    let part_too_long = self.doc.page.as_ref().is_some_and(|p| p.header.iter().chain(&p.footer).any(|part| part.chars().count() > doc::PAGE_PART));
                    self.page_alert = Some(save_all::PageAlert { name: name.to_string(), too_long: written.page == doc::PageKept::TooLong && part_too_long });
                    self.say_page_alert(cx);
                    // (An act's Save stops there too: the window stays.)
                    self.act_word(save_all::OneWord::Ended);
                } else if self.act_turn.is_some() {
                    // The act counts again: changed while the worker wrote
                    // it, the document is asked about again.
                    self.act_word(save_all::OneWord::Saved);
                } else if after != After::Nothing {
                    // What was to follow the save goes by the document as
                    // it is now. Changed while the worker wrote it (a
                    // letter typed, a picture that arrived), it is unsaved
                    // again, and `leave` asks about those changes before
                    // it lets them go.
                    return self.leave(after, cx);
                }
                self.stamp_if_waiting(cx);
            }
            // It would lose more than the note said: the panel again, with
            // the note for the text it had.
            saving::Outcome::Loses(k) => {
                if k.generation == self.doc.generation {
                    let k = Arc::new(k);
                    self.keeps = Some(k.clone());
                    if let Some(s) = &self.saving {
                        lock(&s.state).keeps = Some(k);
                    }
                }
                self.save_again(after, Again::Same, cx);
            }
            // The header and footer couldn't be kept beside the file there:
            // the panel again, its note naming them for that folder.
            saving::Outcome::PageNotKept { here, shown } => {
                if let Some(s) = &self.saving {
                    let mut state = lock(&s.state);
                    state.page_fails.extend([here, shown.clone()]);
                    state.dir = Some(shown);
                }
                self.save_again(after, Again::Same, cx);
            }
            // The window's own file, come to the name since the panel
            // looked: asked about with the question that keeps it, as the
            // name is then. A question about keeping it whose name leads
            // elsewhere now: asked about what is there.
            saving::Outcome::Own | saving::Outcome::Moved => self.save_again(after, Again::Check, cx),
            // Its own file, whose look failed since the question.
            saving::Outcome::Unread => match self.saving.is_some() {
                true => self.save_again(after, Again::Reason(unread_said(&name), None), cx),
                false => self.error(unread_said(&name), cx),
            },
            saving::Outcome::Dangling => match self.saving.is_some() {
                true => self.save_again(after, Again::Reason(dangling_said(&name), None), cx),
                false => self.error(dangling_said(&name), cx),
            },
            saving::Outcome::Refused(refused, next, found) => self.refused(&path, refused, next, found, after, cx),
            saving::Outcome::Unreadable(unread) => {
                self.writer_error(save_alert(&name, &pictures_unread_said(&unread)), Some(cx));
                self.save_ended(cx);
            }
            saving::Outcome::Failed(e) => {
                self.writer_error(save_alert(&name, &e), Some(cx));
                self.save_ended(cx);
            }
        }
    }

    /// A save refused (part 8): nothing of the file at the name was
    /// replaced. The Save panel opens again, with the reason or the
    /// question that comes next (`next`: the name it proposes, or the
    /// second name it asks about); an exchange that couldn't be undone is
    /// said in an alert, with where each file is now.
    fn refused(&mut self, path: &Path, refused: entry::Refused, next: Option<std::ffi::OsString>, found: saving::Found, after: After, cx: &mut Cx<Self>) {
        let name = file_name(path);
        let kept = refused.kept().map(|k| k.to_string_lossy().into_owned());
        let road_c = self.saving.as_ref().and_then(|s| s.last.as_ref()).is_some_and(|c| c.card.is_some());
        let asked_again = |question| found.there.map(|there| AskedAgain { path: path.to_path_buf(), there, question });
        match refused {
            // A new name taken meanwhile: the question whether to replace
            // it, or the one Save asks of the window's own file.
            entry::Refused::Taken => self.save_again(after, Again::Check, cx),
            entry::Refused::NoSafeNew => {
                let folder = path.parent().map(file_name).unwrap_or_default();
                self.save_again(after, Again::Reason(olo_kit::tr!("StyledEdit can’t save a new file in “{}” without the risk of replacing another file. Choose another folder.", folder), None), cx);
            }
            // The window's own file changed. The panel explains why it
            // opened and asks before replacing the file there now.
            entry::Refused::Changed { .. } if self.saving.is_none() => {
                self.save_panel(after, Why::Changed, None, cx);
                if let Some(s) = &mut self.saving {
                    s.asked_again = asked_again(false);
                }
            }
            // Its own file isn't the one it read (road c).
            entry::Refused::Changed { .. } if road_c => {
                let reason = match (&kept, &found.elsewhere) {
                    (Some(k), Some(folder)) => olo_kit::tr!(
                        "“{}” wasn’t replaced. The file changed outside this window. The original file was kept in “{}” as “{}”. Save it under another name.",
                        name,
                        olo_kit::go_to::shown(folder),
                        k
                    ),
                    (Some(k), None) => olo_kit::tr!("“{}” wasn’t replaced. The file changed outside this window. The original file was kept as “{}”. Save it under another name.", name, k),
                    // (A question up when the look at the file failed: no
                    // file was known, and none changed.)
                    (None, _) if self.checking_styles => olo_kit::words::tr("StyledEdit is still checking this file. Wait for the check to finish, then try again.").to_owned(),
                    (None, _) if self.look_failed => unread_said(&name),
                    (None, _) => olo_kit::tr!("“{}” wasn’t replaced. The file changed outside this window. Save it under another name.", name),
                };
                self.save_again(after, Again::Reason(reason, next), cx);
            }
            // Another file there now than the one asked about, or than
            // the window read (road b): asked about again, as Save asks
            // (the window's own file may need its original kept, or be
            // unread by now), and a Replace answers that question.
            entry::Refused::Changed { .. } => {
                if let Some(s) = &mut self.saving {
                    s.asked_again = asked_again(true);
                }
                self.save_again(after, Again::Check, cx);
            }
            entry::Refused::CantKeep => {
                let reason = cant_keep_said(&name, found.elsewhere.as_deref());
                self.save_again(after, Again::Reason(reason, next), cx);
            }
            // (Asked again with the second name free then.)
            entry::Refused::SecondTaken => match next {
                Some(_) => self.save_again(after, Again::Check, cx),
                None => self.save_again(after, Again::Reason(cant_keep_said(&name, found.elsewhere.as_deref()), None), cx),
            },
            // (The other program's file under the hidden name, the new one
            // under the name; or, the undo made, theirs back under the name
            // and a file left from the save under the hidden one.)
            entry::Refused::Unfinished { displaced, back, .. } => {
                let mut said = unfinished_said(&name, &displaced.to_string_lossy(), back, found.elsewhere.as_deref());
                if let Some(k) = &kept {
                    said = format!("{said} {}", kept_said(k, found.elsewhere.as_deref()));
                }
                self.file_work_error(format!("{}\n\n{said}", olo_kit::tr!("Couldn’t finish saving “{}”.", name)), None);
                self.save_ended(cx);
            }
            entry::Refused::Failed { error, put, .. } => {
                // The new file is under the window's own name, its folder
                // not synced: the window takes that file as its own, and
                // stays unsaved (a clean document made so), so Save again
                // replaces it there and Close asks. (Under another name,
                // it keeps its own file and name.)
                if let (Some((written, identity)), Some(now)) = (put, found.own_put) {
                    self.identity = Some(identity);
                    self.known = Some((identity, written.clone()));
                    self.own_entry = Some(written);
                    self.legacy = Some(false);
                    self.wrote_own_file();
                    self.on_disk = now;
                    self.doc.saved_revision = None;
                    cx.invalidate();
                }
                let reason = found.reason.unwrap_or_else(|| system_reason(&error));
                let mut said = save_alert(&name, &reason);
                if let Some(k) = &kept {
                    said = format!("{said} {}", kept_said(k, found.elsewhere.as_deref()));
                }
                self.writer_error(said, Some(cx));
                self.save_ended(cx);
            }
        }
    }

    /// The Save panel again, as the save it answered left it (design
    /// ruling 3: same size, folder, format and name, the list read again).
    fn save_again(&mut self, after: After, again: Again, cx: &mut Cx<Self>) {
        let why = self.saving.as_ref().map_or(Why::Asked, |s| s.why);
        self.save_panel(after, why, Some(again), cx);
    }

    /// Close or revert, asking about unsaved changes.
    fn leave(&mut self, after: After, cx: &mut Cx<Self>) {
        // The Save As panel already owns this Close. Its Cancel must
        // cancel the request even when an export is also under way.
        if after == After::Close
            && !self.saving()
            && let Some(save) = &self.saving
            && save.after == After::Close
        {
            olo_kit::raise(save.window.as_ref());
            return;
        }
        // While a writer is out the window waits for its answer, asked
        // or not: the writer takes what was to follow, and `saved` comes
        // back here when it has written.
        if self.export_takes(after, false) || self.writer_takes(after) {
            return;
        }
        if !self.doc.edited() {
            return self.finish(after, cx);
        }
        if self.asking {
            return cx.activate_window();
        }
        let doing = match after {
            After::Revert => olo_kit::widgets::Leaving::Reverting,
            _ => olo_kit::widgets::Leaving::Closing,
        };
        self.ask(after, doing, None, cx);
    }

    /// What a Revert to Saved is asked about: the file, the text and
    /// the saves begun, as the question was put.
    fn revert_token(&self) -> RevertAsked {
        RevertAsked { path: self.path.clone(), document: (self.documents, self.doc.generation), saves: self.saves }
    }

    /// Whether Revert to Saved can be asked for: a file with changes, no
    /// writer out, and no save in hand (from the Save panel's first
    /// opening to its end, design ruling a on point G). The menu and
    /// agents go by this one.
    fn may_revert(&self) -> bool {
        self.path.is_some() && self.doc.edited() && !self.writing() && self.saving.is_none()
    }

    /// Handles Revert to Saved confirmation, `asked` as the question was
    /// put. Dropped, like `unsaved_answered`, when the path, the text or
    /// the saves begun have changed since, or a save is in hand.
    fn revert_confirmed(&mut self, asked: RevertAsked, cx: &mut Cx<Self>) {
        if asked == self.revert_token() && self.saving.is_none() {
            self.finish(After::Revert, cx);
        }
    }

    fn finish(&mut self, after: After, cx: &mut Cx<Self>) {
        // (The file is as it was last saved: a writer making another, a
        // copy being exported, is no reason to wait.)
        if after == After::Present && !self.writing() {
            return self.present_now();
        }
        // Never close or revert while a writer is running: Don't Save and a
        // confirmed Revert wait for its result, like closing does.
        if self.export_takes(after, true) || self.writer_takes(after) {
            return;
        }
        match after {
            After::Nothing | After::Row(..) => {}
            // (The app hears as the window goes: `window_closing`.)
            After::Close => {
                if self.closes_now(cx) {
                    cx.close_window();
                }
            }
            After::Revert => {
                if let Some(p) = self.path.clone() {
                    self.load(p, cx);
                }
            }
            After::Present => self.present_now(),
        }
    }

    /// Hands the file to Viewer to present, at the caret's line.
    fn present_now(&self) {
        let Some(path) = &self.path else { return };
        let text = self.doc.text();
        let caret = self.editor.caret().min(text.len());
        let line = text.as_bytes()[..caret].iter().filter(|b| **b == b'\n').count() + 1;
        let command = format!("olo-viewer --present --at-line {line} '{}'", path.to_string_lossy().replace('\'', "'\\''"));
        if let Err(e) = olo_xdg::spawn_detached_app(&command, "olo.viewer") {
            tracing::warn!("Viewer couldn't be started to present: {e}");
        }
    }

    /// A box for the answer of a panel this window is about to open, with
    /// the panel's id and the callback to give the panel. The callback
    /// runs on the panel's looper: it leaves the answer in the box and
    /// wakes the window, naming the panel. If the window has closed, it
    /// handles the answer itself (`Asked::left_behind`), after `put` has
    /// released the box.
    fn panel_answer(&mut self, cx: &mut Cx<Self>) -> (u64, AnswerBox, impl FnOnce(Asked) + Send + 'static) {
        self.last_panel += 1;
        let (id, answer, to) = (self.last_panel, AnswerBox::default(), cx.messenger());
        let boxed = answer.clone();
        (id, answer, move |asked| match boxed.put(asked) {
            Some(asked) => asked.left_behind(),
            None => {
                to.send(DocMsg::Answered(id));
            }
        })
    }

    /// A file panel for this document: what's chosen comes back to it
    /// (`DocMsg::Answered`, then `chosen`).
    fn ask_panel(&mut self, purpose: Purpose, cx: &mut Cx<Self>) {
        // (Save As: the Save panel, with its formats.)
        if let Purpose::SaveAs(after) = purpose {
            return self.save_panel(after, Why::Asked, None, cx);
        }
        let dir = self.path.as_deref().and_then(Path::parent).map_or_else(home, Path::to_path_buf);
        let (name, panel) = match purpose {
            Purpose::Open => ("Open", FilePanel::open(dir)),
            Purpose::SaveAs(_) => return,
            Purpose::Import => (
                "Import",
                FilePanel::open(dir).filters(
                    vec![
                        Filter::new("All Documents").glob("*.md").glob("*.markdown").glob("*.mdown").glob("*.docx").glob("*.odt").glob("*.rtf").mime("text/markdown").mime("text/rtf"),
                        Filter::new("Markdown").glob("*.md").glob("*.markdown").glob("*.mdown").mime("text/markdown"),
                        Filter::new("Word").glob("*.docx"),
                        Filter::new("OpenDocument Text").glob("*.odt"),
                        Filter::new("Rich Text").glob("*.rtf").mime("text/rtf"),
                    ],
                    0,
                ),
            ),
            Purpose::Picture => (
                "Insert Picture",
                FilePanel::open(dir).filters(
                    vec![
                        Filter::new("Pictures")
                            .glob("*.png")
                            .glob("*.jpg")
                            .glob("*.jpeg")
                            .glob("*.gif")
                            .glob("*.webp")
                            .glob("*.bmp")
                            .glob("*.tif")
                            .glob("*.tiff")
                            .glob("*.heic")
                            .glob("*.avif")
                            .glob("*.jxl")
                            .mime("image/"),
                    ],
                    0,
                ),
            ),
            Purpose::Export(f) => {
                // The document's name, in the format's extension.
                let name = self.path.as_deref().and_then(Path::file_name).unwrap_or_else(|| OsStr::new(&self.untitled_name));
                ("Export", FilePanel::save(dir, Path::new(name).with_extension(f.extension()).into_os_string()).check(move |path, _| f.check_name(path)))
            }
        };
        let (id, answer, answered) = self.panel_answer(cx);
        let shared = self.shared.clone();
        let window = file_panel::show(name, panel, move |chose| {
            answered(match (purpose, chose.result) {
                (Purpose::Export(format), PanelResult::Chosen(path)) => Asked::Export(format, path, chose.replacing, shared.reserve_export()),
                (_, PanelResult::Chosen(path)) => Asked::File(purpose, Some(path)),
                _ => Asked::File(purpose, None),
            });
        });
        self.panels.push(Panel { id, window: PanelWindow::File(window), answer });
    }

    fn print_for(&self) -> PrintFor {
        PrintFor { name: self.title(), revision: (self.documents, self.doc.generation) }
    }

    /// The page range belongs to the document as it was when Print opened.
    /// A reread can replace the whole document without changing its name.
    fn print_refusal(&self, revision: (u64, u64)) -> Option<&'static str> {
        use olo_kit::words::tr;
        match self.work {
            Work::Reading(_) => Some(tr("StyledEdit is still reading this document. Wait for it to finish, then print again.")),
            Work::Closing => Some(tr("The document closed before it could be printed.")),
            _ if revision != (self.documents, self.doc.generation) => Some(tr("The document changed while the Print panel was open. Check the document and print again.")),
            _ => None,
        }
    }

    /// What the Print panel chose (None: cancelled).
    fn print_chosen(&mut self, target: PrintFor, choice: Option<olo_print::panel::Choice>, cx: &mut Cx<Self>) {
        let Some(choice) = choice else { return };
        if let Some(why) = self.print_refusal(target.revision) {
            return self.file_work_error(print_alert(&target.name, why), None);
        }
        match choice.printer.clone() {
            // A PDF: where to, first.
            None => {
                let setup = PdfSetup { revision: target.revision, paper: choice.paper, pages: choice.pages };
                self.ask_panel(Purpose::Export(Format::Pdf(Some(setup))), cx);
            }
            Some(printer) => self.print(printer, choice, cx),
        }
    }

    /// What a file panel of this document's chose (None: cancelled).
    fn chosen(&mut self, purpose: Purpose, path: Option<PathBuf>, cx: &mut Cx<Self>) {
        // (Cancelling a Save As drops what was to follow it: that came
        // with the panel.)
        let Some(path) = path else { return };
        match purpose {
            Purpose::Open => to_hub(ToHub::Open(path)),
            Purpose::SaveAs(after) => self.save(Some(path), after, cx),
            Purpose::Picture => self.put_picture(path, cx),
            Purpose::Import => to_hub(ToHub::Import(path)),
            Purpose::Export(f) => self.export(path, f, None, self.shared.reserve_export(), cx),
        }
    }

    /// What a worker needs to set the document on pages (as its window
    /// draws it).
    fn page_input(&self) -> (pages::Input, String) {
        let d = self;
        let input = pages::Input {
            text: d.doc.text().to_owned(),
            runs: d.doc.runs().to_vec(),
            paras: d.doc.paras().to_vec(),
            align: d.doc.align,
            page: d.doc.page.clone(),
            text_system: olo_kit::text_system(),
            source: d.source(),
        };
        (input, d.title())
    }

    /// Print the document on `printer` (set, made a PDF and sent on a
    /// worker).
    fn print(&mut self, printer: String, choice: olo_print::panel::Choice, cx: &mut Cx<Self>) {
        let (input, title) = self.page_input();
        let to = cx.messenger();
        std::thread::spawn(move || {
            let pages = chosen(pages::pages(input, choice.paper), choice.pages);
            let r = olo_print::pdf(&pages, &title).and_then(|pdf| {
                let job = olo_print::ipp::Job { name: title.clone(), copies: choice.copies, media: Some(choice.paper.pwg.into()), pages: None, two_sided: false };
                olo_print::ipp::print(&printer, &pdf, &job)
            });
            to.send(DocMsg::Printed(title, r.map(|_| ())));
        });
    }

    /// Export and the other operations on this window's file take turns.
    fn can_write(&self) -> bool {
        self.work == Work::Idle && !self.shared.upgrading.load(Ordering::Relaxed)
    }

    /// An upgrade waiting for an export must also wait for the person
    /// to acknowledge a failure or refusal that arrives during the wait.
    fn writer_error(&self, message: String, owner: Option<&mut Cx<Self>>) {
        if !self.shared.upgrading.load(Ordering::Relaxed) {
            return self.file_work_error(message, owner);
        }
        let quit = self.shared.quitting.load(Ordering::Acquire);
        let hold = Mutex::new(Some(self.shared.reserve_export()));
        file_alert(quit, &message, move || {
            drop(lock(&hold).take());
        });
    }

    /// A copy of the document in `format` at `to` (on a worker); the
    /// document stays as it is, and where.
    fn export(&mut self, to: PathBuf, format: Format, replacing: Option<olo_kit::files::Identity>, hold: ExportHold, cx: &mut Cx<Self>) {
        if let Format::Pdf(Some(setup)) = format
            && let Some(why) = self.print_refusal(setup.revision)
        {
            return self.writer_error(export_alert(&file_name(&to), why), None);
        }
        if self.work != Work::Idle {
            let said = if matches!(self.work, Work::Closing) { not_exported_unread_said } else { not_exported_said };
            return self.writer_error(said(&file_name(&to)), None);
        }
        let guard = match self.shared.export_guard(hold) {
            Ok(guard) => guard,
            Err(_hold) => return self.writer_error(not_exported_during_upgrade_said(&file_name(&to)), None),
        };
        self.work = Work::Exporting { to: to.clone(), follow: ExportFollow { after: After::Nothing, confirmed: None, save: None, close: None } };
        self.check_watch();
        cx.invalidate();

        let window = olo_kit::expect_window();
        let messenger = cx.messenger();
        let done = move |path, result| {
            messenger.send(DocMsg::Exported(path, result, guard));
            drop(window);
        };
        #[cfg(test)]
        let held = self.held.take();
        if let Format::Pdf(setup) = format {
            let (paper, range) = setup.map_or_else(|| (olo_print::local_paper(), None), |s| (s.paper, s.pages));
            let (input, title) = self.page_input();
            std::thread::spawn(move || {
                #[cfg(test)]
                wait_for_test(held);
                let pages = chosen(pages::pages(input, paper), range);
                let r = olo_print::pdf(&pages, &title).and_then(|pdf| write_export(&to, replacing, &pdf));
                done(to, r);
            });
            return;
        }
        let d = &*self;
        let (mut text, mut runs, mut paras, mut align, title) = (d.doc.text().to_owned(), d.doc.runs().to_vec(), d.doc.paras().to_vec(), d.doc.align, d.title());
        let page = d.doc.page.clone();
        let source = d.source();
        std::thread::spawn(move || {
            #[cfg(test)]
            wait_for_test(held);
            // Markdown as Markdown is its own text, as written.
            let own = matches!(source, Some(convert::Source::Markdown(_))) && format == Format::Markdown;
            if let Some(source) = source.as_ref().filter(|_| !own && matches!(format, Format::Markdown | Format::Html)) {
                (text, runs, paras) = convert::styled_copy(&text, source);
                align = Align::Left;
            }
            let rich = |write: fn(&olo_richtext::Document) -> Result<Vec<u8>, String>| {
                let document = match &source {
                    Some(source) => convert::rich_source(&text, source),
                    None => convert::to_rich_whole(&text, &runs, &paras, align),
                };
                let document = document.map_err(|unread| saving::pictures_unread(&unread))?;
                write(&convert::with_page(document, page.as_ref()))
            };
            let out = match format {
                Format::Markdown if own => Ok(text.clone().into_bytes()),
                Format::Markdown => Ok(convert::to_markdown(&text, &runs, &paras).into_bytes()),
                Format::Html => Ok(convert::to_html(&text, &runs, &paras, &title, align).into_bytes()),
                Format::Word => rich(olo_richtext::write_docx),
                Format::OpenDocument => rich(olo_richtext::write_odt),
                Format::Rtf => rich(olo_richtext::write_rtf),
                Format::Pdf(_) => unreachable!("made above"),
            };
            let r = out.and_then(|bytes| write_export(&to, replacing, &bytes));
            done(to, r);
        });
    }

    fn exported(&mut self, path: PathBuf, result: Result<(), String>, cx: &mut Cx<Self>) {
        let Work::Exporting { to, follow } = &self.work else { return };
        if *to != path {
            return;
        }
        let follow = follow.clone();
        self.work = Work::Idle;
        cx.invalidate();
        if let Err(error) = result {
            let said = export_alert(&file_name(&path), &error);
            let will_close = follow.close.is_some() || follow.after == After::Close || self.act_turn.is_some() || self.pending_count.is_some();
            self.writer_error(said, (!will_close).then_some(&mut *cx));
        }
        if let Some(at) = follow.save {
            if at == self.token() {
                self.save_own(follow.after, cx);
            } else if self.act_turn.is_some() {
                self.act_word(save_all::OneWord::Changed);
            } else if follow.after != After::Nothing {
                self.leave(follow.after, cx);
            }
        } else if follow.confirmed.is_some_and(|at| at == self.token()) {
            self.finish(follow.after, cx);
        } else if follow.after != After::Nothing {
            self.leave(follow.after, cx);
        }
        if let Some(close) = follow.close {
            self.close_if(close, cx);
        }
        if self.saving.is_none() {
            self.stamp_if_waiting(cx);
        }
        #[cfg(test)]
        self.tell_rest();
    }

    /// The Find or Replace window for this document (one each).
    fn open_find(&mut self, replace: bool, cx: &mut Cx<Self>) {
        let k = usize::from(replace);
        if let Some(w) = &self.finds[k]
            && w.is_open(cx)
        {
            w.with(cx, |cx| cx.activate_window());
            w.take_queued_keys(cx);
            return;
        }
        let (title, h) = if replace { ("Replace", REPLACE_H) } else { ("Find", FIND_H) };
        let (doc, shared) = (cx.view_ref(), self.shared.clone());
        self.finds[k] = olo_kit::open_window_here(cx, WindowOptions::new(title, FIND_W, h).min_size(FIND_W, h).child(), move |cx| FindView::new(shared, doc, replace, cx));
        if let Some(panel) = self.finds[k] {
            panel.take_queued_keys(cx);
        }
    }

    /// Document ▸ Header & Footer… (one window).
    fn open_margins(&mut self, cx: &mut Cx<Self>) {
        if let Some(w) = &self.margins
            && w.is_open(cx)
        {
            w.with(cx, |cx| cx.activate_window());
            return;
        }
        // Pages numbered at the foot until it's set otherwise.
        let page = self.doc.page.clone().unwrap_or_else(|| doc::Page { footer: [String::new(), "{page}".into(), String::new()], ..doc::Page::default() });
        let doc = cx.view_ref();
        // (As tall as its rows: the kit fits it to them.)
        let options = WindowOptions { fixed: true, ..WindowOptions::new("Header & Footer", MARGINS_W, 1.0).dialog() };
        self.margins = olo_kit::open_window_here(cx, options, move |cx| MarginsView::new(doc, &page, cx));
    }

    /// Put the picture at `path` in the document (at its selection), its
    /// size read on a worker.
    fn put_picture(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        if !self.editable() || !self.mode.is_styled() {
            return;
        }
        let to = cx.messenger();
        let document = self.documents;
        std::thread::spawn(move || {
            let size = pictures::natural_size(&path);
            to.send(DocMsg::Picture(document, path, size, None, None));
        });
        cx.activate_window();
    }

    /// Find the search text from the selection; false if it isn't there.
    fn find_next(&mut self, cx: &mut Cx<Self>) -> bool {
        self.find_step(false, cx)
    }

    /// [`find_next`](Self::find_next), or (`back`) the match the other
    /// way: Find Previous.
    fn find_step(&mut self, back: bool, cx: &mut Cx<Self>) -> bool {
        let s = self.shared.common().search.clone();
        self.find_with(&s, back, cx)
    }

    /// [`find_step`](Self::find_step) as `s` says (a Find window's own
    /// search, as it was asked: not whatever the windows share by the
    /// time this document gets to it).
    fn find_with(&mut self, s: &Search, back: bool, cx: &mut Cx<Self>) -> bool {
        let mut s = s.clone();
        s.backwards ^= back;
        let sel = self.bytes();
        let from = if s.backwards { sel.start } else { sel.end };
        let found = doc::find(self.doc.text(), &s.find, from, s.backwards, s.case, s.wrap);
        if let Some(r) = &found {
            self.select_bytes(r.clone());
            cx.invalidate();
        }
        found.is_some()
    }

    /// Replace the match (the selection, if it is one, else the next) or
    /// every one, as the windows' search says, selecting what went in;
    /// false if there was none.
    fn replace(&mut self, cx: &mut Cx<Self>) -> bool {
        let s = self.shared.common().search.clone();
        self.replace_with(&s, cx)
    }

    /// [`replace`](Self::replace) as `s` says (a Replace window's own
    /// search, as it was asked: two documents' Replace windows asked at
    /// once each replaced with what the other had set: review,
    /// 2026-11-28).
    fn replace_with(&mut self, s: &Search, cx: &mut Cx<Self>) -> bool {
        let selection = self.bytes();
        let fixed = !self.editable();
        let Some((change, select)) = replace_in(&mut self.doc, s, selection, fixed) else { return false };
        self.changed(change, select);
        cx.invalidate();
        true
    }

    /// Whether the document can be changed: it has been read, and its
    /// file is one the window may write.
    fn editable(&self) -> bool {
        !self.read_only && !self.loading()
    }

    /// The file is being read.
    fn loading(&self) -> bool {
        matches!(self.work, Work::Reading(_))
    }

    /// The document is being written.
    fn saving(&self) -> bool {
        matches!(self.work, Work::Writing { .. })
    }

    fn writing(&self) -> bool {
        matches!(self.work, Work::Writing { .. } | Work::Exporting { .. })
    }

    /// Keep a close ahead of a Revert, and remember what a discard confirmed.
    fn export_takes(&mut self, after: After, confirmed: bool) -> bool {
        let at = (confirmed && matches!(self.work, Work::Exporting { .. })).then(|| self.token());
        let Work::Exporting { follow, .. } = &mut self.work else { return false };
        match after {
            // The question owns a repeat Close until the person answers it.
            After::Close if confirmed || (!self.asking && follow.after != After::Close) => {
                follow.after = after;
                follow.confirmed = at;
                if confirmed {
                    follow.save = None;
                }
            }
            After::Revert if follow.after != After::Close && follow.save.is_none() => {
                follow.after = after;
                follow.confirmed = at;
            }
            _ => {}
        }
        true
    }

    /// Gives the writer that is out what is to follow it, and says
    /// whether one is out. Closing always follows. Reverting follows
    /// only a writer of the document's own file with nothing following
    /// yet: a writer making another file (Save As) ends what the
    /// document had to revert to. Nothing never replaces what follows.
    fn writer_takes(&mut self, after: After) -> bool {
        let Work::Writing { to, after: follows, .. } = &mut self.work else { return false };
        match after {
            After::Nothing | After::Row(..) => {}
            // (A row's write keeps its place: the act decides.)
            After::Close if matches!(follows, After::Row(..)) => {}
            After::Close => *follows = After::Close,
            After::Revert | After::Present => {
                if *follows == After::Nothing && self.path.as_ref() == Some(to) {
                    *follows = after;
                }
            }
        }
        true
    }

    /// The misspelled word last right-clicked, while it is still the
    /// text at its place.
    fn misspelled(&self) -> Option<&Misspelled> {
        self.spell.as_ref().filter(|m| self.doc.text().get(m.at.clone()) == Some(m.word.as_str()))
    }

    /// Whether `command` may run now. `run` asks before it does
    /// anything, so a menu, a tool bar and an agent's command all pass
    /// here, and the menus grey what this refuses (`as_runs`): what a
    /// person finds greyed, no other caller can do.
    fn may_run(&self, command: &str) -> bool {
        use olo_kit::app_menu;
        match command {
            // Save and Save As write the document as it stands: one
            // that has been read, with no save under way.
            // (Save, as File ▸ Save has it: a document with changes, or
            // none of a file yet.)
            "save" => self.can_write() && (self.doc.edited() || self.path.is_none()),
            "save-as" => self.can_write(),
            "print" => !matches!(self.work, Work::Reading(_) | Work::Closing),
            "insert-picture" => self.editable() && self.mode.is_styled(),
            "present" => matches!(self.mode, Mode::Markdown(_)),
            // The spelling menu's commands are about the word last
            // right-clicked, while it is still the text at its place.
            c if c.starts_with("spell:") => self.editable() && self.misspelled().is_some(),
            // A copy in another format is made from a document that has
            // been read.
            c if c.starts_with("export:") => self.can_write(),
            // The document stays the kind its save is writing, from the
            // Save panel's first opening, or a writer's start with no
            // panel, to the save's end (as Revert does).
            // (As Document ▸ Language greys them: none while a save is in
            // hand, and another than styled only for a document that has
            // no styles to lose and isn't Rich Text.)
            c if c.starts_with("language:") => {
                let plain = self.other_languages();
                let id = &c["language:".len()..];
                self.saving.is_none() && !self.saving() && self.editable() && (id == "styled" || plain && (id == "markdown" || code::by_name(id).is_some_and(offers_language)))
            }
            "revert" => self.may_revert(),
            c if ANY_DOCUMENT.contains(&c) => true,
            // (The kit's own, which it runs itself: About, Preferences,
            // Keyboard Shortcuts.)
            app_menu::ABOUT | app_menu::SHORTCUTS | app_menu::SETTINGS => true,
            c if app_menu::settings_target(c).is_some() => true,
            // Every other command needs a document that can be changed,
            // whatever its name carries (a size, a colour, a table's
            // row).
            _ => self.editable(),
        }
    }

    /// A command from the menus, the tool bars or the text's right-click
    /// menu.
    fn run(&mut self, command: &str, cx: &mut Cx<Self>) {
        if !self.may_run(command) {
            return;
        }
        match command {
            "new" => to_hub(ToHub::New),
            "new-rich" => to_hub(ToHub::NewRich),
            "open" => self.ask_panel(Purpose::Open, cx),
            "import" => self.ask_panel(Purpose::Import, cx),
            "export:pdf" => self.ask_panel(Purpose::Export(Format::Pdf(None)), cx),
            "export:md" => self.ask_panel(Purpose::Export(Format::Markdown), cx),
            "export:html" => self.ask_panel(Purpose::Export(Format::Html), cx),
            "export:docx" => self.ask_panel(Purpose::Export(Format::Word), cx),
            "export:odt" => self.ask_panel(Purpose::Export(Format::OpenDocument), cx),
            "export:rtf" => self.ask_panel(Purpose::Export(Format::Rtf), cx),
            "insert-picture" => self.ask_panel(Purpose::Picture, cx),
            "print" => {
                let target = self.print_for();
                let (id, answer, answered) = self.panel_answer(cx);
                let window = olo_print::panel::kit::show(olo_print::panel::kit::window_options("Print"), None, move |choice| answered(Asked::Print(target, choice)));
                self.panels.push(Panel { id, window: PanelWindow::Print(window), answer });
            }
            "margins" => self.open_margins(cx),
            "save" => self.save(None, After::Nothing, cx),
            // (Saved first: Viewer shows the file, and follows it.)
            "present" if self.doc.edited() || self.path.is_none() => self.save(None, After::Present, cx),
            "present" => self.finish(After::Present, cx),
            "save-as" => self.ask_panel(Purpose::SaveAs(After::Nothing), cx),
            "close" => self.leave(After::Close, cx),
            "quit" => to_hub(ToHub::Quit),
            olo_kit::tracker::COMMAND => {
                if let Some(path) = self.path.clone()
                    && let Err(e) = olo_kit::tracker::open(&path)
                {
                    let title = olo_kit::tr!("“{}” couldn’t be shown in Tracker.", style::one_line(&file_name(&path)));
                    self.error(format!("{title}\n\n{e}"), cx);
                }
            }
            "revert" => {
                let message = olo_kit::tr!("Revert to the last saved version of “{}”?", self.title());
                let asked = self.revert_token();
                let doc = cx.view_ref();
                let _ = open_alert(cx, "StyledEdit", "warning", &message, &["Cancel", "Revert"], move |choice, cx| {
                    if *choice == Some(1) {
                        let asked = asked.clone();
                        doc.update(cx, move |d, cx| d.revert_confirmed(asked, cx));
                    }
                });
            }
            "find" => self.open_find(false, cx),
            "replace" => self.open_find(true, cx),
            "find-again" => {
                self.find_next(cx);
            }
            // The other way from Find's "Search backward".
            "find-previous" => {
                self.find_step(true, cx);
            }
            "replace-same" => {
                self.replace(cx);
            }
            "find-selection" => {
                self.shared.common().search.find = self.selected_text().to_owned();
                self.find_next(cx);
            }
            "spelling" => {
                {
                    let mut c = self.shared.common();
                    c.spelling = !c.spelling;
                }
                cx.invalidate();
                to_hub(ToHub::Again(false));
            }
            "spell:learn" | "spell:ignore" => {
                if let (Some(c), Some(Misspelled { word, .. })) = (olo_kit::spell::loaded(), self.misspelled()) {
                    if command == "spell:learn" { c.learn(word) } else { c.ignore(word) }
                }
                self.editor.respell();
                cx.invalidate();
                to_hub(ToHub::Again(true));
            }
            "ruler" => {
                self.edit_command(command, cx);
                self.shared.ruler.store(self.ruler, Ordering::Relaxed);
            }
            "tool-bars" => {
                self.edit_command(command, cx);
                self.shared.tool_bars.store(self.tool_bars, Ordering::Relaxed);
            }
            _ => self.edit_command(command, cx),
        }
    }

    /// Files dropped on the window: a picture goes in the document (at
    /// the caret); anything else opens.
    fn dropped(&mut self, paths: Vec<PathBuf>, cx: &mut Cx<Self>) {
        for p in paths {
            if is_picture(&p) {
                self.put_picture(p, cx);
            } else {
                to_hub(ToHub::Open(p));
            }
        }
    }
}

/// Replace as `s` asks in `doc`, `selection` selected: the match (the
/// selection, if it is one, else the next) or every one (`s.all`). The
/// change and what to select after it (what went in; for all, where the
/// selection started), or None where nothing is replaced: no match,
/// nothing to find, or the document can't be changed (`read_only`).
fn replace_in(doc: &mut Doc, s: &Search, selection: Range<usize>, read_only: bool) -> Option<(Change, Range<usize>)> {
    if read_only || s.find.is_empty() {
        return None;
    }
    if s.all {
        let ranges = doc::find_all(doc.text(), &s.find, s.case);
        let change = doc.replace_all(&ranges, &s.replace, selection.clone())?;
        let at = selection.start.min(doc.text().len());
        return Some((change, at..at));
    }
    // The selection itself if it's a match, else the next one.
    let from = if s.backwards { selection.end } else { selection.start };
    let r = doc::find(doc.text(), &s.find, from, s.backwards, s.case, s.wrap)?;
    let change = doc.replace(r.clone(), &s.replace, selection);
    Some((change, r.start..r.start + s.replace.len()))
}

/// The Find or Replace window.
struct FindView {
    shared: Arc<Shared>,
    doc: ViewRef<DocView>,
    replace: bool,
    find: Child<TextField>,
    with: Child<TextField>,
    s: Search,
    /// The last search found nothing: said beside the buttons, until
    /// what's to be found changes.
    not_found: bool,
}

/// What the document says of the search a Find or Replace window asked
/// for: whether it found (or replaced) anything.
struct Searched(bool);

impl FindView {
    fn new(shared: Arc<Shared>, doc: ViewRef<DocView>, replace: bool, cx: &mut Cx<Self>) -> FindView {
        let search = shared.common().search.clone();
        let find = text_field(cx, |f| f.name("Find"));
        let with = text_field(cx, |f| f.name("Replace with"));
        find.update(cx, |f, cx| {
            f.set_text(search.find.clone(), cx);
            f.select_all_text(cx);
        });
        find.focus(cx);
        with.update(cx, |f, cx| f.set_text(search.replace.clone(), cx));
        // If Return comes before the redraw that enables the default
        // button, the field takes it. Both paths check the current query.
        for (field, is_query) in [(&find, true), (&with, false)] {
            cx.subscribe(field, move |v: &mut FindView, e: &TextFieldEvent, cx| {
                if matches!(e, TextFieldEvent::Entered) {
                    v.done(true, cx);
                } else if is_query {
                    v.not_found = false;
                    cx.invalidate();
                }
            });
        }
        FindView { shared, doc, replace, find, with, s: search, not_found: false }
    }

    /// Cancel closes the dialog. Return with an empty query leaves it
    /// open. A search closes it only after the document finds a match.
    fn done(&mut self, go: bool, cx: &mut Cx<Self>) {
        if !go {
            cx.close_window();
            return;
        }
        let query = self.find.read(cx).text();
        if query.is_empty() {
            return;
        }
        self.s.find = query.to_owned();
        self.s.replace = self.with.read(cx).text().to_owned();
        // (Kept for the menus' Find Again and the next window; the
        // document searches as this window asked, whatever another
        // window sets meanwhile.)
        self.shared.common().search.remember(&self.s);
        let (replace, me, s) = (self.replace, cx.view_ref(), self.s.clone());
        self.doc.update(cx, move |d, cx| {
            let found = if replace { d.replace_with(&s, cx) } else { d.find_with(&s, false, cx) };
            me.send(cx, Searched(found));
        });
    }
}

impl View for FindView {
    type Message = Searched;

    fn message(&mut self, Searched(found): Searched, cx: &mut Cx<Self>) {
        if found {
            // Back to the document, where it's selected.
            self.doc.update(cx, |_, cx| cx.activate_window());
            cx.close_returning_text();
            return;
        }
        self.not_found = true;
        // (Its words chosen, to be typed over.)
        self.find.update(cx, |f, cx| f.select_all_text(cx));
        self.find.focus(cx);
        cx.invalidate();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(olo_kit::words::tr(if self.replace { "Replace" } else { "Find" }));
        let divider = if self.replace { olo_kit::widgets::divider_for(&["Find:", "Replace with:"]).max(86.0) } else { 40.0 };
        let check = |label: &'static str, on: bool, set: fn(&mut Search, bool)| {
            CheckBox::new(label, on).on_toggle(cx.listener(move |v: &mut FindView, on: &bool, cx| {
                set(&mut v.s, *on);
                // (How it searches changed: what the last search came to
                // no longer says.)
                v.not_found = false;
                cx.invalidate();
            }))
        };
        let label = match (self.replace, self.s.all) {
            (false, _) => "Find",
            (true, false) => "Replace",
            (true, true) => "Replace All",
        };
        let ready = !self.find.read(cx).text().is_empty();
        let mut fields = div().flex().flex_col().gap(px(m::TIGHT)).child(TextControl::new(cx, &self.find).label("Find:").divider(divider));
        if self.replace {
            fields = fields.child(TextControl::new(cx, &self.with).label("Replace with:").divider(divider));
        }
        let mut checks = div().flex().flex_col().child(check("Case-sensitive", self.s.case, |s, on| s.case = on)).child(check("Wrap-around search", self.s.wrap, |s, on| s.wrap = on)).child(check(
            "Search backward",
            self.s.backwards,
            |s, on| s.backwards = on,
        ));
        if self.replace {
            checks = checks.child(check("Replace all occurrences", self.s.all, |s, on| s.all = on));
        }
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|v: &mut FindView, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    if e.is_held || e.keystroke.modifiers.modified() {
                        v.done(false, cx);
                    } else {
                        cx.close_returning_text();
                    }
                    cx.stop_propagation();
                }
            }))
            .child(fields)
            .child(div().h(px(m::SPACING)))
            .child(checks)
            .child(div().flex_1())
            .child(
                button_row()
                    // (The default button's ring at the window's inset, as
                    // the field above ends.)
                    .pr(px(olo_kit::widgets::DEFAULT_RING))
                    .pb(px(olo_kit::widgets::DEFAULT_RING))
                    // What the last search came to, where the row starts
                    // (the buttons keep to the right).
                    .child(div().flex_1().min_w_0().children(self.not_found.then(|| {
                        let p = theme::palette();
                        StringView::new(olo_kit::words::tr("Not found")).cut(true).color(style::failure_ink(&p, p.panel_background))
                    })))
                    .child(Button::new("Cancel").on_click(cx.listener(|v: &mut FindView, _: &ClickEvent, cx| v.done(false, cx))))
                    .child(Button::new(label).default(true).enabled(ready).on_click(cx.listener(|v: &mut FindView, _: &ClickEvent, cx| v.done(true, cx)))),
            )
            .into_any_element()
    }
}

/// Document ▸ Header & Footer…: three parts of each, and where `{page}`
/// and `{pages}` go.
struct MarginsView {
    doc: ViewRef<DocView>,
    fields: [Child<TextField>; 6],
}

impl MarginsView {
    fn new(doc: ViewRef<DocView>, page: &doc::Page, cx: &mut Cx<Self>) -> MarginsView {
        let names = ["Header Left", "Header Center", "Header Right", "Footer Left", "Footer Center", "Footer Right"];
        let texts: Vec<String> = page.header.iter().chain(page.footer.iter()).cloned().collect();
        let fields: [Child<TextField>; 6] = std::array::from_fn(|k| {
            // (At most `doc::PAGE_PART` characters, none of them a control
            // character: the header and footer stay a small attribute
            // beside a Markdown or plain text file.)
            let f = text_field(cx, |f| f.name(names[k]).max_len(doc::PAGE_PART).no_controls());
            f.update(cx, |f, cx| f.set_text(texts[k].clone(), cx));
            f
        });
        fields[0].focus(cx);
        MarginsView { doc, fields }
    }

    fn done(&mut self, ok: bool, cx: &mut Cx<Self>) {
        let t: Vec<String> = self.fields.iter().map(|f| f.read(cx).text().to_owned()).collect();
        let page = doc::Page { header: [t[0].clone(), t[1].clone(), t[2].clone()], footer: [t[3].clone(), t[4].clone(), t[5].clone()] };
        self.doc.update(cx, move |d, cx| {
            // (A document that can't be changed any more, since this
            // window opened, keeps the header and footer it has.)
            let editable = d.editable();
            if ok && editable && d.doc.page.as_ref() != Some(&page) {
                d.doc.page = Some(page);
                d.doc.layout_changed();
            }
            cx.invalidate();
            cx.activate_window();
        });
        cx.close_window();
    }
}

impl View for MarginsView {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let labels = ["Left:", "Center:", "Right:"].map(olo_kit::words::of);
        let divider = labels.iter().map(|label| TextControl::label_room(label)).fold(MARGINS_DIVIDER, f32::max);
        let group = |title: &'static str, fields: &[Child<TextField>]| {
            let mut g = div().flex().flex_col().gap(px(m::TIGHT)).child(heading(olo_kit::SharedString::new(title)));
            for (f, label) in fields.iter().zip(&labels) {
                g = g.child(TextControl::new(cx, f).label(label.clone()).divider(divider));
            }
            g
        };
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .on_key_down(cx.listener(|v: &mut MarginsView, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    v.done(false, cx);
                    cx.stop_propagation();
                }
            }))
            .child(group(olo_kit::words::tr_keyed("Page Header", "Header"), &self.fields[..3]))
            // (Two sections of one form: a section's gap between them.)
            .child(group(olo_kit::words::tr_keyed("Page Footer", "Footer"), &self.fields[3..]).mt(px(m::SECTION - m::SPACING)))
            .child(div().text_size(px(style::SMALL_SIZE)).text_color(style::secondary_text(&p)).child(olo_kit::words::tr("{page} shows the page number. {pages} shows the total.")))
            .child(
                button_row()
                    .child(Button::new("Cancel").on_click(cx.listener(|v: &mut MarginsView, _: &ClickEvent, cx| v.done(false, cx))))
                    .child(Button::new("OK").default(true).on_click(cx.listener(|v: &mut MarginsView, _: &ClickEvent, cx| v.done(true, cx)))),
            )
            .into_any_element()
    }
}

/// The picture that is the selection (its character alone), if it is one.
fn picture_selected(doc: &Doc, sel: Range<usize>) -> Option<doc::Picture> {
    (doc.text().get(sel.clone())? == editor::PICTURE.to_string()).then(|| doc.style_at(sel.end).picture).flatten()
}

/// A picture file, by its name.
fn is_picture(p: &Path) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "heif" | "avif" | "jxl")
}

const STATUS_H: f32 = SCROLL_BAR + 2.0;
const FIND_W: f32 = 340.0;
/// (The default button's ring too, below it: so it is the window's inset
/// from the bottom and the right edge, flush with the field above.)
const FIND_H: f32 = 2.0 * m::WINDOW_INSET + m::CONTROL_HEIGHT + m::SPACING + 3.0 * m::MARK_ROW + m::SPACING + m::CONTROL_HEIGHT + olo_kit::widgets::DEFAULT_RING;
const REPLACE_H: f32 = FIND_H + m::CONTROL_HEIGHT + m::TIGHT + m::MARK_ROW;
/// The Header & Footer window: two headed groups of three fields, a
/// note, and its buttons.
const MARGINS_W: f32 = 420.0;
const MARGINS_DIVIDER: f32 = 56.0;
/// Between sheets in Page View (points).
const PAGE_GAP: f32 = 16.0;
/// The most room a picture put in takes at first (points): a US Letter
/// page's text across, and most of its height.
const PICTURE_ROOM: (f32, f32) = (468.0, 600.0);

fn main() {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if instance::forward(APP_ID, &args) {
        return;
    }
    let search = Search::opening(olo_xdg::config_dir().join("styled-edit-find.json"));
    olo_kit::run(APP_ID, move |app| {
        instance::listen(APP_ID, olo_kit::proxy());
        let fonts = fonts::Fonts::start(olo_kit::text_system(), |e| to_hub(ToHub::Fonts(e)));
        let shared = Arc::new(Shared {
            common: Mutex::new(Common { search, spelling: true, fonts }),
            ruler: AtomicBool::new(true),
            tool_bars: AtomicBool::new(true),
            saving: Mutex::default(),
            upgrading: AtomicBool::new(false),
            export_holds: AtomicUsize::new(0),
            quitting: AtomicU64::new(0),
            folder: Mutex::default(),
            folder_stale: AtomicBool::new(false),
        });
        let mut hub = Hub::new(shared.clone());
        hub.serve(app);
        // The documents open (unsaved work too), kept for an upgrade:
        // what each window keeps, as one list.
        olo_kit::on_upgrade(|windows| {
            let docs: Vec<serde_json::Value> = windows.iter().filter_map(|s| serde_json::from_str(s).ok()).collect();
            serde_json::to_string(&docs).ok()
        });
        // A whole-app move restarts without an upgrade notification.
        let before = shared.clone();
        let stayed = shared.clone();
        olo_kit::on_upgrade_check(move |_| before.before_restart(), move || stayed.set_upgrading(false));
        // Stop new writes before the upgrade checks for active writers.
        let due = shared.clone();
        olo_kit::on_upgrade_due(move || due.set_upgrading(true));
        let failed = shared.clone();
        olo_kit::on_upgrade_failed(move || failed.set_upgrading(false));
        let busy = shared.clone();
        olo_kit::upgrade_waits_while(move || busy.upgrade_pending(olo_kit::compositor_lost()));
        let restored = olo_kit::restored_state().and_then(|s| serde_json::from_str::<Vec<SavedDoc>>(&s).ok());
        match restored {
            Some(docs) if !docs.is_empty() => {
                hub.restore(docs);
                if hub.docs.is_empty() {
                    hub.new_doc();
                }
            }
            _ => hub.handle_args(&args, None),
        }
        // Quit from any window, Deskbar's Quit and Close All: one act each,
        // asked once about every unsaved document.
        olo_kit::menu::on_quit_shortcut(|| to_hub(ToHub::Quit));
        olo_kit::message_handler(app, move |message, _| hub.message(message));
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn ply_otalk_and_crumpet_keep_their_language_across_a_reload() {
        use super::Mode;
        for (file, language) in [("app.ply", "ply"), ("calendar.checks.ply", "ply"), ("entry.otalk", "otalk"), ("chart.crum", "crumpet")] {
            let path = Path::new(file);
            let mode = Mode::for_file(path, "// Draft", false);
            assert_eq!(mode.id(), language);
            assert_eq!(Mode::named(&mode.id(), "// Draft").unwrap().name(), mode.name());
            assert!(Mode::for_file(path, "// Draft", true).is_styled());
        }
        assert!(Mode::for_file(Path::new("part.ply"), "ply\nformat ascii 1.0\n", false).is_styled());
    }

    #[test]
    fn turning_off_otalk_hides_the_choice_and_refuses_stale_language_commands() {
        use olo_xdg::experimental::{otalk_enabled, set_otalk_enabled};

        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        let previous = otalk_enabled();
        set_otalk_enabled(true);
        let selected = on(&window, |d, cx| d.command("language:otalk", cx));
        let checked = own_language(&window);
        set_otalk_enabled(false);
        let (current, offered, taken, mode) = on(&window, |d, cx| {
            let current = d.mode.id();
            let menu = super::language_menu(d);
            let offered = ["language:otalk", "language:ply", "language:crumpet"].map(|cmd| menu.find_action(cmd).map(|a| a.enabled));
            let taken = ["language:ply", "language:otalk", "language: OTalk "].map(|cmd| d.command(cmd, cx));
            (current, offered, taken, d.mode.id())
        });
        set_otalk_enabled(previous);
        window.close();
        assert!(selected);
        assert_eq!(checked, Some((true, true)));
        assert_eq!(current, "otalk");
        assert_eq!(offered, [None, Some(true), Some(true)]);
        assert_eq!(taken, [true, false, false]);
        assert_eq!(mode, "ply");
    }

    #[test]
    fn the_ruler_meets_the_editor_frame_at_fractional_scales() {
        use super::{Arc, Common, DocView, Mutex, Shared, WindowOptions, fonts, style};
        use std::time::{Duration, Instant};

        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(WindowOptions::new("Untitled", 560.0, 440.0), |cx| {
            let fonts = fonts::Fonts { families: Vec::new(), groups: Vec::new() };
            let shared = Shared {
                common: Mutex::new(Common { search: Default::default(), spelling: false, fonts }),
                ruler: true.into(),
                tool_bars: true.into(),
                saving: Mutex::default(),
                upgrading: false.into(),
                export_holds: 0.into(),
                quitting: 0.into(),
                folder: Mutex::default(),
                folder_stale: false.into(),
            };
            DocView::new(1, Arc::new(shared), None, 1, cx)
        });
        let mut gaps = Vec::new();
        for scale in [1.25, 1.75] {
            window.with(move |cx| cx.set_headless_scale(scale));
            let until = Instant::now() + Duration::from_secs(10);
            let nodes = loop {
                let (tx, rx) = std::sync::mpsc::channel();
                window.with(move |cx| {
                    let ready = cx.scale_factor() == scale && cx.flush_now();
                    let _ = tx.send(ready.then(|| olo_kit::agent::tree(cx).nodes));
                });
                if let Some(nodes) = rx.recv_timeout(until.saturating_duration_since(Instant::now())).expect("the window takes the scale") {
                    break nodes;
                }
            };
            // The lower indent handles reach the foot of the ruler. The text starts two frame lines inside the scroll view.
            let indent = nodes.iter().find(|n| n.name.as_deref() == Some("Left Indent")).unwrap();
            let text = nodes.iter().find(|n| n.role == "TextInput").unwrap();
            let gap = (text.y * scale).round() - 2.0 * style::line_pixels(scale) - ((indent.y + indent.height) * scale).round();
            if gap != 0.0 {
                gaps.push((scale, gap));
            }
        }
        window.close();
        assert!(gaps.is_empty(), "space below the ruler (scale, device pixels): {gaps:?}");
    }

    use std::{
        path::{Path, PathBuf},
        sync::mpsc,
        time::Duration,
    };

    use super::{
        After, Align, Arc, Asked, ClipboardEntry, ClipboardItem, Common, DocMsg, DocView, EditorHost as _, Format, Hub, Misspelled, Mutex, Ordering, PanelWindow, Purpose, Run, SavedDoc, Shared,
        Stamp, Style, ToHub, WindowOptions, Work, doc, file_panel, fonts, stamp, to_hub,
    };
    use olo_kit::{Cx, View, WindowHandle, widgets::Unsaved, words::tr};

    mod export_work;
    mod save_all_acts;

    /// Ends a test whose window never answers; no test waits this long.
    const HANG_GUARD: Duration = Duration::from_secs(75);

    fn shared() -> Arc<Shared> {
        let fonts = fonts::Fonts { families: Vec::new(), groups: Vec::new() };
        Arc::new(Shared {
            common: Mutex::new(Common { search: Default::default(), spelling: false, fonts }),
            ruler: true.into(),
            tool_bars: true.into(),
            saving: Mutex::default(),
            upgrading: false.into(),
            export_holds: 0.into(),
            quitting: 0.into(),
            folder: Mutex::default(),
            folder_stale: false.into(),
        })
    }

    /// A document's window, reading `path` if it is given one, as the
    /// app opens it.
    fn open(path: Option<&Path>) -> WindowHandle<DocView> {
        let path = path.map(Path::to_owned);
        olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| {
            let mut d = DocView::new(1, shared(), path.clone(), 1, cx);
            if let Some(path) = path {
                d.load(path, cx);
            }
            d
        })
    }

    /// Something done in the window, on its looper, after everything
    /// sent to it so far: what it gave.
    fn on<R: Send + 'static>(window: &WindowHandle<DocView>, f: impl FnOnce(&mut DocView, &mut Cx<DocView>) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        window.update(move |d, cx| {
            let _ = tx.send(f(d, cx));
        });
        rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the document's window")
    }

    /// Waits for the window's workers: its file read, its styles looked
    /// at, what each format keeps worked out, its save answered. The window says when the last has
    /// (`DocView::tell_rest`).
    fn settled(window: &WindowHandle<DocView>, road: &str) {
        let (tx, rx) = mpsc::channel();
        window.update(move |d, _| {
            d.at_rest.push(tx);
            d.tell_rest();
        });
        rx.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("{road}: hit the hang guard waiting for the document's window to come to rest"));
    }

    /// The Save panel checks of names in a test's folder: each told to
    /// the test as it starts, and the first held till the test lets it
    /// go.
    struct Gate {
        dir: PathBuf,
        entered: mpsc::Sender<PathBuf>,
        hold: Option<mpsc::Receiver<()>>,
    }

    static GATES: std::sync::Mutex<Vec<Gate>> = std::sync::Mutex::new(Vec::new());

    /// A Save panel check of `path` starts (on the panel's worker): told
    /// to its test, and held if its test asked (`gate_next`).
    pub(super) fn check_gate(path: &Path) {
        let hold = {
            let mut gates = GATES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(gate) = gates.iter_mut().find(|g| path.starts_with(&g.dir)) else { return };
            let _ = gate.entered.send(path.to_owned());
            gate.hold.take()
        };
        if let Some(hold) = hold {
            let _ = hold.recv_timeout(HANG_GUARD);
        }
    }

    /// The Save panel checks of names in `dir` from now: the next one
    /// held till the first sender sends or goes, and each check's name
    /// sent to the receiver as it starts.
    fn gate_next(dir: &Path) -> (mpsc::Sender<()>, mpsc::Receiver<PathBuf>) {
        let (release, hold) = mpsc::channel();
        let (entered, checks) = mpsc::channel();
        let mut gates = GATES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        gates.retain(|g| g.dir != dir);
        gates.push(Gate { dir: dir.to_owned(), entered, hold: Some(hold) });
        (release, checks)
    }

    /// The name of the next Save panel check to start.
    fn check_entered(checks: &mpsc::Receiver<PathBuf>) -> PathBuf {
        checks.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the Save panel's check to start")
    }

    /// Holds the next worker the window starts (a read, a save) before
    /// it touches the file, until the test gives its word (`released`).
    fn hold_next(window: &WindowHandle<DocView>) -> mpsc::Sender<()> {
        let (release, held) = mpsc::channel();
        on(window, move |d, _| d.held = Some(held));
        release
    }

    /// Told once the window's next stamp worker has taken its stamp.
    fn stamp_taken(window: &WindowHandle<DocView>) -> mpsc::Receiver<()> {
        let (tell, taken) = mpsc::channel();
        on(window, move |d, _| d.stamp_taken = Some(tell));
        taken
    }

    /// Told once the window has taken its next writer's answer.
    fn saved_next(window: &WindowHandle<DocView>) -> mpsc::Receiver<()> {
        let (tell, saved) = mpsc::channel();
        on(window, move |d, _| d.saved_tell = Some(tell));
        saved
    }

    /// Lets a held worker go, and waits for the window to take its
    /// answer. (Asked for before the worker goes: a window that closes
    /// on that answer can't be asked after.)
    fn released(window: &WindowHandle<DocView>, release: mpsc::Sender<()>, road: &str) {
        let (tx, rest) = mpsc::channel();
        on(window, move |d, _| d.at_rest.push(tx));
        let _ = release.send(());
        rest.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("{road}: hit the hang guard waiting for the held worker's answer"));
    }

    /// Runs `f` on an open window, or returns `None` if the window has closed.
    fn answer<R: Send + 'static>(window: &WindowHandle<DocView>, f: impl FnOnce(&mut DocView) -> R + Send + 'static) -> Option<R> {
        let (tx, rx) = mpsc::channel();
        window.update(move |d, _| {
            let _ = tx.send(f(d));
        });
        // A closed window drops what is sent to it, and the sender with it.
        match rx.recv_timeout(HANG_GUARD) {
            Ok(answer) => Some(answer),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("hit the hang guard waiting for the document's window"),
        }
    }

    /// A document's window whose first read of `path` is held before it
    /// touches the file, until the test gives its word (`released`).
    fn open_reading(path: &Path) -> (WindowHandle<DocView>, mpsc::Sender<()>) {
        let (release, held) = mpsc::channel();
        let path = path.to_owned();
        let window = olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| {
            let mut d = DocView::new(1, shared(), Some(path.clone()), 1, cx);
            d.held = Some(held);
            d.load(path, cx);
            d
        });
        (window, release)
    }

    /// Stops a window's looper until the test gives its word on the
    /// sender returned. What is sent to the window meanwhile waits in
    /// its queue, in the order sent.
    fn paused<V: View>(window: &WindowHandle<V>) -> mpsc::Sender<()> {
        let (go, held) = mpsc::channel::<()>();
        let (stopped, there) = mpsc::channel();
        window.with(move |_| {
            let _ = stopped.send(());
            let _ = held.recv_timeout(HANG_GUARD);
        });
        there.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for a window to stop");
        go
    }

    /// Waits until a window has closed and its looper has ended.
    fn ended<V: View>(window: &WindowHandle<V>, road: &str) {
        let (tx, rx) = mpsc::channel();
        window.looper().on_end(move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("{road}: hit the hang guard waiting for the window to close"));
    }

    /// Close every remaining window, including alerts that outlive
    /// their documents, and wait for their loopers to end.
    fn close_what_is_left() {
        let loopers = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            let _ = reply.send(cx.looper().handle());
            cx.close_window();
        });
        for looper in loopers {
            let (tx, rx) = mpsc::channel();
            looper.on_end(move || {
                let _ = tx.send(());
            });
            rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for a window left open to close");
        }
    }

    /// Runs the calling test as a program of its own. A program runs
    /// once in a process, and the other tests share the lint's, which
    /// stays with no window open and gives an app's messages nowhere to
    /// go. A test of what StyledEdit does as its last window closes, or
    /// of what the app does with what its windows send it, runs itself
    /// again as a child process. True in the child, where the test goes
    /// on. False in the parent, which has checked that the child passed.
    fn own_program(test: &str) -> bool {
        olo_kit::lint::own_program(&format!("tests::{test}")).is_none()
    }

    /// A test that asks what all the windows show (`said`, `values`)
    /// needs its own program. A failed test can leave an alert open.
    /// Give Go To private settings for the folders it remembers too.
    /// The parent removes them when the child exits.
    fn panel_lint() -> Option<olo_kit::lint::Lint> {
        let mut config = None;
        let ran = olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let dir = config.insert(crate::test_dir::new("se-places-"));
            child.env("XDG_CONFIG_HOME", dir.path());
        });
        ran.is_none().then(olo_kit::lint::Lint::new)
    }

    /// Starts StyledEdit as a program of the test's own: it ends with
    /// its last window, and what its windows and workers send the app
    /// reaches a hub, as in `main`. The receiver hears when the program
    /// has ended.
    fn styled_edit() -> mpsc::Receiver<()> {
        olo_kit::lint::program_that_ends(|app| {
            let mut hub = Hub::new(shared());
            hub.serve(app);
            olo_kit::message_handler(app, move |message, _| hub.message(message));
        })
    }

    /// Runs `f` on the app's looper with the hub after everything sent to
    /// the app so far, and returns its result. If the program has already
    /// ended, the test fails here.
    fn hub<R: Send + 'static>(f: impl FnOnce(&mut Hub) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        to_hub(ToHub::Test(Box::new(move |hub| {
            let _ = tx.send(f(hub));
        })));
        rx.recv_timeout(HANG_GUARD).expect("StyledEdit ended with something still to do, or hit the hang guard")
    }

    /// The documents the app has open: the file each shows, and its
    /// window.
    fn documents() -> Vec<(Option<PathBuf>, WindowHandle<DocView>)> {
        hub(|hub| hub.docs.iter().map(|d| (d.path.clone(), d.window.clone())).collect())
    }

    fn files(documents: &[(Option<PathBuf>, WindowHandle<DocView>)]) -> Vec<Option<PathBuf>> {
        documents.iter().map(|(path, _)| path.clone()).collect()
    }

    /// Opens `path` as the app does, and returns its document's window
    /// once the file is read.
    fn opened(path: &Path) -> WindowHandle<DocView> {
        to_hub(ToHub::Open(path.to_owned()));
        let (_, window) = documents().into_iter().find(|(shown, _)| shown.as_deref() == Some(path)).expect("the app opened no document for the file");
        settled(&window, "opened by the app");
        window
    }

    /// Opens the document's Open or Import panel and has `path` chosen in
    /// it as the document closes: the answer waits in the panel's box
    /// when the window goes. Returns once the app has taken what the
    /// closing sent it, and the window and its panel have closed.
    ///
    /// The window's looper is kept a moment after its window has closed,
    /// until the app has taken those messages. It can last that long by
    /// itself, and the app then finds a document whose window has closed
    /// and whose looper still runs. Kept here, that happens every time.
    fn chosen_as_it_closed(window: &WindowHandle<DocView>, purpose: Purpose, path: &Path) {
        let (panel, answer) = on(window, move |d, cx| {
            d.ask_panel(purpose, cx);
            let panel = d.panels.last().expect("the panel it opened");
            match &panel.window {
                PanelWindow::File(window) => (window.clone(), panel.answer.clone()),
                PanelWindow::Print(_) => unreachable!("a file panel was asked for"),
            }
        });
        // (What the panel does with a file chosen in it. The panel then
        // wakes the window. Here the close comes first, so the wake would
        // go with the window, and the test sends none.)
        assert!(answer.put(Asked::File(purpose, Some(path.to_owned()))).is_none(), "the document's box was marked before the document closed");
        let (go, held) = mpsc::channel::<()>();
        let (closed, there) = mpsc::channel();
        window.with(move |cx| {
            cx.close_window();
            // (Put off on the window's looper: it runs once the window
            // has closed, before the looper looks at anything else.)
            cx.looper().defer(move |_| {
                let _ = closed.send(());
                let _ = held.recv_timeout(HANG_GUARD);
            });
        });
        there.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the document to close");
        hub(|_| ());
        let _ = go.send(());
        ended(window, "a document closed with a file chosen in its panel");
        ended(&panel, "the panel of a document that closed");
    }

    /// Holds the next import's worker before it reads the file, until
    /// the test gives its word on the sender. The receiver hears when
    /// the worker's answer is on its way to the app.
    fn hold_import() -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (release, held) = mpsc::channel();
        let (told, answered) = mpsc::channel();
        hub(move |hub| hub.held = Some((held, told)));
        (release, answered)
    }

    /// Lets a held import go and waits until the app has taken its
    /// answer.
    fn imported(release: mpsc::Sender<()>, answered: mpsc::Receiver<()>) {
        let _ = release.send(());
        answered.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the import's worker");
        hub(|_| ());
    }

    /// Presses Save in a Save As panel, and Replace when the name is
    /// that of a file that is there.
    /// Save pressed on `panel`, once its check of the name has answered
    /// (the name is the document's own: it asks about replacing it).
    fn asked(panel: &WindowHandle<file_panel::PanelView>) {
        panel.messenger().send(file_panel::PanelMsg::Save);
        let (tx, rx) = mpsc::channel();
        panel.update(move |v, _| {
            v.at_rest(Box::new(move || {
                let _ = tx.send(());
            }))
        });
        rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for a Save panel's check");
    }

    /// A name chosen in `panel`: Save, then Replace on its question.
    fn choose(panel: &WindowHandle<file_panel::PanelView>) {
        asked(panel);
        panel.messenger().send(file_panel::PanelMsg::Replace(true));
    }

    fn closed(window: &WindowHandle<DocView>) -> bool {
        answer(window, |_| ()).is_none()
    }

    /// Types `more` at the end of the document.
    fn typed(d: &mut DocView, more: &str) {
        let at = d.doc.text().len();
        let change = d.doc.replace(at..at, more, at..at);
        d.changed(change, at + more.len()..at + more.len());
    }

    /// Stands for a read of the window's file that is under way, whose
    /// answer the test holds and gives by hand.
    fn reading(window: &WindowHandle<DocView>) {
        on(window, |d, _| d.work = Work::Reading(d.path.clone().expect("a document with a file")));
    }

    /// Every sentence the program's windows show, as agents read them:
    /// the document's window and any alert over it.
    fn window_words() -> Vec<Vec<String>> {
        let trees = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            cx.flush_then(move |cx| {
                let _ = reply.send(olo_kit::agent::tree(cx));
            });
        });
        trees.into_iter().map(|tree| tree.nodes.into_iter().filter_map(|n| n.name).collect()).collect()
    }

    /// One alert must show both the file name and the reason.
    #[track_caller]
    fn assert_import_error(title: &str, reason: &str) {
        let windows = window_words();
        let alerts = windows.iter().filter(|lines| lines.iter().any(|line| line.contains(title))).collect::<Vec<_>>();
        assert_eq!(alerts.len(), 1, "{title}: {windows:?}");
        assert!(alerts[0].iter().any(|line| line.contains(reason)), "{reason}: {windows:?}");
    }

    fn said() -> Vec<String> {
        window_words().into_iter().flatten().collect()
    }

    fn says(text: &str) -> bool {
        said().iter().any(|line| line.contains(text))
    }

    /// How many of the sentences the windows show hold `text`.
    fn said_times(text: &str) -> usize {
        if let Some((title, reason)) = text.split_once("\n\n") {
            return window_words().iter().filter(|lines| lines.iter().any(|line| line.contains(title)) && lines.iter().any(|line| line.contains(reason))).count();
        }
        said().iter().filter(|line| line.contains(text)).count()
    }

    /// Every value the program's windows show, as agents read them: a
    /// field's text, a pop-up's choice.
    fn values() -> Vec<String> {
        let trees = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            cx.flush_then(move |cx| {
                let _ = reply.send(olo_kit::agent::tree(cx));
            });
        });
        trees.into_iter().flat_map(|tree| tree.nodes).filter_map(|n| n.value.map(|v| v.to_string())).collect()
    }

    fn shows_value(value: &str) -> bool {
        values().iter().any(|v| v == value)
    }

    /// Whether the document can be changed: commands that a person
    /// finds greyed on one that can't be, given by name as an agent
    /// gives them, change it. (Insert Table and Wrap, which have no
    /// check of their own; a size no menu holds, with everything
    /// selected; and Clear.)
    fn can_be_changed(window: &WindowHandle<DocView>) -> bool {
        on(window, |d, cx| {
            let before = (d.doc.text().to_owned(), d.doc.generation);
            for command in ["table:insert", "wrap", "select-all", "size:13.125", "clear"] {
                d.command(command, cx);
            }
            before != (d.doc.text().to_owned(), d.doc.generation)
        })
    }

    /// A styled document, “Agenda” in bold, in a file of its own.
    fn styled(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let bold = vec![Run { len: 6, style: Style { bold: true, ..Style::default() } }];
        doc::legacy(&path, "Agenda", &bold, &[], Align::Left, true, None).unwrap();
        path
    }

    /// A styled document in a file of its own, its stored styles then
    /// damaged as a torn write leaves them.
    fn damaged(dir: &Path, name: &str) -> PathBuf {
        let path = styled(dir, name);
        doc::testing::damage_styles(&path);
        path
    }

    /// The text `path` holds.
    fn text_in(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// What a window restores from: one document over `path`, with
    /// nothing unsaved or (`unsaved`) with unsaved changes (“Agenda”,
    /// plain), as a build from before this one wrote it, or as this one
    /// does when it knew the styles of the file to be unreadable.
    fn saved_window(path: &Path, unsaved: bool, known_unreadable: bool) -> serde_json::Value {
        let mut state = serde_json::json!({ "path": path, "untitled": 1, "edited": null, "align": "Left", "wrap": true, "selection": [0, 0] });
        if unsaved {
            state["edited"] = serde_json::json!(["Agenda", [{ "len": 6, "style": Style::default() }]]);
        }
        if known_unreadable {
            state["styles_unreadable"] = true.into();
        }
        state
    }

    fn unsaved_over(path: &Path, known_unreadable: bool) -> serde_json::Value {
        saved_window(path, true, known_unreadable)
    }

    /// Makes `path` a folder that can, or can't, be searched.
    fn searchable(path: &Path, yes: bool) {
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(if yes { 0o700 } else { 0o000 })).unwrap();
    }

    /// The windows a restore opens for `state`.
    fn restored(state: serde_json::Value) -> Hub {
        let mut hub = Hub::new(shared());
        hub.restore(serde_json::from_value::<Vec<SavedDoc>>(state).unwrap());
        hub
    }

    /// The status line of a file that can't be written, and of one whose
    /// styles couldn't be read besides, in the language the test runs in.
    fn read_only_said() -> String {
        format!("   {}", tr("Read-only"))
    }

    fn unreadable_said() -> String {
        format!("{}   {}", read_only_said(), tr("Styles unreadable"))
    }

    /// The first line of the alert about `name`'s styles.
    fn alert_about(name: &str) -> String {
        olo_kit::tr!("The styles of “{}” couldn’t be read.", name)
    }

    /// What the window shows of a file whose styles it couldn't read,
    /// and that its text is as it was.
    fn assert_kept_as_read(window: &WindowHandle<DocView>, road: &str) {
        assert!(!can_be_changed(window), "{road}: the document could be changed over styles that weren’t read");
        assert_eq!(on(window, |d, _| d.doc.text().to_owned()), "Agenda", "{road}");
        assert!(says(&unreadable_said()), "{road}: the status line doesn’t say so: {:?}", said());
    }

    /// On a disk that keeps no attributes (FAT32, exFAT, NFSv3), a Save
    /// writes the text and says once in the window that the header and
    /// footer weren't kept, which stay in the window. Before, the save
    /// failed and kept nothing; said at every Save, the alert would nag.
    /// A save as the window closes or reverts stops there, the window
    /// open with them in it and the alert its own, and the next Close
    /// closes: closed at once, they went with no alert to read; reverted,
    /// they were read away from a file that hasn't them.
    #[test]
    fn a_disk_without_attributes_saves_the_text_and_says_once_the_header_and_footer_werent_kept() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        doc::testing::refuse_attributes_in(scratch.path());
        let said_about = super::page_not_kept_said("Minutes.md", false);
        let title = said_about.split("\n\n").next().unwrap().to_owned();
        let opened = |name: &str| {
            let path = scratch.path().join(name);
            std::fs::write(&path, "Agenda").unwrap();
            let window = open(Some(&path));
            settled(&window, "opened");
            (path, window)
        };
        let headed = |window: &WindowHandle<DocView>, more: &'static str| {
            on(window, move |d, _| {
                typed(d, more);
                d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
                d.doc.wrap = false;
            })
        };
        // As a person answers Save to the question a Close or Revert asks.
        let saved_before = |window: &WindowHandle<DocView>, after: After| {
            let release = hold_next(window);
            on(window, move |d, cx| d.answer_question(after, Unsaved::Save, cx));
            released(window, release, "answered Save");
        };
        let kept_in_window = |window: &WindowHandle<DocView>| answer(window, |d| !d.doc.edited() && d.doc.page.is_some());

        let (path, window) = opened("Minutes.md");
        headed(&window, " for Monday");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        settled(&window, "saved");
        assert_eq!(kept_in_window(&window), Some(true), "unsaved, or the header and footer left the window");
        headed(&window, " and Tuesday");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        settled(&window, "saved again");
        assert_eq!(said_times(&title), 1, "{:?}", said());
        headed(&window, " and Friday");
        saved_before(&window, After::Close);
        assert_eq!(text_in(&path), "Agenda for Monday and Tuesday and Friday");
        assert!(closed(&window), "said once already, a save as the window closed didn’t close it");

        // Said first by a save as it closes: the window stays.
        let (path, window) = opened("Notes.md");
        headed(&window, " for Monday");
        saved_before(&window, After::Close);
        assert_eq!(text_in(&path), "Agenda for Monday");
        assert_eq!(kept_in_window(&window), Some(true), "the window closed over the alert, or the header and footer left it");
        for paragraph in super::page_not_kept_said("Notes.md", false).split("\n\n") {
            assert!(says(paragraph), "the alert doesn’t say “{paragraph}”: {:?}", said());
        }
        on(&window, |d, cx| d.command("close", cx));
        assert!(closed(&window), "the next Close didn’t close");

        // And as it reverts: the text is saved, and nothing is read away.
        let (path, window) = opened("Plans.md");
        headed(&window, " for Monday");
        saved_before(&window, After::Revert);
        assert_eq!(text_in(&path), "Agenda for Monday");
        assert_eq!(kept_in_window(&window), Some(true), "reverted over the alert, or the header and footer left the window");
        // Restored after an upgrade: clean, with them, and not said again
        // at its next save.
        let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        window.close();
        let hub = restored(serde_json::json!([state]));
        let back = &hub.docs[0].window;
        settled(back, "restored");
        assert_eq!(kept_in_window(back), Some(true), "restored without the header and footer it showed, or unsaved");
        headed(back, " and Tuesday");
        on(back, |d, cx| d.save(None, After::Nothing, cx));
        settled(back, "saved after the restore");
        assert_eq!(text_in(&path), "Agenda for Monday and Tuesday");
        assert_eq!(said_times(&title), 0, "said again after the restore: {:?}", said());
        back.close();

        // Too long to be kept beside any file (design ruling on finding
        // 12), on a disk that keeps attributes: the text is saved, nothing
        // beside it, and the alert says why, once.
        let roomy = tempfile::tempdir().unwrap();
        let path = roomy.path().join("Long.md");
        std::fs::write(&path, "Agenda").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        let long = doc::Page { header: std::array::from_fn(|_| "😀".repeat(doc::PAGE_PART + 1)), footer: std::array::from_fn(|_| "😀".repeat(doc::PAGE_PART + 1)) };
        let why = super::page_not_kept_said("Long.md", true).split("\n\n").nth(1).unwrap().to_owned();
        for more in [" for Monday", " and Tuesday"] {
            let long = long.clone();
            on(&window, move |d, cx| {
                typed(d, more);
                d.doc.page = Some(long);
                d.save(None, After::Nothing, cx);
            });
            settled(&window, "saved");
        }
        assert_eq!(text_in(&path), "Agenda for Monday and Tuesday");
        assert_eq!(doc::load(&path).unwrap().page, None, "a header and footer past the bound was kept beside the file");
        assert_eq!(kept_in_window(&window), Some(true), "unsaved, or the header and footer left the window");
        assert_eq!(said_times(&why), 1, "{:?}", said());
        window.close();
    }

    #[test]
    fn a_new_markdown_document_declines_pictures_before_the_cache_write() {
        use olo_kit::{DropOffer, FileDropEvent, lint, point, px};
        if crate::pictures::tests::own_cache(std::thread::current().name().unwrap()).is_some() {
            return;
        }
        let _lint = lint::Lint::new();
        let mut hub = Hub::new(shared());
        hub.new_doc();
        let window = &hub.docs[0].window;
        let takes = |name: &str| {
            let field = lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "TextInput").unwrap());
            let position = point(px(field.x + 16.), px(field.y + 4.));
            let offer = DropOffer { types: vec![format!(r#"application/octet-stream;name="{name}""#)], copy: true, ..Default::default() };
            let (released, send) = FileDropEvent::receiving(position, name.into());
            for event in [FileDropEvent::Offered { offer, position }, released] {
                lint::drawn(window, move |cx| cx.headless_drop(event)).recv_timeout(HANG_GUARD).unwrap();
            }
            lint::drawn(window, |_| ());
            !send.is_canceled()
        };
        assert!(!takes("sun.PNG"), "Markdown accepted a picture it cannot insert");
        assert!(takes("Notes.md"), "a document should still open");
        assert!(on(window, |d, cx| d.command("language:styled", cx)));
        assert!(takes("sun.PNG"), "a styled document can insert a picture");
        window.close();
    }

    #[test]
    fn a_utf8_signature_stays_before_text_typed_at_home() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Hello.txt");
        let original = "\u{feff}Héllo\u{feff}\n";
        std::fs::write(&path, original).unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        for key in ["home", "a->A"] {
            olo_kit::lint::drawn(&window, move |cx| cx.headless_key(key)).recv_timeout(HANG_GUARD).unwrap();
        }
        assert!(on(&window, |d, cx| d.command("save", cx)));
        settled(&window, "saved");
        assert_eq!(text_in(&path), "\u{feff}AHéllo\u{feff}\n");
        assert!(on(&window, |d, cx| d.command("undo", cx)));
        assert_eq!(on(&window, |d, _| (d.doc.text().to_owned(), d.bytes())), ("Héllo\u{feff}\n".into(), 0..0));
        let state = on(&window, |d, cx| d.save_state(cx)).unwrap();
        window.close();
        let hub = restored(serde_json::json!([serde_json::from_str::<serde_json::Value>(&state).unwrap()]));
        let back = &hub.docs[0].window;
        settled(back, "restored");
        assert!(on(back, |d, cx| d.command("save", cx)));
        settled(back, "saved after Undo");
        assert_eq!(text_in(&path), original);
        back.close();

        // Older snapshots included the signature in both the style runs and the selection.
        let mut old = saved_window(&path, true, false);
        old["edited"] = serde_json::json!([original, [Run { len: 6, style: Style { bold: true, ..Style::default() } }, Run { len: 7, style: Style::default() }]]);
        old["selection"] = serde_json::json!([3, 6]);
        let hub = restored(serde_json::json!([old]));
        let back = &hub.docs[0].window;
        settled(back, "restored an older snapshot");
        assert_eq!(on(back, |d, _| (d.selected_text().to_owned(), d.bytes())), ("Hé".into(), 0..3));
        assert!(on(back, |d, _| d.doc.style_at(3).bold && !d.doc.style_at(4).bold));
        back.close();
    }

    /// A document in a folder whose name isn't UTF-8 keeps its unsaved
    /// work through an upgrade, and the file it read, opened there or
    /// through a link of a UTF-8 name. Before, its window's snapshot
    /// couldn't be written, and the upgrade lost the document with its
    /// changes.
    #[test]
    fn a_document_in_a_folder_named_beyond_utf8_survives_an_upgrade() {
        use std::os::unix::ffi::OsStrExt as _;
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let folder = scratch.path().join(std::ffi::OsStr::from_bytes(b"Caf\xe9"));
        std::fs::create_dir(&folder).unwrap();
        let notes = folder.join("Notes.md");
        std::fs::write(&notes, "Agenda").unwrap();
        // (And through a link of a UTF-8 name: the file it read is kept
        // by its real name, so Save All still knows it as its own.)
        let alias = scratch.path().join("Cafe");
        std::os::unix::fs::symlink(&folder, &alias).unwrap();
        for path in [notes.clone(), alias.join("Notes.md")] {
            let window = open(Some(&path));
            settled(&window, "opened");
            on(&window, |d, _| typed(d, " for Monday"));
            let known = on(&window, |d, _| d.known.clone());
            assert_eq!(known.as_ref().map(|(_, entry)| entry), Some(&notes), "the window doesn’t know the file it read");
            let state = on(&window, |d, cx| d.save_state(cx)).expect("no snapshot: the upgrade would lose the document");
            window.close();
            let hub = restored(serde_json::json!([serde_json::from_str::<serde_json::Value>(&state).unwrap()]));
            let back = &hub.docs[0].window;
            settled(back, "restored");
            let shown = on(back, |d, _| (d.doc.text().to_owned(), d.doc.edited(), d.path.clone(), d.known.clone()));
            assert_eq!(shown, ("Agenda for Monday".to_owned(), true, Some(path), known));
            back.close();
        }
    }

    /// A Markdown document saved through a link still uses the pictures
    /// in its real folder even when its name isn't UTF-8.
    #[test]
    fn a_document_saved_through_a_link_into_a_folder_named_beyond_utf8_keeps_its_picture() {
        use std::os::unix::ffi::OsStrExt as _;
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let folder = scratch.path().join(std::ffi::OsStr::from_bytes(b"Caf\xe9"));
        let misread = scratch.path().join("Caf\u{FFFD}");
        let printer = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png")).unwrap();
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        for (dir, picture) in [(&folder, printer.clone()), (&misread, other.into_inner())] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("printer.png"), picture).unwrap();
        }
        std::fs::write(folder.join("note.md"), "![p](printer.png)\n").unwrap();
        let reports = scratch.path().join("Reports");
        std::os::unix::fs::symlink(&folder, &reports).unwrap();
        let window = open(Some(&reports.join("note.md")));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, "Seen.\n"));
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        settled(&window, "saved");
        assert!(!on(&window, |d, _| d.doc.edited()), "not saved: {:?}", said());
        let out = scratch.path().join("note.rtf");
        let to = out.clone();
        on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Rtf), Some(to), cx));
        settled(&window, "exported");
        let rich = olo_richtext::read_rtf(&std::fs::read(&out).unwrap()).unwrap();
        // (In its line, beside the words after it.)
        let picture = rich.paragraphs.iter().flat_map(|p| p.picture.iter().chain(p.spans.iter().filter_map(|s| s.picture.as_ref()))).next().expect("no picture exported");
        assert_eq!(picture.data, printer, "another file exported for its picture");
        window.close();
    }

    /// Whether the windows show `text` once `window` is at rest (its
    /// workers' answers taken: a panel opened, a question asked, a refusal
    /// said) and every window has drawn what changed (`said`).
    fn shown(window: &WindowHandle<DocView>, text: &str) {
        panel_settled(window);
        assert!(says(text), "“{text}” isn’t shown: {:?}", said());
    }

    /// The window at rest, and its Save panel's folder listed and checks
    /// answered if one is open (the panel lists and looks at a name on a
    /// worker, and one opened again waits for its notes first): that
    /// panel.
    fn panel_settled(window: &WindowHandle<DocView>) -> Option<WindowHandle<file_panel::PanelView>> {
        settled(window, "showing");
        let panel = on(window, |d, cx| {
            // An edit can reach the test before the next draw starts
            // the format check. Start it here if it is still due.
            d.note_keeps(cx);
            d.saving.as_ref().and_then(|s| s.window.clone())
        })?;
        settled(window, "checking formats");
        let (tx, rest) = mpsc::channel();
        panel.update(move |v, _| {
            v.at_rest(Box::new(move || {
                let _ = tx.send(());
            }))
        });
        // (Disconnected: the panel answered, and closed.)
        if let Err(mpsc::RecvTimeoutError::Timeout) = rest.recv_timeout(HANG_GUARD) {
            panic!("hit the hang guard waiting for the Save panel’s checks");
        }
        settled(window, "showing");
        Some(panel)
    }

    /// The second name a document's question names first, in the
    /// person's language.
    fn second_of(name: &str) -> String {
        crate::entry::second_names(std::ffi::OsStr::new(name)).next().unwrap().into_string().unwrap()
    }

    /// The Save panel's question whether to replace `name`, in the
    /// language the test runs in.
    fn replace_said(name: &str) -> String {
        olo_kit::tr!("“{}” already exists. Replace it?", name)
    }

    /// The Save panel the window has open.
    fn save_panel(window: &WindowHandle<DocView>) -> WindowHandle<file_panel::PanelView> {
        on(window, |d, _| d.saving.as_ref().and_then(|s| s.window.clone())).expect("no Save panel open")
    }

    /// `message` given to the Save panel, once it has taken it and its
    /// check of a name (on a worker) has answered, and the document's
    /// window has taken what the panel answered (or has closed, after a
    /// save that closes it).
    fn to_panel(window: &WindowHandle<DocView>, panel: &WindowHandle<file_panel::PanelView>, message: file_panel::PanelMsg) {
        panel.messenger().send(message);
        let (tx, rx) = mpsc::channel();
        panel.update(move |v, _| {
            v.at_rest(Box::new(move || {
                let _ = tx.send(());
            }))
        });
        // (Disconnected: the message answered the panel, which closed.)
        if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(HANG_GUARD) {
            panic!("hit the hang guard waiting for the Save panel");
        }
        let (tx, rx) = mpsc::channel();
        window.update(move |_, _| {
            let _ = tx.send(());
        });
        // (Disconnected: the save the answer made closed the window, as
        // one that closes it after does.)
        if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(HANG_GUARD) {
            panic!("hit the hang guard waiting for the document's window");
        }
    }

    /// The Save panel the window opened again, once it has asked what it
    /// asks (it looks at the name once its notes are in).
    fn reopened(window: &WindowHandle<DocView>) -> WindowHandle<file_panel::PanelView> {
        panel_settled(window).expect("no Save panel open again")
    }

    fn plain_text_said(name: &str) -> String {
        olo_kit::tr!("“{}” is a plain text file and can’t keep this document’s styles. Choose a format to save it in.", name)
    }

    /// An old document (its styles kept beside a plain text file by an
    /// older build) is never saved over its file as text alone. Save opens
    /// the Save panel saying why; saved as Plain Text under its own name,
    /// the panel first asks, naming where the original will be kept, and
    /// Replace keeps it there, styles and all. The window then shows what
    /// the file holds.
    #[test]
    fn an_old_document_saved_over_its_own_file_keeps_the_original_beside_it() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = styled(scratch.path(), "Minutes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        shown(&window, &plain_text_said("Minutes.txt"));
        assert_eq!(text_in(&path), "Agenda");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let second = second_of("Minutes.txt");
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second));
        // (Return: Replace.)
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&path), "Agenda for Monday");
        let original = doc::load(&scratch.path().join(&second)).unwrap();
        assert_eq!(original.text, "Agenda");
        assert!(original.runs.is_some_and(|runs| runs[0].style.bold), "the original kept without its styles");
        let now = on(&window, |d, _| (d.doc.text().to_owned(), d.doc.edited(), d.doc.is_plain(), d.path.clone()));
        assert_eq!(now, ("Agenda for Monday".to_owned(), false, true, Some(path)));
        window.close();
    }

    /// The system's calls, in a folder whose syncs fail.
    struct SyncFails;

    impl crate::entry::Calls for SyncFails {
        fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: crate::entry::How) -> std::io::Result<()> {
            crate::entry::System.rename(dir, from, to, how)
        }

        fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> std::io::Result<()> {
            crate::entry::System.link(dir, from, to)
        }

        fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> std::io::Result<()> {
            crate::entry::System.unlink(dir, name)
        }

        fn fsync(&self, _: std::os::fd::BorrowedFd) -> std::io::Result<()> {
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        }
    }

    /// A save whose folder can't be synced once the file is under its
    /// name isn't a save: the window stays unsaved, and says why, naming
    /// the file and where the original was kept. When the file replaced
    /// was another program's Rich Text, the window takes the new file as
    /// its own, and its next Save writes there without asking. Before,
    /// the sync's answer was never read, and the window was marked saved
    /// (and could close) over a file not sure to be on the disk.
    #[test]
    fn a_save_whose_folder_wont_sync_stays_unsaved() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = styled(scratch.path(), "Minutes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        shown(&window, &plain_text_said("Minutes.txt"));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let second = second_of("Minutes.txt");
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second));
        on(&window, |d, _| d.calls = Some(Box::new(SyncFails)));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let error = tr("The computer couldn’t read or write the file.");
        shown(&window, &olo_kit::tr!("“{}” couldn’t be saved.", "Minutes.txt"));
        assert!(says(error), "{:?}", said());
        assert!(says(&olo_kit::tr!("The original file was kept as “{}”.", second)), "{:?}", said());
        assert!(on(&window, |d, _| d.doc.edited()), "marked saved over a folder that wasn't synced");
        assert_eq!((text_in(&path), doc::load(&scratch.path().join(&second)).unwrap().text), ("Agenda for Monday".into(), "Agenda".into()));
        window.close();
        // From a window with nothing unsaved, through Save As: the new
        // file is the window's, unsaved, and Save is there to write it
        // again.
        let path = styled(scratch.path(), "Clean.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            d.calls = Some(Box::new(SyncFails));
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of("Clean.txt")));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("“{}” couldn’t be saved.", "Clean.txt"));
        assert!(says(error), "{:?}", said());
        assert!(on(&window, |d, _| d.doc.edited() && d.may_run("save")), "marked saved over a folder that wasn't synced, or Save greyed");
        assert_eq!(text_in(&path), "Agenda");
        window.close();
        // Another program's Rich Text, replaced after the question: the
        // window takes the file it wrote as its own, so the next Save
        // writes there without asking.
        let path = scratch.path().join("Theirs.rtf");
        std::fs::write(&path, b"{\\rtf1\\ansi\\deff0 Agenda}").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.calls = Some(Box::new(SyncFails));
            d.save(None, After::Nothing, cx);
        });
        shown(&window, &olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", "Theirs.rtf"));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &replace_said("Theirs.rtf"));
        to_panel(&window, &panel, file_panel::PanelMsg::Replace(true));
        shown(&window, &olo_kit::tr!("“{}” couldn’t be saved.", "Theirs.rtf"));
        assert!(says(error), "{:?}", said());
        on(&window, |d, cx| {
            d.calls = None;
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved");
        assert!(on(&window, |d, _| d.saving.is_none() && !d.doc.edited()), "Save asked again about the file the window wrote");
        assert_eq!(olo_richtext::check_mark(&std::fs::read(&path).unwrap(), &|| false), Ok(()));
        assert_eq!(doc::load(&path).unwrap().text, "Agenda for Monday");
        window.close();
    }

    /// A save whose new file another program wrote into before it went
    /// under the name is no save: the window keeps its changes and says
    /// it couldn't save, the file at the name is as it was, and the other
    /// program's bytes stay in the hidden file they were written into.
    /// Before, the new file went under the name with their bytes in it,
    /// and the window was marked saved.
    #[test]
    fn a_new_file_written_into_before_it_goes_in_is_no_save() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_owned();
        let path = styled(&dir, "Minutes.txt");
        let second = second_of("Minutes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second));
        let draft = |folder: &Path| std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()).find(|p| p.extension().is_some_and(|e| e == "saving"));
        let folder = dir.clone();
        let written = move || {
            use std::io::Write as _;
            std::fs::OpenOptions::new().append(true).open(draft(&folder).unwrap()).unwrap().write_all(b" and theirs").unwrap();
        };
        on(&window, move |d, _| d.calls = Some(Meanwhile::new(crate::entry::Step::Put, written, false)));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("“{}” couldn’t be saved.", "Minutes.txt"));
        let left = draft(&dir).expect("the modified draft disappeared");
        assert!(says(left.file_name().unwrap().to_str().unwrap()), "no way to find the modified draft: {:?}", said());
        assert!(!says("(os error"), "{:?}", said());
        assert!(says(&olo_kit::tr!("The original file was kept as “{}”.", second)), "{:?}", said());
        assert!(on(&window, |d, _| d.doc.edited()), "marked saved over a file another program wrote into");
        assert_eq!(text_in(&path), "Agenda");
        let theirs = std::fs::read_to_string(draft(&dir).expect("their bytes were removed")).unwrap();
        assert!(theirs.ends_with("for Monday and theirs"), "{theirs:?}");
        window.close();
    }

    /// The window's own name, where another program has put a folder
    /// since the file was read, is refused with the folder's reason; with
    /// nothing there, Save writes a new file. Before, the question that
    /// keeps the original was asked over the folder: the app's question
    /// came before any look at the name.
    #[test]
    fn the_windows_own_name_holding_a_folder_is_refused_and_once_free_is_saved() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let path = styled(dir, "Notes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("“{}” is a folder. Choose another name, or open the folder to save in it.", "Notes.txt"));
        assert!(!says(&olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of("Notes.txt"))), "{:?}", said());
        std::fs::remove_dir(&path).unwrap();
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&path), "Agenda for Monday");
        assert!(!dir.join(second_of("Notes.txt")).exists(), "an original was kept of nothing");
        window.close();
    }

    /// A restored window's look at its file counts only for the file the
    /// window knows as its own (findings 5 and 6). Restored from this
    /// build's snapshot of an old document opened through Alias.txt, its
    /// last style removed and the alias since pointed at a plain file,
    /// the window still knows Old.txt as old: Save As to Old.txt keeps its
    /// original. Restored from an older build's snapshot, which kept
    /// neither the file nor the folder entry, the look gives the window
    /// both from what it found: with the alias moved after the look,
    /// Old.txt is still the window's and keeps its original; moved before,
    /// the plain file is the window's, and Old.txt is asked about as any
    /// other file. A window that knows its entry and not its file (Rich
    /// Text, restored from an older build) and is restored again once the
    /// alias leads to a file with damaged styles stays a window that can be
    /// changed. Before, the plain file's look made the old document an
    /// ordinary one, and a look kept the file it found without its entry,
    /// so Old.txt was replaced with nothing kept.
    #[test]
    fn a_restored_windows_look_counts_only_for_its_own_file() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (old, plain, alias) = (dir.join("Old.txt"), dir.join("Plain.txt"), dir.join("Alias.txt"));
        std::fs::write(&plain, "Plain words").unwrap();
        let point_at = |link: &Path, to: &str| {
            let new = dir.join("Alias.new");
            std::os::unix::fs::symlink(to, &new).unwrap();
            std::fs::rename(&new, link).unwrap();
        };
        let point = |to: &str| point_at(&alias, to);
        let second = dir.join(second_of("Old.txt"));
        let fresh = || {
            let _ = std::fs::remove_file(&second);
            styled(dir, "Old.txt");
        };
        let save_as_old = |window: &WindowHandle<DocView>| {
            on(window, |d, cx| d.command("save-as", cx));
            settled(window, "the Save panel open");
            let panel = save_panel(window);
            to_panel(window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
            to_panel(window, &panel, file_panel::PanelMsg::GoTo(old.clone()));
            to_panel(window, &panel, file_panel::PanelMsg::Save);
            panel
        };
        let kept = |window: &WindowHandle<DocView>| {
            let panel = save_as_old(window);
            shown(window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of("Old.txt")));
            to_panel(window, &panel, file_panel::PanelMsg::Save);
            settled(window, "saved");
            let original = doc::load(&second).unwrap();
            assert!(original.text == "Agenda" && original.runs.is_some_and(|runs| runs[0].style.bold), "Old.txt’s original wasn’t kept");
        };
        // This build's snapshot, the alias pointed at the plain file before
        // the restore.
        fresh();
        point("Old.txt");
        let window = open(Some(&alias));
        settled(&window, "opened");
        on(&window, |d, cx| {
            d.command("select-all", cx);
            d.command("bold", cx);
        });
        assert!(on(&window, |d, _| d.doc.edited() && !d.doc.runs().iter().any(|r| r.style.bold)), "its last style wasn’t removed");
        let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        window.close();
        point("Plain.txt");
        let hub = restored(serde_json::json!([state]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored");
        kept(&window);
        window.close();
        // An older build's snapshot, the alias moved once the look is in.
        fresh();
        point("Old.txt");
        let hub = restored(serde_json::json!([unsaved_over(&alias, false)]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored");
        point("Plain.txt");
        kept(&window);
        window.close();
        // Moved before the look: the plain file is the window's.
        fresh();
        point("Plain.txt");
        let hub = restored(serde_json::json!([unsaved_over(&alias, false)]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored");
        let panel = save_as_old(&window);
        shown(&window, &replace_said("Old.txt"));
        assert!(!says(&olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of("Old.txt"))), "{:?}", said());
        to_panel(&window, &panel, file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        assert_eq!(on(&window, |d, _| d.own_entry.clone()), Some(std::fs::canonicalize(&plain).unwrap()));
        window.close();
        // An older build's snapshot over a Rich Text file through the
        // alias takes the file's entry and no identity. The window's own
        // snapshot, restored once the alias leads to a file whose styles
        // are damaged: that file's look says nothing of the window's, which
        // can still be changed.
        let report = dir.join("Report.rtf");
        let text = "Report";
        std::fs::write(&report, olo_richtext::write_rtf(&super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left)).unwrap()).unwrap();
        let rich = dir.join("Alias.rtf");
        point_at(&rich, "Report.rtf");
        let hub = restored(serde_json::json!([unsaved_over(&rich, false)]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored");
        assert_eq!(on(&window, |d, _| (d.own_entry.clone(), d.identity)), (Some(std::fs::canonicalize(&report).unwrap()), None));
        let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        window.close();
        damaged(dir, "Damaged.rtf");
        point_at(&rich, "Damaged.rtf");
        let hub = restored(serde_json::json!([state]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored");
        assert!(can_be_changed(&window), "another file’s damaged styles made the window read-only");
        window.close();
    }

    /// An old document opened through a link is that link's file, wherever
    /// the link leads later. Saved under the file's own name, the panel
    /// asks with the question that keeps the original beside it. Saved to a
    /// name that came to lead there after the panel asked, the save itself
    /// refuses, and the panel asks again with that question. Before, the
    /// window went by where the link led at the time, and the old file
    /// could be written over with nothing kept.
    #[test]
    fn an_old_document_opened_through_a_link_keeps_its_original() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let path = styled(dir, "Minutes.txt");
        let link = dir.join("Link.txt");
        let relink = |to: &str| {
            let new = dir.join("Link.new");
            std::os::unix::fs::symlink(to, &new).unwrap();
            std::fs::rename(&new, &link).unwrap();
        };
        relink("Minutes.txt");
        let window = open(Some(&link));
        settled(&window, "opened");
        let other = dir.join("Other.txt");
        std::fs::write(&other, "Their notes").unwrap();
        relink("Other.txt");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        shown(&window, &plain_text_said("Link.txt"));
        let panel = save_panel(&window);
        let second = second_of("Minutes.txt");
        let card = olo_kit::tr!("The original file will be kept in this folder as “{}”.", second);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(path.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &card);
        // The link, asked about as any file; it leads to the old file again
        // before Replace.
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(link.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &replace_said("Link.txt"));
        assert!(!says(&card), "{:?}", said());
        relink("Minutes.txt");
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &card);
        assert_eq!(text_in(&path), "Agenda");
        let again = save_panel(&window);
        to_panel(&window, &again, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&path), "Agenda for Monday");
        assert!(doc::load(&dir.join(&second)).unwrap().runs.is_some_and(|runs| runs[0].style.bold), "the original kept without its styles");
        assert_eq!(text_in(&other), "Their notes");
        window.close();
    }

    /// What another program does, once.
    type Doing = Box<dyn FnOnce() + Send>;

    /// The system's calls, with another program's `doing` before `step`
    /// of a save, once. With `stuck`, an exchange after the first fails:
    /// one that put out the wrong file can't be undone.
    struct Meanwhile {
        /// What other programs do before each step, once each.
        doing: std::sync::Mutex<Vec<(crate::entry::Step, Doing)>>,
        stuck: bool,
        /// Exchanges made since the first step (None: not reached yet).
        exchanges: std::sync::Mutex<Option<u32>>,
    }

    impl Meanwhile {
        fn new(step: crate::entry::Step, doing: impl FnOnce() + Send + 'static, stuck: bool) -> Box<Meanwhile> {
            Box::new(Meanwhile { doing: std::sync::Mutex::new(vec![(step, Box::new(doing))]), stuck, exchanges: std::sync::Mutex::new(None) })
        }

        /// And another program's `doing` before `step` too.
        fn then(self: Box<Self>, step: crate::entry::Step, doing: impl FnOnce() + Send + 'static) -> Box<Meanwhile> {
            self.doing.lock().unwrap().push((step, Box::new(doing)));
            self
        }
    }

    /// Another program's file with `text` put at `at`, whole, as an
    /// editor saves.
    fn put_theirs(at: &Path, text: &'static str) -> impl FnOnce() + Send + 'static {
        let at = at.to_owned();
        move || {
            let new = at.with_extension("new");
            std::fs::write(&new, text).unwrap();
            std::fs::rename(&new, &at).unwrap();
        }
    }

    impl crate::entry::Calls for Meanwhile {
        fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: crate::entry::How) -> std::io::Result<()> {
            // (Stuck: after the step, any exchange but the first fails.)
            if matches!(how, crate::entry::How::Exchange)
                && let Some(made) = self.exchanges.lock().unwrap().as_mut()
            {
                *made += 1;
                if self.stuck && *made > 1 {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
            }
            crate::entry::System.rename(dir, from, to, how)
        }

        fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> std::io::Result<()> {
            crate::entry::System.link(dir, from, to)
        }

        fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> std::io::Result<()> {
            crate::entry::System.unlink(dir, name)
        }

        fn before(&self, step: crate::entry::Step) {
            let doing = {
                let mut all = self.doing.lock().unwrap();
                all.iter().position(|(at, _)| *at == step).map(|at| all.remove(at).1)
            };
            if let Some(doing) = doing {
                doing();
                self.exchanges.lock().unwrap().get_or_insert(0);
            }
        }
    }

    /// Another program's file put at its path as a save lets go of the
    /// original it pinned (road c's last step).
    struct TakenAtLetGo(PathBuf);

    impl crate::entry::Calls for TakenAtLetGo {
        fn rename(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr, how: crate::entry::How) -> std::io::Result<()> {
            crate::entry::System.rename(dir, from, to, how)
        }

        fn link(&self, dir: std::os::fd::BorrowedFd, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> std::io::Result<()> {
            crate::entry::System.link(dir, from, to)
        }

        fn unlink(&self, dir: std::os::fd::BorrowedFd, name: &std::ffi::OsStr) -> std::io::Result<()> {
            crate::entry::System.unlink(dir, name)
        }

        fn before(&self, step: crate::entry::Step) {
            if step == crate::entry::Step::LetGo {
                let new = self.0.with_extension("new");
                std::fs::write(&new, "Their copy").unwrap();
                std::fs::rename(&new, &self.0).unwrap();
            }
        }
    }

    /// An old document opened through a link in another folder keeps its
    /// original beside the file the link leads to, and the question and
    /// the notice name that folder (design ruling on finding 26). With
    /// the question up, the link is pointed at another name of the same
    /// file in a third folder: Replace writes nothing, and the panel asks
    /// the ordinary question about the link, whose Cancel leaves both
    /// files as they were and neither folder with an original. Before,
    /// the question said “in this folder” of a folder the panel didn’t
    /// show, and Replace saved over whatever file the link led to then.
    /// A save that didn't finish says that folder too (refused as changed,
    /// an exchange that couldn't be undone, one undone with a file left
    /// over, a sync that failed): before, those said only the original's
    /// name.
    #[test]
    fn an_old_document_through_a_link_to_another_folder_says_where_its_original_goes() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = crate::test_dir::new("linked-document-");
        let dir = scratch.path();
        let deep = (0..16).fold(dir.to_owned(), |folder, _| folder.join("Archive ".repeat(12)));
        let (links, archive, other) = (dir.join("links"), deep.join("Archive 2026"), dir.join("other"));
        for folder in [&links, &archive, &other] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let minutes = styled(&archive, "Minutes.txt");
        let same = other.join("Minutes.txt");
        std::fs::hard_link(&minutes, &same).unwrap();
        let link = links.join("Notes.txt");
        let relink = |to: &Path| {
            let new = links.join("Notes.new");
            std::os::unix::fs::symlink(to, &new).unwrap();
            std::fs::rename(&new, &link).unwrap();
        };
        relink(&minutes);
        let window = open(Some(&link));
        settled(&window, "opened");
        let save_as = || {
            on(&window, |d, cx| d.command("save-as", cx));
            settled(&window, "the Save panel open");
            let panel = save_panel(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
            to_panel(&window, &panel, file_panel::PanelMsg::GoTo(link.clone()));
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            panel
        };
        on(&window, |d, _| typed(d, " for Monday"));
        let names: Vec<String> = crate::entry::second_names(std::ffi::OsStr::new("Minutes.txt")).take(2).map(|n| n.into_string().unwrap()).collect();
        let real = olo_kit::go_to::shown(&std::fs::canonicalize(&archive).unwrap());
        let panel = save_as();
        shown(&window, &olo_kit::tr!("The original file will be kept in “{}” as “{}”.", real, names[0]));
        let nodes = olo_kit::lint::drawn(&panel, |cx| olo_kit::agent::tree(cx).nodes);
        let bounds = &nodes[0];
        let question = nodes.iter().find(|node| node.role == "Alert").unwrap();
        assert!(question.value.as_deref().is_some_and(|s| s.contains(&real)));
        let row = nodes.iter().find(|node| node.role == "Row" && node.name.as_deref().is_some_and(|s| s.contains("Notes.txt")));
        assert!(
            bounds.height <= file_panel::PANEL_SIZE.1 && row.is_some_and(|r| !r.offscreen && r.height >= olo_kit::metrics::LIST_ROW && r.y + r.height <= question.y),
            "panel {} × {}, question at {} high {}, file row {row:?}",
            bounds.width,
            bounds.height,
            question.y,
            question.height
        );
        for name in [olo_kit::tr!("Cancel"), olo_kit::tr!("Replace")] {
            let button = nodes.iter().find(|node| node.role == "Button" && node.name.as_deref() == Some(name)).unwrap();
            assert!(!button.offscreen && button.clickable && button.y + button.height <= bounds.height && button.height >= 20.0, "{name} at {button:?} in {bounds:?}");
        }
        olo_kit::lint::drawn(&panel, |cx| cx.headless_key("end")).recv_timeout(HANG_GUARD).unwrap();
        let after = olo_kit::lint::drawn(&panel, |cx| olo_kit::agent::tree(cx).nodes);
        assert!(
            after.iter().any(|n| n.role == "ScrollBar" && n.y > question.y && n.enabled && n.value.as_deref() == Some("1.00")),
            "End should reveal the original’s name. Question at {}, controls after End: {:?}",
            question.y,
            after.iter().filter(|n| n.role == "ScrollBar" || n.focused).collect::<Vec<_>>()
        );
        // The link pointed at the same file's other name in another folder.
        relink(&same);
        // (Return: Replace.)
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let again = reopened(&window);
        shown(&window, &replace_said("Notes.txt"));
        to_panel(&window, &again, file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        let untouched = |path: &Path| {
            let d = doc::load(path).unwrap();
            assert!(d.text == "Agenda" && d.runs.is_some_and(|runs| runs[0].style.bold), "{path:?} changed");
        };
        untouched(&minutes);
        untouched(&same);
        let listed = |folder: &Path| std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        assert_eq!((listed(&archive), listed(&other)), (vec!["Minutes.txt".to_owned()], vec!["Minutes.txt".to_owned()]), "an original was kept");
        // Back on the old file, the card's second name taken as the save
        // lets go of the original: kept under the next, and said where.
        relink(&minutes);
        let panel = save_as();
        shown(&window, &olo_kit::tr!("The original file will be kept in “{}” as “{}”.", real, names[0]));
        let taken = archive.join(&names[0]);
        on(&window, move |d, _| d.calls = Some(Box::new(TakenAtLetGo(taken))));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("The original file was kept in “{}” as “{}”.", real, names[1]));
        assert_eq!(text_in(&minutes), "Agenda for Monday");
        untouched(&archive.join(&names[1]));
        window.close();
        // A save over the old file again that didn't finish names that
        // folder too, with the original kept there: refused as changed,
        // an exchange that couldn't be undone, and a sync that failed.
        for name in &names[..2] {
            std::fs::remove_file(archive.join(name)).unwrap();
        }
        std::fs::remove_file(&minutes).unwrap();
        styled(&archive, "Minutes.txt");
        let window = open(Some(&link));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, " for Monday"));
        let kept_in = |calls: Box<dyn crate::entry::Calls + Send>| {
            on(&window, |d, cx| d.command("save-as", cx));
            settled(&window, "the Save panel open");
            let panel = save_panel(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
            to_panel(&window, &panel, file_panel::PanelMsg::GoTo(link.clone()));
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            shown(&window, &olo_kit::tr!("The original file will be kept in “{}” as “{}”.", real, names[0]));
            on(&window, move |d, _| d.calls = Some(calls));
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
        };
        let kept = olo_kit::tr!("The original file was kept in “{}” as “{}”.", real, names[0]);
        let back = || std::fs::rename(archive.join(&names[0]), &minutes).unwrap();
        let at = minutes.clone();
        kept_in(Meanwhile::new(crate::entry::Step::LetGo, move || std::fs::remove_file(&at).unwrap(), false));
        let again = reopened(&window);
        shown(
            &window,
            &olo_kit::tr!("“{}” wasn’t replaced. The file changed outside this window. The original file was kept in “{}” as “{}”. Save it under another name.", "Notes.txt", real, names[0]),
        );
        to_panel(&window, &again, file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        back();
        kept_in(Meanwhile::new(crate::entry::Step::Put, put_theirs(&minutes, "Their minutes"), true));
        settled(&window, "not finished");
        let displaced = listed(&archive).into_iter().find(|n| *n != "Minutes.txt" && *n != names[0]).expect("their file wasn’t kept");
        assert_eq!(text_in(&archive.join(&displaced)), "Their minutes");
        let moved =
            olo_kit::tr!("“{}” changed while it was being saved, and StyledEdit couldn’t return the file to that name. What was there is now named “{}” in “{}”.", "Notes.txt", displaced, real);
        assert!(says(&moved) && says(&kept), "{:?}", said());
        std::fs::remove_file(archive.join(&displaced)).unwrap();
        std::fs::remove_file(&minutes).unwrap();
        back();
        // The undo made, with a third file put at the name before it: theirs
        // back under the name, the third one left under the hidden name.
        kept_in(Meanwhile::new(crate::entry::Step::Put, put_theirs(&minutes, "Their minutes"), false).then(crate::entry::Step::Undo, put_theirs(&minutes, "Third minutes")));
        settled(&window, "not saved");
        let left = listed(&archive).into_iter().find(|n| *n != "Minutes.txt" && *n != names[0]).expect("the file left over wasn’t kept");
        assert_eq!((text_in(&minutes), text_in(&archive.join(&left))), ("Their minutes".to_owned(), "Third minutes".to_owned()));
        let left_said = olo_kit::tr!(
            "“{}” changed while it was being saved, so the document wasn’t saved. What was there is back under that name. A file left over from the save, which may hold another program’s changes, is now named “{}” in “{}”.",
            "Notes.txt",
            left,
            real
        );
        assert!(says(&left_said) && says(&kept), "{:?}", said());
        std::fs::remove_file(archive.join(&left)).unwrap();
        std::fs::remove_file(&minutes).unwrap();
        back();
        kept_in(Box::new(SyncFails));
        // (One sentence: the alert before says the original's place too.)
        shown(&window, &olo_kit::tr!("“{}” couldn’t be saved.", "Notes.txt"));
        assert!(says(&format!("{} {kept}", tr("The computer couldn’t read or write the file."))), "{:?}", said());
        window.close();
    }

    /// A save over an old document's own file in its folder, another
    /// program's file put there as the new one went in: an exchange that
    /// couldn't be undone says their file's name now, and an undo made
    /// with a third program's file put there meanwhile says that theirs
    /// is back and the name of the file left over, each with where the
    /// original was kept (design ruling on code review's finding 6 on
    /// FIX 4). Before, both said StyledEdit couldn't return the file to
    /// its name, though in the second it had.
    #[test]
    fn a_save_that_couldnt_finish_says_what_is_under_each_name() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let minutes = styled(dir, "Minutes.txt");
        let second = second_of("Minutes.txt");
        let window = open(Some(&minutes));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, " for Monday"));
        // (Saved over its own name with the original kept, `calls` doing
        // the rest: the one name in the folder besides the two.)
        let left_by = |calls: Box<dyn crate::entry::Calls + Send>| {
            on(&window, |d, cx| d.command("save-as", cx));
            settled(&window, "the Save panel open");
            let panel = save_panel(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
            to_panel(&window, &panel, file_panel::PanelMsg::GoTo(minutes.clone()));
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second));
            on(&window, move |d, _| d.calls = Some(calls));
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            settled(&window, "not saved");
            let left: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| *n != "Minutes.txt" && *n != second).collect();
            assert_eq!(left.len(), 1, "{left:?}");
            left[0].clone()
        };
        let kept = olo_kit::tr!("The original file was kept as “{}”.", second);
        let original = |left: &str| {
            for name in [left, "Minutes.txt"] {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
            std::fs::rename(dir.join(&second), &minutes).unwrap();
        };
        // Stuck: the new file under the name, theirs under the hidden one.
        let left = left_by(Meanwhile::new(crate::entry::Step::Put, put_theirs(&minutes, "Their minutes"), true));
        assert_eq!((text_in(&minutes), text_in(&dir.join(&left))), ("Agenda for Monday".to_owned(), "Their minutes".to_owned()));
        let moved =
            olo_kit::tr!("“{}” changed while it was being saved, and StyledEdit couldn’t return the file to that name. What was there is now named “{}” in the same folder.", "Minutes.txt", left);
        assert!(says(&moved) && says(&kept), "{:?}", said());
        original(&left);
        // Undone, a third file put at the name before the undo: theirs
        // back under the name, the third under the hidden one.
        let left = left_by(Meanwhile::new(crate::entry::Step::Put, put_theirs(&minutes, "Their minutes"), false).then(crate::entry::Step::Undo, put_theirs(&minutes, "Third minutes")));
        assert_eq!((text_in(&minutes), text_in(&dir.join(&left))), ("Their minutes".to_owned(), "Third minutes".to_owned()));
        let back = olo_kit::tr!(
            "“{}” changed while it was being saved, so the document wasn’t saved. What was there is back under that name. A file left over from the save, which may hold another program’s changes, is now named “{}” in the same folder.",
            "Minutes.txt",
            left
        );
        assert!(says(&back) && says(&kept), "{:?}", said());
        window.close();
    }

    /// An old document stays one whatever is done to its styles, and a
    /// plain file given styles once the panel is open becomes one: saved
    /// under its own name, each is asked about with the question that
    /// keeps the original. An old document left holding only words says
    /// so and starts on Plain Text under its own name, two Returns saving
    /// it there with the original beside it; given a style again under
    /// the panel, it says why as a styled one does, Format where it was
    /// (design ruling on finding 14). Before, removing an old document's
    /// styles wrote over the old file with nothing kept, and a plain file
    /// styled under an open panel was replaced as any file.
    #[test]
    fn a_files_own_name_asks_to_keep_the_original_as_its_styles_change() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let bold = |window: &WindowHandle<DocView>| {
            on(window, |d, cx| {
                d.command("select-all", cx);
                d.command("bold", cx);
            })
        };
        let words_said = |name: &str| olo_kit::tr!("“{}” still has the styles this document had when it was opened. Choose a format to save the document in.", name);
        // Old, its styles all gone.
        let path = styled(scratch.path(), "Minutes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        bold(&window);
        assert!(on(&window, |d, _| d.doc.is_plain()), "the bold wasn't removed");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        shown(&window, &words_said("Minutes.txt"));
        assert!(shows_value("Minutes.txt") && shows_value(olo_kit::words::tr("Plain Text")), "{:?}", values());
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let second = second_of("Minutes.txt");
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second));
        assert_eq!(text_in(&path), "Agenda");
        // (Return: Replace.)
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!((text_in(&path), on(&window, |d, _| d.doc.edited())), ("Agenda".into(), false));
        assert!(doc::load(&scratch.path().join(&second)).unwrap().runs.is_some_and(|runs| runs[0].style.bold), "the original kept without its styles");
        window.close();
        // The same, a style given back under the panel.
        let path = styled(scratch.path(), "Agenda.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        bold(&window);
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        shown(&window, &words_said("Agenda.txt"));
        bold(&window);
        shown(&window, &plain_text_said("Agenda.txt"));
        assert!(!says(&words_said("Agenda.txt")) && shows_value(olo_kit::words::tr("Plain Text")), "{:?}", values());
        window.close();
        // Plain, styled under Save As's panel.
        let notes = scratch.path().join("Notes.txt");
        std::fs::write(&notes, "Agenda").unwrap();
        let window = open(Some(&notes));
        settled(&window, "opened");
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        bold(&window);
        panel_settled(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(notes.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of("Notes.txt")));
        window.close();
    }

    #[test]
    fn panel_settled_waits_for_styles_changed_before_the_next_draw() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let notes = scratch.path().join("Notes.txt");
        std::fs::write(&notes, "Agenda").unwrap();
        let window = open(Some(&notes));
        settled(&window, "opened");
        on(&window, |d, cx| d.command("save-as", cx));
        let panel = panel_settled(&window).expect("no Save panel open");
        olo_kit::lint::drawn(&window, |_| ());
        // The panel asks for its note after an edit, before the document
        // draws and starts checking which formats keep the new style.
        on(&window, |d, _| d.doc.restyle(0..1, 0..1, |s| s.bold = true));
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        shown(&window, &crate::keeps::Loss::Plain.said());
        window.close();
    }

    /// The panel opened again for a document whose losses are known says
    /// them on its question as its note does. Before, its question said
    /// Plain Text kept everything while the note named the styles.
    #[test]
    fn a_panel_opened_again_says_what_its_note_says() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = styled(scratch.path(), "Minutes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        shown(&window, &plain_text_said("Minutes.txt"));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Cancel);
        ended(&panel, "the Save panel put away");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        shown(&window, &plain_text_said("Minutes.txt"));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let lost = on(&window, |d, _| d.keeps_now().and_then(|k| k.lost(crate::keeps::Saved::Plain, false)).map(|l| l.said())).expect("Plain Text loses nothing");
        shown(&window, &lost);
        window.close();
    }

    /// A Save panel waiting for the document's losses to open doesn't
    /// open once the document is read again from its file. Before, it
    /// stayed waiting, Save held for good, and opened at the next edit.
    #[test]
    fn a_save_panel_waiting_to_open_goes_when_the_file_is_read_again() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = styled(scratch.path(), "Minutes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        let at = path.clone();
        let waited = on(&window, move |d, cx| {
            d.save(None, After::Nothing, cx);
            let waited = d.saving.as_ref().is_some_and(|s| s.opening);
            d.work = Work::Reading(at.clone());
            d.loaded(at.clone(), stamp(&at), doc::load(&at).map(Box::new), cx);
            waited
        });
        assert!(waited, "the panel didn't wait for the losses");
        settled(&window, "read again");
        on(&window, |d, _| typed(d, " for Monday"));
        settled(&window, "edited");
        assert!(on(&window, |d, _| d.saving.is_none() && d.may_run("save")), "a Save panel still waits, or opened");
        window.close();
    }

    /// While a window's Save panel is open, Save and Save As bring that
    /// panel forward (an agent hears they were taken), and Document ▸
    /// Language changes nothing: an agent's choice is refused and every
    /// language is greyed, the current one still marked. Once the panel is
    /// put away, the choice is taken. The same holds while a Save with no
    /// panel is writing, until it ends. Before, a New Rich Text document
    /// became Markdown under a panel still proposing Rich Text, and a
    /// Markdown file being written became source code.
    #[test]
    fn the_language_waits_while_a_save_is_in_hand() {
        let _lint = olo_kit::lint::Lint::new();
        let shown_all = || {
            let trees = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
                cx.flush_then(move |cx| {
                    let _ = reply.send(olo_kit::agent::tree(cx));
                });
            });
            // (Not the panel's rows: a new window's panel lists the home
            // folder, which other programs may change meanwhile.)
            let mut all: Vec<_> = trees.into_iter().flat_map(|tree| tree.nodes).filter(|n| n.role != "Row").map(|n| (n.name.map(|s| s.to_string()), n.value.map(|s| s.to_string()))).collect();
            all.sort();
            all
        };
        // (A Markdown document's panel has no Format.)
        for (rich, other, values) in [(true, "markdown", &["Untitled.rtf", "Rich Text (RTF)"][..]), (false, "styled", &["Untitled.md"][..])] {
            let window = open(None);
            on(&window, move |d, cx| {
                match rich {
                    true => d.rich = true,
                    false => d.set_mode(super::Mode::Markdown(crate::markdown::Look::new(false))),
                }
                typed(d, "Agenda");
                d.command("save", cx);
            });
            let panel = panel_settled(&window).expect("no Save panel open");
            let mode = on(&window, |d, _| d.mode.id());
            let before = shown_all();
            assert!(values.iter().all(|value| before.iter().any(|(_, v)| v.as_deref() == Some(olo_kit::words::tr(value)))), "{before:?}");
            let command = format!("language:{other}");
            let (taken, languages, saves) = on(&window, move |d, cx| {
                let taken = d.command(&command, cx);
                let languages: Vec<_> = super::as_runs(super::language_menu(d), d)
                    .items
                    .into_iter()
                    .filter_map(|i| match i {
                        olo_kit::menu::MenuItem::Action(a) => Some((a.enabled, a.checked)),
                        _ => None,
                    })
                    .collect();
                (taken, languages, [d.command("save", cx), d.command("save-as", cx)])
            });
            assert!(!taken, "another language was taken under the Save panel");
            assert!(languages.iter().all(|(enabled, _)| !enabled) && languages.iter().filter(|(_, checked)| *checked).count() == 1, "{languages:?}");
            assert_eq!(saves, [true, true], "Save or Save As refused with its panel open");
            panel_settled(&window);
            assert_eq!((on(&window, |d, _| d.mode.id()), save_panel(&window).id()), (mode.clone(), panel.id()));
            assert_eq!(shown_all(), before, "the Save panel's format or name changed");
            to_panel(&window, &panel, file_panel::PanelMsg::Cancel);
            ended(&panel, "the Save panel put away");
            let command = format!("language:{other}");
            assert!(on(&window, move |d, cx| d.command(&command, cx)), "refused once the Save panel was put away");
            assert_ne!(on(&window, |d, _| d.mode.id()), mode);
            window.close();
        }
        // A Save of a Markdown file in place, held at its writer.
        let scratch = tempfile::tempdir().unwrap();
        let notes = scratch.path().join("Notes.md");
        std::fs::write(&notes, "# Agenda").unwrap();
        let window = open(Some(&notes));
        settled(&window, "opened");
        let release = hold_next(&window);
        on(&window, |d, cx| {
            typed(d, "\n\nMonday");
            d.command("save", cx);
        });
        assert!(on(&window, |d, _| d.saving.is_none() && d.saving()), "the Save didn’t write in place");
        assert!(!on(&window, |d, cx| d.command("language:rust", cx)), "another language was taken while the save was writing");
        assert_eq!(on(&window, |d, _| d.mode.id()), "markdown");
        released(&window, release, "the save");
        assert_eq!(text_in(&notes), "# Agenda\n\nMonday");
        assert!(on(&window, |d, cx| d.command("language:rust", cx)), "refused once the save ended");
        assert_eq!(on(&window, |d, _| d.mode.id()), "rust");
        window.close();
    }

    /// A save over the window's own file is refused when another program
    /// changed the file after the window read it: nothing of theirs is
    /// replaced, and the Save panel opens again saying so, with a free name
    /// beside it, which saves there.
    #[test]
    fn a_save_over_a_file_changed_elsewhere_is_refused_with_a_name_beside_it() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = styled(scratch.path(), "Minutes.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        shown(&window, &plain_text_said("Minutes.txt"));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("Replace “{}”?", "Minutes.txt"));
        std::fs::write(&path, "Their minutes").unwrap();
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "refused");
        shown(&window, &olo_kit::tr!("“{}” wasn’t replaced. The file changed outside this window. Save it under another name.", "Minutes.txt"));
        assert_eq!(text_in(&path), "Their minutes");
        assert!(!scratch.path().join(second_of("Minutes.txt")).exists());
        let again = save_panel(&window);
        to_panel(&window, &again, file_panel::PanelMsg::Save);
        settled(&window, "saved beside it");
        let beside = scratch.path().join("Minutes 2.txt");
        assert_eq!(text_in(&beside), "Agenda for Monday");
        assert_eq!(on(&window, |d, _| d.path.clone()), Some(beside));
        window.close();
    }

    #[test]
    fn a_save_retry_keeps_the_bytes_of_the_selected_name() {
        use std::os::unix::ffi::OsStrExt as _;
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let selected = scratch.path().join(std::ffi::OsStr::from_bytes(b"Caf\xe9.md"));
        let other = scratch.path().join("Caf\u{fffd}.md");
        std::fs::write(&selected, "First").unwrap();
        std::fs::write(&other, "Other").unwrap();
        let window = open(None);
        on(&window, |d, cx| {
            d.choose_language("markdown");
            typed(d, "New text");
            d.command("save-as", cx);
        });
        let panel = panel_settled(&window).unwrap();
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(selected.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        put_theirs(&selected, "Changed")();
        to_panel(&window, &panel, file_panel::PanelMsg::Replace(true));
        let again = reopened(&window);
        to_panel(&window, &again, file_panel::PanelMsg::Replace(true));
        settled(&window, "confirmed the changed file");
        assert_eq!((text_in(&selected), text_in(&other)), ("New text".into(), "Other".into()));
        window.close();
    }

    #[test]
    fn a_direct_save_asks_before_replacing_changed_text() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Minutes.md");
        std::fs::write(&path, "# Agenda").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, " for Monday"));
        std::fs::write(&path, "Their minutes").unwrap();
        on(&window, |d, cx| d.command("save", cx));
        settled(&window, "checked the file");
        assert_eq!(text_in(&path), "Their minutes");
        assert!(on(&window, |d, _| d.doc.edited()));
        shown(&window, &olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", "Minutes.md"));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &replace_said("Minutes.md"));
        to_panel(&window, &panel, file_panel::PanelMsg::Replace(true));
        settled(&window, "confirmed replacement");
        assert_eq!(text_in(&path), "# Agenda for Monday");
        assert!(!on(&window, |d, _| d.doc.edited()));

        // Another editor saves after the check, just before the rename.
        let writer = Meanwhile::new(crate::entry::Step::Put, put_theirs(&path, "Their later edit"), false);
        on(&window, move |d, cx| {
            typed(d, " and Tuesday");
            d.calls = Some(writer);
            d.command("save", cx);
        });
        settled(&window, "checked the file at publication");
        assert_eq!(text_in(&path), "Their later edit");
        assert!(on(&window, |d, _| d.doc.edited()));
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        window.close();
    }

    #[test]
    fn a_direct_save_checks_the_target_of_a_link() {
        use std::os::unix::fs::symlink;
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        for name in ["Main.rs", "Report.rtf"] {
            let path = scratch.path().join(name);
            let target = scratch.path().join(format!("First {name}"));
            let other = scratch.path().join(format!("Second {name}"));
            let text = "// First";
            if doc::is_rich_text(&path) {
                let rich = super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left);
                std::fs::write(&target, olo_richtext::write_rtf(&rich).unwrap()).unwrap();
            } else {
                std::fs::write(&target, text).unwrap();
            }
            symlink(&target, &path).unwrap();
            let window = open(Some(&path));
            settled(&window, "opened through a link");
            on(&window, |d, cx| {
                typed(d, " edit");
                d.command("save", cx);
            });
            settled(&window, "saved through a link");
            assert_eq!(std::fs::read_link(&path).unwrap(), target);
            assert_eq!(doc::load(&target).unwrap().text, "// First edit");

            // The identity alone still matches, but a rename over the second name
            // would split it from the first and leave the original untouched.
            on(&window, |d, _| typed(d, " again"));
            std::fs::hard_link(&target, &other).unwrap();
            std::fs::remove_file(&path).unwrap();
            symlink(&other, &path).unwrap();
            on(&window, |d, cx| d.command("save", cx));
            settled(&window, "checked the moved link");
            assert_eq!(doc::load(&other).unwrap().text, "// First edit");
            shown(&window, &olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", name));
            to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
            assert!(on(&window, |d, _| d.doc.edited() && d.doc.text() == "// First edit again"));
            assert_eq!(std::fs::read_link(&path).unwrap(), other);
            window.close();
        }
    }

    /// A Rich Text file is replaced only while it is the one the window
    /// read or last wrote: a window reloaded by this build knows which that
    /// is and saves over it; one reloaded from an older build, which kept no
    /// record of it, doesn't, and is asked; and once another program has
    /// changed the file, nothing is written over it and the Save panel says
    /// why.
    #[test]
    fn a_rich_text_file_is_replaced_only_while_it_is_the_one_read() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.rtf");
        let rtf = |text: &str| olo_richtext::write_rtf(&super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left)).unwrap();
        std::fs::write(&path, rtf("Report")).unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, " for Monday"));
        let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        window.close();
        let changed = olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", "Report.rtf");
        let mut older = state.clone();
        older.as_object_mut().unwrap().remove("identity");
        let unknown = restored(serde_json::json!([older]));
        let back = &unknown.docs[0].window;
        settled(back, "restored from an older build");
        on(back, |d, cx| d.save(None, After::Nothing, cx));
        settled(back, "refused");
        shown(back, &changed);
        assert_eq!(std::fs::read(&path).unwrap(), rtf("Report"));
        back.close();
        let known = restored(serde_json::json!([state]));
        let back = &known.docs[0].window;
        settled(back, "restored");
        on(back, |d, cx| d.save(None, After::Nothing, cx));
        settled(back, "saved");
        assert_eq!(doc::load(&path).unwrap().text, "Report for Monday");
        std::fs::write(&path, rtf("Their report")).unwrap();
        on(back, |d, cx| {
            typed(d, " and Tuesday");
            d.save(None, After::Nothing, cx);
        });
        settled(back, "refused");
        shown(back, &changed);
        assert_eq!(std::fs::read(&path).unwrap(), rtf("Their report"));
        back.close();
    }

    #[test]
    fn a_missing_rtf_name_opens_an_empty_rich_text_document() {
        if !own_program("a_missing_rtf_name_opens_an_empty_rich_text_document") {
            return;
        }
        let program_ended = styled_edit();
        let dir = crate::test_dir::new("new-rtf-");
        let path = dir.path().join("Agenda.rtf");
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(path.clone()));
        imported(release, answered);
        let window = documents().into_iter().find(|(at, _)| at.as_ref() == Some(&path)).expect("no new document").1;
        settled(&window, "the name checked before typing");
        assert!(!path.exists());
        on(&window, |d, cx| {
            assert!(d.rich && d.doc.text().is_empty());
            typed(d, "Agenda");
            assert!(d.command("save", cx));
        });
        settled(&window, "the first Save");
        let read = doc::load(&path).unwrap();
        assert_eq!((read.text.as_str(), read.marked), ("Agenda", Some(true)));
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("the document didn’t close");
    }

    /// A Rich Text file opens as itself, under its own name, only while
    /// its mark stands (part 9 of the file-attributes design): one
    /// StyledEdit wrote, unchanged since, opens there, opened again is
    /// the same window, and Save writes it in place. When another program
    /// rewrites it, as Rich Text or as text alone, the window reads it
    /// again, and its Save asks first, proposing its own name, after a
    /// reload too, from a build that kept no record of the mark as well. A
    /// file changed after its mark, or another program's, comes in as a
    /// copy, and so does any through File ▸ Import, StyledEdit's own with
    /// each picture in the formatting it was saved in. One that isn't Rich
    /// Text, or isn't a file, is said to be so from its one read. Before,
    /// every Rich Text file came in as a copy.
    #[test]
    fn a_rich_text_file_opens_as_itself_only_while_its_mark_stands() {
        // (A program of its own, whose pictures are held in a cache of its
        // own.)
        if crate::pictures::tests::own_cache("tests::a_rich_text_file_opens_as_itself_only_while_its_mark_stands").is_some() {
            return;
        }
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_owned();
        let rtf = |text: &str| olo_richtext::write_rtf(&super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left)).unwrap();
        let read_in = |message: ToHub| {
            let (release, answered) = hold_import();
            to_hub(message);
            imported(release, answered);
        };
        let copy_of = |path: &Path| {
            let path = path.to_owned();
            documents().into_iter().filter(|(at, _)| at.is_none()).map(|(_, w)| w).find(|w| on(w, |d, _| d.copied_from.clone()).as_ref() == Some(&path))
        };
        // StyledEdit's own: as itself, once, and saved in place.
        let report = dir.join("Report.rtf");
        std::fs::write(&report, rtf("Agenda")).unwrap();
        read_in(ToHub::Open(report.clone()));
        let (at, window) = documents().into_iter().next().expect("the Rich Text file’s window");
        assert_eq!(at.as_ref(), Some(&report), "a Rich Text file StyledEdit wrote came in as a copy");
        settled(&window, "read");
        to_hub(ToHub::Open(report.clone()));
        hub(|_| ());
        assert_eq!(documents().len(), 1, "opened again, a second window");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved");
        assert!(on(&window, |d, _| d.saving.is_none()), "Save asked where");
        let saved = std::fs::read(&report).unwrap();
        assert_eq!(olo_richtext::check_mark(&saved, &|| false), Ok(()));
        assert_eq!(doc::load(&report).unwrap().text, "Agenda for Monday");
        // Another program rewrites it, as Rich Text or as text alone: read
        // again, and Save asks first, after a reload too (from this build,
        // or from one that kept no record of the mark), and their bytes
        // stay.
        let minutes = dir.join("Minutes.rtf");
        std::fs::write(&minutes, rtf("Minutes")).unwrap();
        read_in(ToHub::Open(minutes.clone()));
        let mut reloads = Vec::new();
        for (path, theirs, text) in [(&report, &b"{\\rtf1\\ansi\\deff0 Their agenda}"[..], "Their agenda"), (&minutes, &b"Their minutes"[..], "Their minutes")] {
            let name = path.file_name().unwrap().to_str().unwrap();
            let window = documents().into_iter().find(|(at, _)| at.as_ref() == Some(path)).map(|(_, w)| w).expect("the file’s own window");
            settled(&window, "read");
            std::fs::write(path, theirs).unwrap();
            window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
            settled(&window, "read again");
            assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), text);
            on(&window, |d, _| typed(d, " and mine"));
            let changed = olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", name);
            let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
            let mut older = state.clone();
            assert!(older.as_object_mut().unwrap().remove("unmarked").is_some(), "the snapshot kept no record of the mark");
            for state in [state, older] {
                let reloaded = restored(serde_json::json!([state]));
                let back = &reloaded.docs[0].window;
                settled(back, "restored");
                on(back, |d, cx| d.save(None, After::Nothing, cx));
                shown(back, &changed);
                assert_eq!(std::fs::read(path).unwrap(), theirs, "{name}: another program’s file was written over after a reload");
                let panel = save_panel(back);
                to_panel(back, &panel, file_panel::PanelMsg::Cancel);
                settled(back, "the panel put away");
                reloads.push(reloaded);
            }
            on(&window, |d, cx| d.save(None, After::Nothing, cx));
            assert!(panel_settled(&window).is_some(), "{name}: Save didn’t ask");
            shown(&window, &changed);
            assert!(shows_value(name), "the panel didn’t propose the file’s own name: {:?}", values());
            assert_eq!(std::fs::read(path).unwrap(), theirs, "{name}: another program’s file was written over");
            let panel = save_panel(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Cancel);
            settled(&window, "the panel put away");
        }
        // A file that isn't Rich Text, and a pipe, are said so from the
        // one read. A second read would wait for ever on a pipe no
        // program writes to.
        let wait = dir.join("Wait.rtf");
        let pipe = std::ffi::CString::new(wait.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a C string, alive for the call.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let plain = dir.join("Plain.rtf");
        std::fs::write(&plain, "Minutes").unwrap();
        for (path, why) in [(&wait, tr("StyledEdit can only open regular files.")), (&plain, tr("This isn’t an RTF document."))] {
            let name = path.file_name().unwrap().to_str().unwrap();
            read_in(ToHub::Open(path.clone()));
            assert_import_error(&olo_kit::tr!("“{}” couldn’t be opened.", name), why);
        }
        // Changed after its mark, or another program's: a copy.
        let changed = dir.join("Changed.rtf");
        std::fs::write(&changed, String::from_utf8(rtf("Agenda")).unwrap().replacen("Agenda", "Agendo", 1)).unwrap();
        read_in(ToHub::Open(changed.clone()));
        assert!(copy_of(&changed).is_some(), "a Rich Text file changed after its mark opened as itself");
        let other = dir.join("Other.rtf");
        std::fs::write(&other, b"{\\rtf1\\ansi\\deff0 Minutes}").unwrap();
        read_in(ToHub::Open(other.clone()));
        let copy = copy_of(&other).expect("another program’s Rich Text didn’t come in as a copy");
        assert_eq!(on(&copy, |d, _| d.doc.text().to_owned()), "Minutes");
        // File ▸ Import: a copy, StyledEdit's own file too, each picture
        // in its own formatting where the mark stands: a heading's not
        // bold, a link's not underlined.
        let own = dir.join("Own.rtf");
        let picture = |s: Style| Style { picture: Some(super::doc::Picture { path: PRINTER.into(), width: 24.0, height: 18.0, alt: "A printer".into() }), ..s };
        let mut heading = Style::default();
        super::doc::Kind::Heading1.apply(&mut heading);
        let link = Style { underline: true, color: Some(super::convert::LINK), link: Some("https://example.com/a".into()), ..Style::default() };
        let text = "Heading \u{FFFC}\nLink \u{FFFC}";
        let runs = [
            Run { len: 8, style: heading.clone() },
            Run { len: 3, style: picture(Style { bold: false, ..heading.clone() }) },
            Run { len: 1, style: heading },
            Run { len: 5, style: Style::default() },
            Run { len: 3, style: picture(Style { underline: false, ..link }) },
        ];
        let paras = [super::doc::Para { kind: super::doc::Kind::Heading1, ..super::doc::Para::default() }, super::doc::Para::default()];
        std::fs::write(&own, olo_richtext::write_rtf(&super::convert::to_rich(text, &runs, &paras, Align::Left)).unwrap()).unwrap();
        assert_eq!(olo_richtext::check_mark(&std::fs::read(&own).unwrap(), &|| false), Ok(()));
        read_in(ToHub::Import(own.clone()));
        let copy = copy_of(&own).expect("a Rich Text file imported opened as itself");
        let pictures: Vec<_> = on(&copy, |d, _| d.doc.runs().iter().filter(|r| r.style.picture.is_some()).map(|r| (r.style.bold, r.style.underline, r.style.link.is_some())).collect());
        assert_eq!(pictures, [(false, false, false), (false, false, true)], "a picture imported took its paragraph’s or link’s look");
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t end with its last window");
    }

    /// Document ▸ Language's item for the window's own language: whether
    /// it is checked, and enabled.
    fn own_language(window: &WindowHandle<DocView>) -> Option<(bool, bool)> {
        on(window, |d, _| {
            let own = format!("language:{}", d.mode.id());
            super::language_menu(d).items.into_iter().find_map(|item| match item {
                olo_kit::menu::MenuItem::Action(a) if a.command == own => Some((a.checked, a.enabled)),
                _ => None,
            })
        })
    }

    /// Text is never saved under a name StyledEdit opens as another kind
    /// of document (Rich Text, Word, OpenDocument, in any case), from a
    /// Markdown window, a code window, or the styled editor with Plain
    /// Text chosen: the Save panel refuses it, saying why, and proposes
    /// the name with the document's own extension, which Return then
    /// saves. A Markdown window left over such a name by an older build
    /// opens the panel the same way, and its Language menu isn't held to
    /// Rich Text by the name; the refusal goes when the name changes.
    /// Switched to the styled editor while it holds only words, such a
    /// window's Save is refused too, on its own name with Plain Text
    /// chosen, and the panel proposes Plain Text's name. Before, the text
    /// was written there, and StyledEdit then read the file as a broken
    /// document.
    #[test]
    fn text_is_never_saved_under_a_name_read_as_another_kind_of_document() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_owned();
        let refused = |name: &str, typed: &str| {
            olo_kit::tr!(
                "“{}” wasn’t saved. Save writes this document as text, and a name ending in “{}” is read as another kind of document. Choose another name, or make a copy in that format with File ▸ Export.",
                name,
                typed
            )
        };
        let save_as = |text: &'static str, language: &'static str| {
            let window = open(None);
            on(&window, move |d, cx| {
                typed(d, text);
                d.choose_language(language);
                d.command("save-as", cx);
            });
            settled(&window, "the Save panel open");
            let panel = save_panel(&window);
            (window, panel)
        };
        let names = |window: &WindowHandle<DocView>, panel: &WindowHandle<file_panel::PanelView>, typed: &[(&str, &str)], proposed: &str| {
            for (name, extension) in typed {
                to_panel(window, panel, file_panel::PanelMsg::GoTo(dir.join(name)));
                to_panel(window, panel, file_panel::PanelMsg::Save);
                shown(window, &refused(name, extension));
                assert!(shows_value(proposed), "{name}: “{proposed}” wasn’t proposed: {:?}", values());
                assert!(!dir.join(name).exists(), "{name} was written");
            }
            to_panel(window, panel, file_panel::PanelMsg::Save);
            settled(window, "saved");
        };
        let (window, panel) = save_as("# Notes", "markdown");
        names(&window, &panel, &[("notes.rtf", ".rtf"), ("notes.DOCX", ".DOCX")], "notes.md");
        assert!(text_in(&dir.join("notes.md")).starts_with("# Notes"));
        assert_eq!(own_language(&window), Some((true, true)));
        window.close();
        let (window, panel) = save_as("fn main() {}", "rust");
        names(&window, &panel, &[("main.odt", ".odt")], "main.rs");
        assert!(text_in(&dir.join("main.rs")).starts_with("fn main"));
        assert_eq!(own_language(&window), Some((true, true)));
        window.close();
        let (window, panel) = save_as("Words", "styled");
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        names(&window, &panel, &[("words.docx", ".docx")], "words.txt");
        assert_eq!(text_in(&dir.join("words.txt")), "Words");
        assert_eq!(own_language(&window), Some((true, true)));
        window.close();
        // A Markdown window over notes.rtf, as an older build could leave
        // it, unsaved.
        let notes = dir.join("Notes.rtf");
        std::fs::write(&notes, "# Notes").unwrap();
        let mut state = unsaved_over(&notes, false);
        state["mode"] = "markdown".into();
        let back = restored(serde_json::json!([state]));
        let window = &back.docs[0].window;
        settled(window, "restored");
        assert_eq!(own_language(window), Some((true, true)));
        on(window, |d, cx| d.save(None, After::Nothing, cx));
        shown(window, &refused("Notes.rtf", ".rtf"));
        assert!(shows_value("Notes.md"), "“Notes.md” wasn’t proposed: {:?}", values());
        assert_eq!(std::fs::read(&notes).unwrap(), b"# Notes");
        // The refusal goes with the name it refused: another name, and
        // Save writes it there.
        let panel = save_panel(window);
        to_panel(window, &panel, file_panel::PanelMsg::GoTo(dir.join("Other.md")));
        assert!(panel_settled(window).is_some());
        assert!(!says(&refused("Notes.rtf", ".rtf")), "the refusal outlived the name it refused: {:?}", said());
        to_panel(window, &panel, file_panel::PanelMsg::Save);
        settled(window, "saved");
        assert_eq!(text_in(&dir.join("Other.md")), "Agenda");
        assert_eq!(std::fs::read(&notes).unwrap(), b"# Notes");
        window.close();
        // A Markdown window over Notes.docx, switched to the styled editor
        // while it holds only words, Rich Text's or not: Save would write
        // text, so the panel opens on that name with Plain Text chosen,
        // refuses it and proposes Plain Text's, and asks nothing about
        // another file.
        let notes = dir.join("Notes.docx");
        std::fs::write(&notes, "# Notes").unwrap();
        let other = dir.join("Notes.docx.rtf");
        std::fs::write(&other, "{\\rtf1 Other}").unwrap();
        for rich in [false, true] {
            let mut state = unsaved_over(&notes, false);
            state["mode"] = "markdown".into();
            state["rich"] = rich.into();
            let back = restored(serde_json::json!([state]));
            let window = &back.docs[0].window;
            settled(window, "restored");
            on(window, |d, cx| {
                d.command("language:styled", cx);
                d.save(None, After::Nothing, cx);
            });
            shown(window, &refused("Notes.docx", ".docx"));
            assert!(shows_value("Notes.txt"), "rich {rich}: “Notes.txt” wasn’t proposed: {:?}", values());
            assert!(!says(&replace_said("Notes.docx.rtf")), "rich {rich}: asked about another file: {:?}", said());
            assert_eq!(std::fs::read(&notes).unwrap(), b"# Notes", "rich {rich}: text was written over a Word document’s name");
            assert_eq!(std::fs::read(&other).unwrap(), b"{\\rtf1 Other}");
            // With styles, Save As proposes the new extension in place
            // of the old one. A name typed into the panel is left alone.
            to_panel(window, &save_panel(window), file_panel::PanelMsg::Cancel);
            settled(window, "cancelled the plain text save");
            on(window, |d, cx| {
                d.command("select-all", cx);
                d.command("bold", cx);
                d.command("save-as", cx);
            });
            panel_settled(window);
            let proposed = if rich { "Notes.rtf" } else { "Notes.md" };
            assert!(shows_value(proposed), "expected {proposed}: {:?}", values());
            window.close();
        }
    }

    /// The printer picture the tests put in documents.
    const PRINTER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/richtext/testdata/printer.png");

    /// A document of a bold line, a table row with a picture in its first
    /// cell, and a picture of its own, its header "Minutes": the
    /// pictures' files `in_cell` and `below`.
    fn with_pictures(in_cell: &str, below: &str) -> doc::Doc {
        let picture = |path: &str, alt: &str| Style { picture: Some(doc::Picture { path: path.into(), width: 48.0, height: 48.0, alt: alt.into() }), ..Style::default() };
        let runs = vec![
            Run { len: 6, style: Style { bold: true, ..Style::default() } },
            Run { len: 5, style: Style::default() },
            Run { len: 3, style: picture(in_cell, "A logo") },
            Run { len: 5, style: Style::default() },
            Run { len: 3, style: picture(below, "A printer") },
        ];
        let row = doc::Para { row: Some(doc::Row { columns: vec![0.5, 0.5], header: false }), ..doc::Para::default() };
        let mut doc = doc::Doc::with_paras("Agenda\nLogo\u{FFFC}\tSam\n\u{FFFC}".into(), Some(runs), Some(vec![doc::Para::default(), row, doc::Para::default()]));
        doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
        doc.saved_revision = None;
        doc
    }

    /// The descriptions of a Rich Text document's pictures, in order,
    /// those in a line and in a table's cells too.
    fn pictures_in(doc: &olo_richtext::Document) -> Vec<String> {
        let paragraphs = doc.paragraphs.iter().flat_map(|p| std::iter::once(p).chain(p.table.iter().flat_map(|t| t.rows.iter().flatten().flatten())));
        paragraphs.flat_map(|p| p.picture.iter().chain(p.spans.iter().filter_map(|s| s.picture.as_ref()))).map(|p| p.alt.clone()).collect()
    }

    /// A styled document saved under a .rtf name (in any case) is a Rich
    /// Text file, written over the one there: its header, styles and
    /// pictures (one in a table's cell, each with its description) are
    /// inside it, and no styles in attributes beside it. Read again by
    /// the window (opened again, changed by another program, reverted),
    /// it is that document. Written as before, it was plain text with
    /// the styles beside it, which no other program reads as Rich Text,
    /// and the picture in the cell was left out; read again as before,
    /// the window showed the file's RTF as its text.
    #[test]
    fn a_document_saved_under_a_rich_text_name_is_rich_text() {
        // (Read again, its pictures are kept in the cache: this runs in a
        // cache of its own.)
        if let Some(dir) = crate::pictures::tests::own_cache("tests::a_document_saved_under_a_rich_text_name_is_rich_text") {
            assert_eq!(crate::pictures::tests::held_in(&dir), 1, "the picture read back, kept in its own cache");
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.RTF");
        std::fs::write(&path, "An older report").unwrap();
        let window = open(None);
        let to = path.clone();
        on(&window, move |d, cx| {
            d.reset(with_pictures(PRINTER, PRINTER), 0..0);
            d.save(Some(to), After::Nothing, cx);
        });
        settled(&window, "saved as Rich Text");
        let read = olo_richtext::read(&path).expect("a Rich Text file");
        assert_eq!(read.header[1], "Minutes");
        assert!(read.paragraphs.iter().flat_map(|p| &p.spans).any(|s| s.text == "Agenda" && s.bold), "{read:?}");
        assert_eq!(pictures_in(&read), ["A logo", "A printer"]);
        // (The same file under a plain text name: no styles beside it.)
        let plain = scratch.path().join("Report.txt");
        std::fs::hard_link(&path, &plain).unwrap();
        assert!(doc::load(&plain).unwrap().runs.is_none(), "styles were kept in attributes beside a Rich Text file");
        std::fs::remove_file(&plain).unwrap();
        assert!(on(&window, |d, _| !d.doc.edited() && d.rich), "saved as Rich Text, the window isn’t a saved Rich Text document");

        // What the window shows: its text, its pictures, its header,
        // whether it is unsaved, and how it shows.
        let shown = |window: &WindowHandle<DocView>| {
            on(window, |d, _| {
                let pictures: Vec<String> = d.doc.runs().iter().filter_map(|r| r.style.picture.as_ref()).map(|p| p.alt.clone()).collect();
                (d.doc.text().to_owned(), pictures, d.doc.page.as_ref().map(|p| p.header[1].clone()), d.doc.edited(), d.mode.id())
            })
        };
        let s = String::from;
        let as_saved = (s("Agenda\nLogo\u{FFFC}\tSam\n\u{FFFC}"), vec![s("A logo"), s("A printer")], Some(s("Minutes")), false, s("styled"));
        // Opened again, as an upgrade does.
        let file = path.clone();
        on(&window, move |d, cx| d.load(file, cx));
        settled(&window, "opened again");
        assert_eq!(shown(&window), as_saved, "opened again");
        // Changed by another program.
        let monday = olo_richtext::Document {
            paragraphs: vec![olo_richtext::Paragraph { spans: vec![olo_richtext::Span::default().with_text("Minutes of Monday")], ..Default::default() }],
            ..Default::default()
        };
        std::fs::write(&path, olo_richtext::write_rtf(&monday).unwrap()).unwrap();
        window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
        settled(&window, "changed by another program");
        let monday = (s("Minutes of Monday"), Vec::new(), None, false, s("styled"));
        assert_eq!(shown(&window), monday, "changed by another program");
        // Reverted.
        on(&window, |d, cx| {
            typed(d, " and Tuesday");
            let asked = d.revert_token();
            d.revert_confirmed(asked, cx);
        });
        settled(&window, "reverted");
        assert_eq!(shown(&window), monday, "reverted");
        window.close();
    }

    /// Plain text whose first line looks like markup or a script (`<?xml`,
    /// `#!/bin/sh`), saved under a .rtf name, stays Rich Text: saved again,
    /// the file is Rich Text still, and Document ▸ Language offers no other
    /// language while the name is .rtf, from the start of its first save
    /// (asked by name, as an agent does, it is refused as the menu greys
    /// it). Before, the first save made the window XML, and a switch while
    /// the first save was written was let through; either way the next
    /// save wrote its text as it was over the Rich Text file.
    #[test]
    fn plain_text_saved_under_a_rich_text_name_stays_rich_text() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.rtf");
        let window = open(None);
        let to = path.clone();
        on(&window, move |d, cx| {
            typed(d, "<?xml version=\"1.0\"?>");
            d.save(Some(to), After::Nothing, cx);
        });
        settled(&window, "saved as Rich Text");
        on(&window, |d, cx| {
            typed(d, "\n<report/>");
            d.choose_language("markdown");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved again");
        let lines = |path: &Path| {
            let read = olo_richtext::read(path).expect("still a Rich Text file");
            read.paragraphs.iter().map(|p| p.spans.iter().map(|s| s.text.as_str()).collect()).collect::<Vec<String>>()
        };
        assert_eq!(lines(&path), ["<?xml version=\"1.0\"?>", "<report/>"]);
        // How it shows, and the languages Document ▸ Language offers.
        let offered = |d: &DocView| {
            let items = super::language_menu(d).items;
            let enabled = items.iter().filter_map(|i| match i {
                olo_kit::menu::MenuItem::Action(a) if a.enabled => Some(a.command.to_string()),
                _ => None,
            });
            (d.mode.id(), enabled.collect::<Vec<_>>())
        };
        let rich_text_only = ("styled".to_owned(), vec!["language:styled".to_owned()]);
        assert_eq!(on(&window, move |d, _| offered(d)), rich_text_only);
        window.close();
        // The same while its first save under a .rtf name is written:
        // Markdown asked for by an agent is refused, and the menu offers
        // no other.
        let notes = scratch.path().join("Notes.rtf");
        let window = open(None);
        let release = hold_next(&window);
        let to = notes.clone();
        on(&window, move |d, cx| {
            typed(d, "# Agenda");
            d.save(Some(to), After::Nothing, cx);
        });
        let while_written = on(&window, move |d, cx| {
            d.command("language:markdown", cx);
            offered(d)
        });
        assert_eq!(while_written, rich_text_only, "another language while the first save was written");
        released(&window, release, "saved as Rich Text");
        on(&window, |d, cx| {
            typed(d, "\nfor Monday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved again");
        assert_eq!(lines(&notes), ["# Agenda", "for Monday"]);
        window.close();
    }

    /// A save as Rich Text with a picture that can't be read whole (gone,
    /// in a table's cell too, cut short, or a pipe in its place) writes
    /// nothing over the file there, leaves the document unsaved and says
    /// which picture, or how many, and what to do. Before, the picture in a
    /// cell was left out with nothing said, one cut short was written as it
    /// was, and a pipe held up the save, and Close and Quit, for ever.
    #[test]
    fn a_picture_that_cant_be_read_stops_a_save_as_rich_text() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.rtf");
        std::fs::write(&path, "An older report").unwrap();
        let printer = std::fs::read(PRINTER).unwrap();
        let named = |name: &str, bytes: &[u8]| {
            let file = scratch.path().join(name);
            if !bytes.is_empty() {
                std::fs::write(&file, bytes).unwrap();
            }
            file.to_string_lossy().into_owned()
        };
        let gone = named("gone.png", &[]);
        let cut = named("cut.png", &printer[..4]);
        // (Every row there, its last chunk, IEND, not.)
        let unended = named("unended.png", &printer[..printer.len() - 12]);
        // (A photo cut off in its scan, with no end of image.)
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| image::Rgb([(x * 4) as u8, (y * 4) as u8, 128]))).write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let jpeg = jpeg.into_inner();
        let cut_photo = named("cut.jpg", &jpeg[..jpeg.len() * 2 / 3]);
        // (A pipe in its place, which nothing writes: read as a file, the
        // save would wait for ever, and Close and Quit with it.)
        let pipe = scratch.path().join("pipe.png");
        let fifo = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(pipe.as_os_str())).unwrap();
        // SAFETY: a valid C string, alive for the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "a pipe made");
        let pipe = pipe.to_string_lossy().into_owned();
        let one = |name: &str| olo_kit::tr!("The picture “{}” can’t be read. Put its file back or remove it from the document, then save again.", name);
        let cases = [
            (gone.clone(), PRINTER.to_owned(), one("gone.png")),
            (PRINTER.to_owned(), cut.clone(), one("cut.png")),
            (PRINTER.to_owned(), unended, one("unended.png")),
            (PRINTER.to_owned(), cut_photo, one("cut.jpg")),
            (PRINTER.to_owned(), pipe, one("pipe.png")),
            (
                gone,
                cut,
                olo_kit::words::count(
                    2,
                    "1 picture in this document can’t be read. Put its file back or remove it from the document, then save again.",
                    "{n} pictures in this document can’t be read. Put their files back or remove them from the document, then save again.",
                ),
            ),
        ];
        for (in_cell, below, reason) in cases {
            let window = open(None);
            let to = path.clone();
            on(&window, move |d, cx| {
                d.reset(with_pictures(&in_cell, &below), 0..0);
                d.save(Some(to), After::Nothing, cx);
            });
            settled(&window, "refused");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "An older report", "the file there was written over ({reason})");
            assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 5, "something was written beside it ({reason})");
            assert!(on(&window, |d, _| d.doc.edited() && d.path.is_none()), "the document isn’t unsaved and untitled ({reason})");
            assert!(says(&olo_kit::tr!("“{}” couldn’t be saved.", "Report.rtf")) && says(&reason), "{:?}", said());
            window.close();
        }
    }

    /// A Rich Text document's picture, changed in the cache by another
    /// program while the window is open, is refused at the next save there:
    /// nothing is written over the file, and the window says which. One held
    /// under an older build's name (16 hex digits) is saved as before.
    /// Before, the save wrote the other picture in the document's.
    #[test]
    fn a_held_picture_changed_in_the_cache_is_refused_at_a_save() {
        if crate::pictures::tests::own_cache("tests::a_held_picture_changed_in_the_cache_is_refused_at_a_save").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.rtf");
        let printer = std::fs::read(PRINTER).unwrap();
        let picture = olo_richtext::Picture { data: printer.clone(), width: 48.0, height: 48.0, alt: "A printer".into() };
        let report = olo_richtext::Document { paragraphs: vec![olo_richtext::Paragraph { picture: Some(picture), ..Default::default() }], ..Default::default() };
        let rtf = olo_richtext::write_rtf(&report).unwrap();
        std::fs::write(&path, &rtf).unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        let held = on(&window, |d, _| d.doc.pictures_in(0..d.doc.text().len()).first().map(|(_, p)| PathBuf::from(&p.path))).expect("its picture held");
        let mut other = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)).write_to(&mut other, image::ImageFormat::Png).unwrap();
        std::fs::write(&held, other.into_inner()).unwrap();
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "refused");
        assert_eq!(std::fs::read(&path).unwrap(), rtf, "the file was written over with another picture");
        assert!(on(&window, |d, _| d.doc.edited()), "the document isn’t unsaved");
        assert!(says(&olo_kit::tr!("“{}” couldn’t be saved.", "Report.rtf")), "{:?}", said());
        assert!(says(&olo_kit::tr!("The picture “{}” can’t be read. Put its file back or remove it from the document, then save again.", "A printer")), "{:?}", said());
        assert!(!says(held.file_name().unwrap().to_str().unwrap()), "the alert named an internal cache file");
        window.close();
        // Held by an older build, under a name of 16 hex digits.
        let older = crate::pictures::holding().join("0123456789abcdef.png");
        std::fs::write(&older, &printer).unwrap();
        let notes = scratch.path().join("Notes.rtf");
        let window = open(None);
        let (picture, to) = (older.to_string_lossy().into_owned(), notes.clone());
        on(&window, move |d, cx| {
            d.reset(with_pictures(&picture, &picture), 0..0);
            d.save(Some(to), After::Nothing, cx);
        });
        settled(&window, "saved");
        let saved = olo_richtext::read(&notes).expect("a picture an older build held stopped the save");
        assert_eq!(pictures_in(&saved), ["A logo", "A printer"]);
        window.close();
    }

    /// The first item of Document ▸ Language, as the app wrote it.
    fn first_language(d: &DocView) -> String {
        match super::language_menu(d).items.first() {
            Some(olo_kit::menu::MenuItem::Action(a)) => a.english.to_string(),
            _ => String::new(),
        }
    }

    /// What a document is, and where its Save As starts: its mode, the
    /// name proposed, and the first item of its Language menu.
    fn kind_of(window: &WindowHandle<DocView>) -> (String, String, String) {
        on(window, |d, _| (d.mode.id(), d.proposed().1.into_string().unwrap(), first_language(d)))
    }

    /// File ▸ New (and Deskbar's and Tracker's new document) makes
    /// Markdown, and New Rich Text a Rich Text document. Each Save As
    /// proposes a name ending as the document would be written: a
    /// styled document of words alone is plain text, one with styles
    /// Rich Text, code its language's.
    #[test]
    fn new_documents_are_markdown_or_rich_text_and_save_under_names_that_say_so() {
        if !own_program("new_documents_are_markdown_or_rich_text_and_save_under_names_that_say_so") {
            return;
        }
        let program_ended = styled_edit();
        to_hub(ToHub::New);
        to_hub(ToHub::NewRich);
        hub(|hub| hub.handle_args(&["--new-window".to_owned()], None));
        let windows: Vec<_> = documents().into_iter().map(|(_, w)| w).collect();
        let s = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
        assert_eq!(kind_of(&windows[0]), s("markdown", "Untitled.md", "Plain Text"));
        assert_eq!(kind_of(&windows[1]), s("styled", "Untitled 2.rtf", "Rich Text"));
        assert_eq!(kind_of(&windows[2]), s("markdown", "Untitled 3.md", "Plain Text"));
        let new = &windows[0];
        on(new, |d, _| {
            typed(d, "Agenda");
            d.choose_language("styled");
        });
        assert_eq!(kind_of(new), s("styled", "Untitled.txt", "Plain Text"));
        on(new, |d, _| d.doc.restyle(0..6, 0..0, |s| s.bold = true));
        assert_eq!(kind_of(new), s("styled", "Untitled.rtf", "Rich Text"));
        on(&windows[2], |d, _| d.choose_language("rust"));
        assert_eq!(kind_of(&windows[2]), s("rust", "Untitled 3.rs", "Plain Text"));
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t end with its last window");
    }

    /// A Word file opened is a copy: nothing of it is unsaved until it is
    /// changed (the file it came from holds it), so it closes without a
    /// question, and still after a reload. Its Save As starts beside that
    /// file, with its name ending as the window would write it: as Rich
    /// Text, or `.md` once it is made Markdown, so a Rich Text file's copy
    /// made Markdown isn't proposed to be written over it. A copy kept by
    /// an older build, which knew none of this, comes back unsaved, as it
    /// did.
    #[test]
    fn a_word_file_opened_is_a_copy_unsaved_only_once_changed() {
        if !own_program("a_word_file_opened_is_a_copy_unsaved_only_once_changed") {
            return;
        }
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_owned();
        let source = dir.join("Report.docx");
        let bold = [Run { len: 6, style: Style { bold: true, ..Style::default() } }];
        std::fs::write(&source, olo_richtext::write_docx(&super::convert::to_rich("Agenda", &bold, &[], Align::Left)).unwrap()).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(source.clone()));
        imported(release, answered);
        let (shown, window) = documents().into_iter().next().expect("the copy’s window");
        assert_eq!(shown, None, "a copy is shown as the file it came from");
        let as_copy = |window: &WindowHandle<DocView>| on(window, |d, _| (d.doc.edited(), d.proposed(), first_language(d)));
        let untouched = (false, (dir.clone(), std::ffi::OsString::from("Report.rtf")), "Rich Text".to_owned());
        assert_eq!(as_copy(&window), untouched);
        // Reloaded, as it was; from an older build, unsaved.
        let state: serde_json::Value = serde_json::from_str(&on(&window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
        let reloaded = restored(serde_json::json!([state.clone()]));
        assert_eq!(as_copy(&reloaded.docs[0].window), untouched);
        let mut older = state;
        for field in ["rich", "copied_from", "unsaved", "real_folder", "page_only_here", "page_not_kept_said"] {
            older.as_object_mut().unwrap().remove(field);
        }
        let older = restored(serde_json::json!([older]));
        assert!(on(&older.docs[0].window, |d, _| d.doc.edited()), "a copy from an older build came back saved");
        // Changed, it is unsaved.
        on(&window, |d, _| typed(d, " for Monday"));
        assert!(as_copy(&window).0, "a changed copy isn’t unsaved");
        // Emptied, it is unsaved, and still after a reload; an untitled
        // window whose only change is its header too. A copy of an empty
        // file, not changed, is not.
        let reloaded = |window: &WindowHandle<DocView>| {
            let state: serde_json::Value = serde_json::from_str(&on(window, |d, cx| d.save_state(cx)).unwrap()).unwrap();
            let hub = restored(serde_json::json!([state]));
            on(&hub.docs[0].window, |d, _| (d.doc.text().to_owned(), d.doc.edited()))
        };
        on(&window, |d, _| {
            let all = 0..d.doc.text().len();
            let change = d.doc.replace(all, "", 0..0);
            d.changed(change, 0..0);
        });
        assert_eq!(reloaded(&window), (String::new(), true), "an emptied copy came back saved");
        to_hub(ToHub::New);
        let headed = documents().into_iter().nth(1).expect("a new window").1;
        // (As Header & Footer's OK sets it.)
        on(&headed, |d, _| {
            d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
            d.doc.layout_changed();
        });
        assert_eq!(reloaded(&headed), (String::new(), true), "an untitled window with only a header came back saved");
        std::fs::write(&source, olo_richtext::write_docx(&olo_richtext::Document::default()).unwrap()).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(source.clone()));
        imported(release, answered);
        let empty = documents().into_iter().nth(2).expect("the empty copy’s window").1;
        assert_eq!(reloaded(&empty), (String::new(), false), "a copy of an empty file, not changed, came back unsaved");
        // A Rich Text file StyledEdit saved with Wrap Lines off opens as
        // itself, with it off.
        let notes = dir.join("Notes.rtf");
        let plain = [Run { len: 5, style: Style::default() }];
        let rtf = olo_richtext::write_rtf(&super::convert::to_rich("Notes", &plain, &[], Align::Left)).unwrap();
        doc::save(&notes, std::str::from_utf8(&rtf).unwrap(), false, None).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(notes.clone()));
        imported(release, answered);
        let (at, window) = documents().into_iter().nth(3).expect("the Rich Text file’s window");
        assert_eq!(at, Some(notes), "a Rich Text file StyledEdit wrote came in as a copy");
        assert!(!on(&window, |d, _| d.doc.wrap), "Wrap Lines kept beside a Rich Text file wasn’t read");
        // A copy of another program's Rich Text file (no mark) made
        // Markdown: Save As proposes `.md` beside it, and saved there, the
        // Rich Text file is as it was.
        let report = dir.join("Report.rtf");
        let empty = b"{\\rtf1\\ansi\\deff0 }".to_vec();
        std::fs::write(&report, &empty).unwrap();
        let (release, answered) = hold_import();
        to_hub(ToHub::Open(report.clone()));
        imported(release, answered);
        let markdown = documents().into_iter().nth(4).expect("the empty Rich Text copy’s window").1;
        let proposed = on(&markdown, |d, _| {
            d.choose_language("markdown");
            typed(d, "# Agenda");
            d.proposed()
        });
        assert_eq!(proposed, (dir.clone(), std::ffi::OsString::from("Report.md")), "a copy made Markdown was proposed as Rich Text");
        let to = proposed.0.join(&proposed.1);
        on(&markdown, move |d, cx| d.save(Some(to), After::Nothing, cx));
        settled(&markdown, "saved as Markdown");
        assert_eq!(std::fs::read(&report).unwrap(), empty, "the Rich Text file a copy came from was written over");
        assert!(text_in(&dir.join("Report.md")).starts_with("# Agenda"));
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t end with its last window");
    }

    /// A Word, OpenDocument or Rich Text file whose pictures can't be
    /// kept in the cache (a full disk, a folder that can't be written)
    /// isn't opened, and the alert says why. Before, it opened without
    /// them, and its first save left them out with nothing said.
    #[test]
    fn a_document_whose_pictures_cant_be_stored_isnt_opened() {
        // The worker and the first window must start in the same language.
        let ran = crate::pictures::tests::own_cache_with(std::thread::current().name().unwrap(), |child, _| {
            child.env("OLO_LANGUAGE", "de");
        });
        if ran.is_some() {
            return;
        }
        let pictures = crate::pictures::holding();
        let held = crate::pictures::hold(&std::fs::read(PRINTER).unwrap()).unwrap();
        std::fs::remove_file(&held).unwrap();
        std::fs::create_dir(&held).unwrap();
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("Report.docx");
        let d = with_pictures(PRINTER, PRINTER);
        std::fs::write(&source, olo_richtext::write_docx(&super::convert::to_rich(d.text(), d.runs(), d.paras(), Align::Left)).unwrap()).unwrap();
        let check = |name: &str| {
            let (release, answered) = hold_import();
            to_hub(ToHub::Open(scratch.path().join(name)));
            imported(release, answered);
            assert!(documents().is_empty(), "opened without its pictures");
            assert_eq!(olo_kit::words::current().code, "de");
            let title = olo_kit::tr!("“{}” couldn’t be opened.", name);
            let reason = olo_kit::tr!("Its pictures couldn’t be stored. {}", tr("The folder can’t be written to."));
            assert_import_error(&title, &reason);
        };
        check("Report.docx");
        std::fs::remove_dir(&held).unwrap();
        std::fs::set_permissions(&pictures, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        std::fs::rename(source, scratch.path().join("Copy.docx")).unwrap();
        check("Copy.docx");
        close_what_is_left();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit didn’t end with its alert");
    }

    /// A window writes its file one save at a time, and closes only over
    /// what it wrote. Each case holds a real writer before it touches
    /// the file and asks for something else meanwhile. A second writer
    /// beside the first could finish first and be overwritten by the
    /// older text. A window that closed while its writer was out lost
    /// what was typed since, or let an upgrade go ahead with the file
    /// half made. A name chosen in Save As that is silently not written
    /// leaves the person thinking they have a copy.
    #[test]
    fn a_window_writes_one_save_at_a_time_and_closes_only_over_what_it_wrote() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "Agenda").unwrap();
            path
        };
        let close_answered = |window: &WindowHandle<DocView>, choice: Unsaved| on(window, move |d, cx| d.answer_question(After::Close, choice, cx));

        // A slow save, a word typed while it is written, then Close.
        // The writer that is out takes the closing, with no question
        // yet and no second writer. When it answers, the word is
        // unsaved, so the window stays and asks.
        let slow = file("Slow.txt");
        let window = open(Some(&slow));
        settled(&window, "opened");
        let release = hold_next(&window);
        let asked_at_once = on(&window, |d, cx| {
            typed(d, " one");
            d.command("save", cx);
            typed(d, " two");
            d.command("close", cx);
            d.asking
        });
        assert!(!asked_at_once, "closing asked about a document whose save was still being written");
        released(&window, release, "a slow save, closed meanwhile");
        assert_eq!(text_in(&slow), "Agenda one");
        assert_eq!(answer(&window, |d| (d.doc.edited(), d.asking)), Some((true, true)), "the window closed over a word typed while its save was written, or didn’t ask about it");
        // Answered Save: the word is written and the window closes.
        let release = hold_next(&window);
        close_answered(&window, Unsaved::Save);
        released(&window, release, "asked and answered Save");
        assert_eq!(text_in(&slow), "Agenda one two");
        assert!(closed(&window), "the window stayed open after its save was written");

        // The other order: the slow save answers first, then the
        // question is answered Save.
        let window = open(Some(&slow));
        settled(&window, "opened again");
        let release = hold_next(&window);
        on(&window, |d, cx| {
            typed(d, " three");
            d.command("save", cx);
            typed(d, " four");
        });
        released(&window, release, "a slow save");
        let release = hold_next(&window);
        close_answered(&window, Unsaved::Save);
        released(&window, release, "then closed and answered Save");
        assert_eq!(text_in(&slow), "Agenda one two three four");
        assert!(closed(&window));

        // The question open, a Save started, and the question answered
        // Don’t Save while that writer is out: the window waits for the
        // writer all the same, and an upgrade with it.
        let kept = file("Kept.txt");
        let window = open(Some(&kept));
        settled(&window, "opened");
        let guard = on(&window, |d, _| d.saving_said.clone());
        let release = hold_next(&window);
        on(&window, |d, cx| {
            typed(d, " one");
            d.command("save", cx);
        });
        close_answered(&window, Unsaved::DontSave);
        assert_eq!(answer(&window, |d| d.saving()), Some(true), "Don’t Save closed the window over a writer that was out");
        assert!(guard.load(Ordering::Relaxed), "an upgrade wouldn’t wait for the save");
        released(&window, release, "answered Don’t Save while it was written");
        assert_eq!(text_in(&kept), "Agenda one");
        assert!(closed(&window));

        // A writer out, and a name chosen in Save As: the copy isn't
        // written, and StyledEdit says so once. Closing, answered Save,
        // then goes to the writer that is out, and the refusal is still
        // there when the window has closed.
        let (first, copy) = (file("First.txt"), dir.join("Second writer.txt"));
        let window = open(Some(&first));
        settled(&window, "opened");
        let release = hold_next(&window);
        let name = copy.clone();
        on(&window, move |d, cx| {
            typed(d, " one");
            d.command("save", cx);
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
        });
        close_answered(&window, Unsaved::Save);
        assert_eq!(said_times(&super::not_saved_while_busy_said("Second writer.txt")), 1, "{:?}", said());
        released(&window, release, "a name chosen beside a writer");
        assert!(!copy.exists(), "a second writer ran beside the first");
        assert_eq!(text_in(&first), "Agenda one");
        assert!(closed(&window));
        assert_eq!(said_times(&super::not_saved_while_busy_said("Second writer.txt")), 1, "the refusal went with the window that closed: {:?}", said());

        // Nothing unsaved, and a copy being written under another name.
        // The close box, Close and Quit all wait for it, and so does an
        // upgrade. Written, the window closes.
        let (clean, copy) = (file("Clean.txt"), dir.join("Clean copy.txt"));
        let window = open(Some(&clean));
        settled(&window, "opened");
        let guard = on(&window, |d, _| d.saving_said.clone());
        let release = hold_next(&window);
        let name = copy.clone();
        let by_its_box = on(&window, move |d, cx| {
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
            let by_its_box = d.close_requested(cx);
            d.command("close", cx);
            by_its_box
        });
        assert!(!by_its_box, "the close box closed the window over a copy that was being written");
        assert_eq!(answer(&window, |d| d.saving()), Some(true), "Close closed the window over a copy that was being written");
        assert!(guard.load(Ordering::Relaxed), "an upgrade wouldn’t wait for the copy");
        released(&window, release, "closed while a copy was written");
        assert_eq!(text_in(&copy), "Agenda");
        assert!(closed(&window) && !guard.load(Ordering::Relaxed));

        // The same where the copy can't be written (no such folder):
        // the window says so and stays, and an upgrade waits no longer.
        let nowhere = dir.join("No such folder").join("Nowhere.txt");
        let window = open(Some(&clean));
        settled(&window, "opened");
        let guard = on(&window, |d, _| d.saving_said.clone());
        let release = hold_next(&window);
        on(&window, move |d, cx| {
            d.chosen(Purpose::SaveAs(After::Nothing), Some(nowhere), cx);
            d.close_requested(cx);
        });
        released(&window, release, "closed while a copy that fails was written");
        assert_eq!(answer(&window, |d| d.saving()), Some(false), "the window closed over a copy that couldn’t be written");
        assert!(!guard.load(Ordering::Relaxed));
        assert!(says(&olo_kit::tr!("“{}” couldn’t be saved.", "Nowhere.txt")), "{:?}", said());
        window.close();
        close_what_is_left();
    }

    /// A window reads its file one read at a time, never beside a
    /// writer, and an answer about a document it no longer holds changes
    /// nothing. A second read answered after the first erased what was
    /// typed between them. A Revert confirmed for the file a document
    /// had, taken after Save As moved it to another, threw away what
    /// had come into it since. A name chosen in Save As while the file
    /// was read, or after it couldn't be, was dropped without a word.
    #[test]
    fn a_window_reads_its_file_once_at_a_time_and_old_answers_change_nothing() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let file = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "Agenda").unwrap();
            path
        };
        let revert_confirmed = |window: &WindowHandle<DocView>, asked: super::RevertAsked| on(window, move |d, cx| d.revert_confirmed(asked, cx));
        let asked = |window: &WindowHandle<DocView>| on(window, |d, _| d.revert_token());

        // Revert to Saved, confirmed twice before the read answers: one
        // read serves both (a second, had it started, would have taken
        // the spare hold). What is typed after its answer stays.
        let twice = file("Twice.txt");
        let window = open(Some(&twice));
        settled(&window, "opened");
        on(&window, |d, _| typed(d, " draft"));
        let release = hold_next(&window);
        let question = asked(&window);
        revert_confirmed(&window, question.clone());
        let spare = hold_next(&window);
        revert_confirmed(&window, question);
        assert!(on(&window, |d, _| d.held.take().is_some()), "a second read was started beside the first");
        drop(spare);
        released(&window, release, "reverted");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Agenda");
        on(&window, |d, _| typed(d, "s"));
        settled(&window, "typed after the revert");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Agendas", "an answer from a second read erased what was typed after the first");
        window.close();

        // Revert confirmed while a copy is written under another name:
        // nothing is read beside the writer, and the document is the
        // copy's from then, so the Revert is dropped. (Read all the
        // same, the first file's answer found a window on another path
        // and left it reading for good.)
        let (from, to) = (file("From.txt"), dir.join("To.txt"));
        let window = open(Some(&from));
        settled(&window, "opened");
        let release = hold_next(&window);
        let name = to.clone();
        on(&window, |d, _| typed(d, " draft"));
        let first = on(&window, |d, _| (d.asked, d.token()));
        let question = asked(&window);
        on(&window, move |d, cx| d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx));
        revert_confirmed(&window, question.clone());
        released(&window, release, "reverted while a copy was written");
        assert_eq!(on(&window, |d, _| (d.path.clone(), d.loading(), d.doc.text().to_owned())), (Some(to.clone()), false, "Agenda draft".to_owned()));
        assert_eq!((text_in(&from).as_str(), text_in(&to).as_str()), ("Agenda", "Agenda draft"));
        // A picture comes into the copy. Then the two questions that
        // were open about the first file are answered, Revert and Don’t
        // Save: both are about a document this no longer is (Don't Save
        // asks again, E14).
        let document = on(&window, |d, _| d.documents);
        window.messenger().send(DocMsg::Picture(document, dir.join("Photo.png"), Some((64, 48).into()), None, None));
        let with_picture = on(&window, |d, _| (d.doc.text().to_owned(), d.doc.generation, d.doc.edited()));
        assert!(with_picture.2, "the picture didn’t come into the document");
        on(&window, move |d, cx| {
            d.revert_confirmed(question, cx);
            d.unsaved_answered(first.0, first.1, After::Close, olo_kit::widgets::Leaving::Closing, None, Some(Unsaved::DontSave), cx);
        });
        assert_eq!(
            answer(&window, |d| (d.doc.text().to_owned(), d.doc.generation, d.doc.edited(), d.loading())),
            Some((with_picture.0, with_picture.1, true, false)),
            "an answer about the file the document had threw away what came into the one it has"
        );
        window.close();

        // Save As during a first read has nothing to write. If the
        // read fails, Save As and Export must still refuse to write
        // while the window waits for the app to close it.
        let shut = dir.join("Shut");
        std::fs::create_dir(&shut).unwrap();
        let inside = shut.join("Inside.txt");
        std::fs::write(&inside, "Agenda").unwrap();
        let (window, release) = open_reading(&inside);
        let guard = on(&window, |d, _| d.saving_said.clone());
        let (during, after, exported) = (dir.join("During the read.txt"), dir.join("After it failed.txt"), dir.join("Exported after it failed.md"));
        let name = during.clone();
        on(&window, move |d, cx| d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx));
        searchable(&shut, false);
        if std::fs::metadata(&inside).is_err() {
            released(&window, release, "a read that fails");
            let (name, export) = (after.clone(), exported.clone());
            let waiting = on(&window, move |d, cx| {
                d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
                d.chosen(Purpose::Export(Format::Markdown), Some(export), cx);
                matches!(d.work, Work::Closing)
            });
            assert!(waiting, "the window wasn’t waiting to be closed after its read failed");
            let times = [
                said_times(&super::not_saved_while_busy_said("During the read.txt")),
                said_times(&super::not_saved_unread_said("After it failed.txt")),
                said_times(&super::not_exported_unread_said("Exported after it failed.md")),
            ];
            assert_eq!(times, [1, 1, 1], "{:?}", said());
            let alerts = ["After it failed.txt", "Exported after it failed.md"].map(|name| said().iter().filter(|said| said.contains(name)).count());
            assert_eq!(alerts, [1, 1], "a name refused after the read failed was given a second explanation: {:?}", said());
            window.messenger().send(DocMsg::Close);
            assert!(closed(&window));
            assert!(!during.exists() && !after.exists() && !exported.exists(), "a copy was written from a document whose file was being read, or couldn’t be");
            assert!(!guard.load(Ordering::Relaxed));
        } else {
            drop(release);
            window.close();
        }
        searchable(&shut, true);

        // A copy exported while the file is first read. The window holds
        // an empty document then, and the export wrote that over the
        // file named: the document's own, here. The Export commands are
        // greyed meanwhile, and a name chosen in an Export panel that
        // was already open isn't written: StyledEdit says so once.
        let original = file("Exported.txt");
        let (window, release) = open_reading(&original);
        let name = original.clone();
        let greyed = on(&window, move |d, cx| {
            let greyed = ["pdf", "docx", "odt", "rtf", "md", "html"].map(|format| !d.may_run(&format!("export:{format}")));
            d.chosen(Purpose::Export(Format::Markdown), Some(name), cx);
            greyed
        });
        assert_eq!(greyed, [true; 6], "an export could be asked for while the file was read");
        released(&window, release, "an export during the first read");
        assert_eq!(said_times(&super::not_exported_said("Exported.txt")), 1, "{:?}", said());
        assert_eq!(text_in(&original), "Agenda", "an export made while the file was read was written over it");
        assert!(on(&window, |d, _| d.may_run("export:md") && d.doc.text() == "Agenda"), "the document read can't be exported");
        window.close();
        close_what_is_left();
    }

    #[test]
    fn a_markdown_selection_follows_the_window_language_without_translating_the_text() {
        if olo_kit::lint::own_program(std::thread::current().name().unwrap()).is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Open Save.md");
        const TEXT: &str = "Open Save\nMarkdown Source";
        std::fs::write(&path, TEXT).unwrap();
        let window = open(Some(&path));
        settled(&window, "opened the Markdown file");
        on(&window, |d, cx| {
            d.command("source", cx);
            d.select_bytes("Open Save\n".len()..TEXT.len());
            cx.invalidate();
        });
        for (language, position, count, mode) in [
            ("en", "Line 2, Column 16", "2 of 4 words", "Markdown Source"),
            ("de", "Zeile 2, Spalte 16", "2 von 4 Wörtern", "Markdown-Quelltext"),
            ("en", "Line 2, Column 16", "2 of 4 words", "Markdown Source"),
        ] {
            on(&window, move |_, cx| {
                olo_kit::words::set(language);
                cx.invalidate();
            });
            let labels = said();
            assert!(labels.iter().any(|line| line.contains(position) && line.contains(count) && line.ends_with(mode)), "{language}: {labels:?}");
            assert_eq!(on(&window, |d, _| d.selected_text().to_owned()), "Markdown Source");
        }
        window.close();
    }

    #[test]
    fn the_status_line_counts_selected_words_in_the_windows_language() {
        use olo_kit::px;

        let ran = olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", "de");
        });
        if ran.is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Wiese.txt");
        std::fs::write(&path, b"Gr\xfcne Wiese").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened the Latin-1 file");
        assert!(says("Zeile 1, Spalte 1") && says("2 Wörter") && says("Latin-1 (wird als UTF-8 gespeichert)"), "{:?}", said());
        on(&window, |d, cx| {
            d.select_bytes(0.."Grüne".len());
            cx.invalidate();
        });
        assert!(says("1 von 2 Wörtern"), "{:?}", said());
        on(&window, |d, cx| {
            d.read_only = true;
            d.styles_unreadable = true;
            cx.resize_window(olo_kit::size(px(280.0), px(440.0)));
            cx.invalidate();
        });
        for scale in [1.0, 1.5, 2.0] {
            window.with(move |cx| cx.set_headless_scale(scale));
            olo_kit::lint::until_drawn(&window, "the narrow document", move |_, cx| cx.viewport_size().width == px(280.0) && cx.scale_factor() == scale);
            let status = olo_kit::lint::nodes(&window).into_iter().filter_map(|n| n.name).find(|name| name.contains("Schreibgeschützt")).unwrap();
            assert!(status.contains("Stile unlesbar") && !status.contains("Latin-1") && !status.contains("Wörtern"), "{scale}×: {status}");
        }
        window.close();
    }

    #[test]
    fn a_broken_picture_offer_falls_back_to_the_copied_file() {
        if crate::pictures::tests::own_cache("tests::a_broken_picture_offer_falls_back_to_the_copied_file").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("pasted-file-");
        let source = dir.path().join("Copied picture.png");
        let file = std::fs::read(PRINTER).unwrap();
        std::fs::write(&source, &file).unwrap();
        let mut png = Vec::new();
        olo_xdg::write_screenshot_png(&mut png, (2, 1), &[255; 8], 1.0).unwrap();
        let paste = |bytes: &[u8]| {
            let window = open(None);
            let picture = olo_kit::Image::from_bytes(olo_kit::ImageFormat::Png, bytes.to_vec());
            let text = ClipboardEntry::String(olo_kit::ClipboardString::new("caption".into()));
            let item = ClipboardItem::from_entries(vec![ClipboardEntry::Image(picture), text]).and_data("text/uri-list", olo_kit::files::file_uri(&source).into_bytes());
            on(&window, move |d, cx| olo_kit::editor::paste_read(d, 0, item, cx));
            olo_kit::lint::until_drawn(&window, "the paste", |d, _| !d.doc.text().is_empty());
            let result = on(&window, |d, _| (d.doc.text().to_owned(), d.doc.pictures_in(0..d.doc.text().len()).first().map(|p| p.1.path.clone())));
            window.close();
            (result.0, result.1.map(|p| std::fs::read(p).unwrap()))
        };
        for (offered, wanted) in [(b"invalid".as_slice(), &file), (&png[..16], &file), (png.as_slice(), &png)] {
            let (text, picture) = paste(offered);
            assert_eq!(text, "\u{fffc}");
            assert!(picture.as_ref() == Some(wanted), "the wrong picture was pasted");
        }
        std::fs::remove_file(&source).unwrap();
        assert_eq!(paste(&png[..16]), ("caption".into(), None));
    }

    fn editor_key(window: &WindowHandle<DocView>, key: &'static str) {
        olo_kit::lint::drawn(window, move |cx| cx.headless_key(key)).recv_timeout(HANG_GUARD).unwrap();
    }

    #[test]
    fn selecting_and_deleting_a_letter_keeps_its_marks_together() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        for letter in ["é", "e\u{301}", "🧑‍🌾", "🇫🇷", "👍🏽", "☘️"] {
            on(&window, move |d, cx| {
                d.reset(doc::Doc::new(format!("caf{letter}!"), None), 0..3 + letter.len());
                d.editor.focus(cx);
                cx.invalidate();
            });
            editor_key(&window, "right");
            editor_key(&window, "shift-left");
            assert_eq!(on(&window, |d, _| d.selected_text().to_owned()), letter);
            editor_key(&window, "x->Ё");
            assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "cafЁ!");
        }
        on(&window, |d, cx| {
            d.reset(doc::Doc::new("ABe\u{301}👩‍💻🇫🇷!".into(), None), 1..1);
            cx.invalidate();
        });
        editor_key(&window, "right");
        editor_key(&window, "shift-right");
        assert_eq!(on(&window, |d, _| d.selected_text().to_owned()), "e\u{301}");
        editor_key(&window, "right");
        editor_key(&window, "backspace");
        editor_key(&window, "delete");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "AB🇫🇷!");
        window.close();
    }

    #[test]
    fn a_word_selected_with_arrows_or_a_double_click_includes_its_accents() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        const WORD: &str = "cafe\u{301}";
        on(&window, |d, cx| {
            d.reset(doc::Doc::new(format!("{WORD} sample"), None), 0..0);
            d.editor.focus(cx);
            cx.invalidate();
        });
        editor_key(&window, "alt-shift-right");
        assert_eq!(on(&window, |d, _| d.selected_text().to_owned()), WORD);
        editor_key(&window, "home");
        editor_key(&window, "alt-right");
        assert_eq!(on(&window, |d, _| d.editor.caret()), WORD.len());
        editor_key(&window, "alt-shift-left");
        assert_eq!(on(&window, |d, _| (d.selected_text().to_owned(), d.editor.caret())), (WORD.to_owned(), 0));
        editor_key(&window, "end");
        let at = olo_kit::lint::drawn(&window, |cx| {
            let field = olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "TextInput").unwrap();
            olo_kit::point(olo_kit::px(field.x + super::m::TEXT_INSET + 8.), olo_kit::px(field.y + 10.))
        });
        for down in [true, false] {
            olo_kit::lint::drawn(&window, move |cx| cx.headless_clicks(at, olo_kit::MouseButton::Left, down, Default::default(), 2)).recv_timeout(HANG_GUARD).unwrap();
        }
        editor_key(&window, "z->Z");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Z sample");
        window.close();
    }

    #[test]
    fn editing_mixed_line_endings_keeps_each_break_and_the_following_styles_together() {
        let _lint = olo_kit::lint::Lint::new();
        const TEXT: &str = "abc\r\n雪\nlast\r\n";
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Garden.txt");
        std::fs::write(&path, TEXT).unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            d.select_bytes(0..0);
            d.editor.focus(cx);
            cx.invalidate();
        });
        editor_key(&window, "end");
        editor_key(&window, "1->!");
        assert!(on(&window, |d, cx| d.command("save", cx)));
        settled(&window, "saved");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abc!\r\n雪\nlast\r\n");

        for (keys, expected) in [
            (&["end", "backspace"][..], "ab\r\n雪\nlast\r\n"),
            (&["end", "delete"], "abc雪\nlast\r\n"),
            (&["down", "home", "backspace"], "abc雪\nlast\r\n"),
            (&["end", "enter"], "abc\r\n\r\n雪\nlast\r\n"),
            (&["down", "end", "enter"], "abc\r\n雪\n\nlast\r\n"),
            (&["ctrl-end", "enter"], "abc\r\n雪\nlast\r\n\r\n"),
        ] {
            on(&window, |d, cx| {
                let runs = vec![
                    Run { len: "abc\r\n".len(), style: Style::default() },
                    Run { len: "雪".len(), style: Style { bold: true, ..Style::default() } },
                    Run { len: "\nlast\r\n".len(), style: Style::default() },
                ];
                d.reset(doc::Doc::new(TEXT.into(), Some(runs)), 0..0);
                cx.invalidate();
            });
            for &key in keys {
                editor_key(&window, key);
            }
            let (text, before, snow) = on(&window, |d, _| {
                let at = d.doc.text().find('雪').unwrap();
                (d.doc.text().to_owned(), d.doc.style_at(at).bold, d.doc.style_at(at + '雪'.len_utf8()).bold)
            });
            assert_eq!(text, expected, "{keys:?}");
            assert!(!before && snow, "bold moved after {keys:?}");
        }
        window.close();
    }

    #[test]
    fn a_table_picture_fits_its_column_on_screen_and_on_paper() {
        if crate::pictures::tests::own_cache("tests::a_table_picture_fits_its_column_on_screen_and_on_paper").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        let mut png = Vec::new();
        olo_xdg::write_screenshot_png(&mut png, (480, 240), &vec![255; 480 * 240 * 4], 1.0).unwrap();
        on(&window, move |d, cx| {
            let row = doc::Row { columns: vec![1.0, 3.0], header: false };
            d.reset(doc::Doc::with_paras("\tOwner".into(), None, Some(vec![doc::Para { row: Some(row), ..Default::default() }])), 0..0);
            let picture = olo_kit::Image::from_bytes(olo_kit::ImageFormat::Png, png);
            olo_kit::editor::paste_read(d, 0, ClipboardItem::from_entries(vec![ClipboardEntry::Image(picture)]), cx);
        });
        olo_kit::lint::until_drawn(&window, "the picture in the first cell", |d, _| d.doc.text() == "\u{fffc}\tOwner");
        let (input, (left, width)) = on(&window, |d, cx| {
            d.editor.select(d.doc.text(), 0..3);
            cx.invalidate();
            (d.page_input().0, d.editor.text_span().unwrap())
        });
        let inset = olo_kit::editor::CELL_INSET.0;
        let room = |width: f32| (width / 4.0).round() - 2.0 * inset;
        // The selection tints the exact rectangle of the painted picture.
        let fills = olo_kit::lint::drawn(&window, olo_kit::review::drawn_fills);
        let fits = fills.iter().any(|f| (f.rect.min.x - left - inset).abs() <= 1.0 && (f.rect.width() - room(width)).abs() <= 1.0 && (f.rect.height() - room(width) / 2.0).abs() <= 1.0);
        let paper = olo_print::PAPERS[0];
        let pages = super::pages::pages(input, paper);
        let image = pages[0].items.iter().find_map(|item| match item {
            olo_print::Item::Image { w, h, .. } => Some((*w, *h)),
            _ => None,
        });
        let printed = room(paper.width - 2.0 * super::pages::MARGIN);
        let saved = on(&window, |d, _| d.doc.pictures_in(0..3)[0].1.width);
        window.close();
        assert_eq!((fits, image, saved), (true, Some((printed, printed / 2.0)), 360.0));
    }

    #[test]
    fn pasting_a_screenshot_keeps_its_size_across_display_scales() {
        if crate::pictures::tests::own_cache("tests::pasting_a_screenshot_keeps_its_size_across_display_scales").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        for (index, scale) in [1.0, 1.25, 1.5, 1.75, 2.0].into_iter().enumerate() {
            let pixels = ((200.0 * scale) as u32, (100.0 * scale) as u32);
            let mut png = Vec::new();
            olo_xdg::write_screenshot_png(&mut png, pixels, &vec![255; (pixels.0 * pixels.1 * 4) as usize], scale).unwrap();
            let picture = olo_kit::Image::from_bytes(olo_kit::ImageFormat::Png, png.clone());
            let item = ClipboardItem::from_entries(vec![ClipboardEntry::Image(picture)]);
            on(&window, move |d, cx| olo_kit::editor::paste_read(d, 0, item, cx));
            olo_kit::lint::until_drawn(&window, "the pasted screenshot", move |d, _| d.doc.pictures_in(0..d.doc.text().len()).len() == index + 1);
            let picture = on(&window, |d, _| d.doc.pictures_in(0..d.doc.text().len()).last().unwrap().1.clone());
            assert_eq!((picture.width, picture.height), (150.0, 75.0), "scale {scale}");
            assert!(std::fs::read(&picture.path).unwrap() == png);
        }
        window.close();
    }

    /// The editor paints a selection behind the matching text. A clipped
    /// end leaves part of the word under the vertical scroll bar.
    fn whole_match_visible(window: &WindowHandle<DocView>) -> bool {
        let ink = olo_kit::style::selection_behind(&olo_kit::theme::palette(), false);
        olo_kit::lint::drawn(window, olo_kit::review::drawn_fills).iter().any(|fill| fill.color == [ink.h, ink.s, ink.l, ink.a] && !fill.cut.iter().any(|cut| *cut))
    }

    #[test]
    fn wrap_lines_keeps_a_find_match_and_the_caret_in_view() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        let found = on(&window, |d, cx| {
            let text = format!("{}silvermarker at the end of the garden path", "paper ".repeat(100));
            d.reset(doc::Doc::new(text, None), 0..0);
            d.shared.common().search.find = "silvermarker".into();
            assert!(d.find_next(cx));
            (d.bytes(), d.editor.caret())
        });
        assert!(whole_match_visible(&window), "the wrapped match was not shown");
        for wrap in [false, true] {
            on(&window, |d, cx| assert!(d.command("wrap", cx)));
            assert!(whole_match_visible(&window), "Wrap Lines {wrap} hid the match until Find Again");
            assert_eq!(on(&window, |d, _| (d.doc.wrap, d.bytes(), d.editor.caret())), (wrap, found.0.clone(), found.1));
        }

        let end = on(&window, |d, cx| {
            let end = d.doc.text().len();
            d.select_bytes(end..end);
            cx.invalidate();
            end
        });
        olo_kit::lint::drawn(&window, |_| {});
        on(&window, |d, cx| assert!(d.command("wrap", cx)));
        olo_kit::lint::drawn(&window, |_| {});
        let (selected, caret, (left, width)) = on(&window, |d, _| (d.bytes(), d.editor.caret(), d.editor.text_span().unwrap()));
        assert_eq!((selected, caret), (end..end, end));
        assert!(left < -width, "the document still shows the start of the long line");
        window.close();
    }

    #[test]
    fn wrap_lines_allows_scrolling_to_the_last_letter_after_unwrapping_spaces() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        on(&window, |d, cx| {
            d.reset(doc::Doc::new(format!("{}SILVER tail", "paper ".repeat(60)), None), 0..0);
            cx.invalidate();
        });
        olo_kit::lint::drawn(&window, |_| {});
        on(&window, |d, cx| assert!(d.command("wrap", cx)));
        olo_kit::lint::drawn(&window, |_| {});
        // Find explicitly asks to reveal the end even if the command did not.
        on(&window, |d, cx| {
            d.shared.common().search.find = "tail".into();
            assert!(d.find_next(cx));
        });
        assert!(whole_match_visible(&window), "the horizontal scroll bar stopped before the word ended");
        window.close();
    }

    #[test]
    fn page_view_marks_a_change_to_saved_wrapping() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("page-wrap-");
        let path = dir.path().join("Notes.txt");
        doc::save(&path, "Notes", false, None).unwrap();
        let window = open(Some(&path));
        settled(&window, "reading unwrapped text");
        let saved = on(&window, |d, cx| {
            assert!(!d.doc.wrap && !d.doc.edited());
            assert!(d.command("page-view", cx));
            d.command("save", cx)
        });
        assert!(saved, "Page View changed Wrap Lines but left Save disabled");
        settled(&window, "saving the new wrapping");
        assert!(doc::load(&path).unwrap().wrap);
        on(&window, |d, cx| {
            assert!(d.command("page-view", cx));
            assert!(!d.doc.edited(), "hiding the pages alone changed the document");
        });
        window.close();
    }

    #[test]
    fn a_late_picture_does_not_enter_source_text_or_a_reloaded_document() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        let (source, reloaded) = on(&window, |d, cx| {
            let picture = |document| DocMsg::Picture(document, PRINTER.into(), Some((48, 48).into()), None, None);
            d.reset(doc::Doc::new("Draft".to_owned(), None), 0..5);
            let late = picture(d.documents);
            d.choose_language("markdown");
            d.handle(late, cx);
            let source = d.doc.text().to_owned();
            d.choose_language("styled");
            let late = picture(d.documents);
            d.reset(doc::Doc::new("Revised".to_owned(), None), 0..7);
            d.handle(late, cx);
            (source, d.doc.text().to_owned())
        });
        assert_eq!((source.as_str(), reloaded.as_str()), ("Draft", "Revised"));
        window.close();
    }

    #[test]
    fn clear_and_insert_picture_keep_cell_boundaries_and_undo_together() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        let (cleared, inserted, caret, restored) = on(&window, |d, cx| {
            let row = doc::Para { row: Some(doc::Row::default()), ..Default::default() };
            d.reset(doc::Doc::with_paras("A\tB\nC\tD".into(), None, Some(vec![row.clone(), row])), 1..6);
            assert!(d.command("clear", cx));
            let cleared = d.doc.text().to_owned();
            assert!(d.command("undo", cx));
            d.handle(DocMsg::Picture(d.documents, PRINTER.into(), Some((48, 48).into()), None, None), cx);
            let (inserted, caret) = (d.doc.text().to_owned(), d.bytes());
            assert!(d.command("undo", cx));
            (cleared, inserted, caret, d.doc.text().to_owned())
        });
        assert_eq!(cleared, "A\t\n\tD");
        assert_eq!((inserted.as_str(), caret), ("A\u{fffc}\t\n\tD", 4..4));
        assert_eq!(restored, "A\tB\nC\tD");
        window.close();
    }

    #[test]
    fn picture_paste_reports_storage_failure_without_replacing_the_selection() {
        if crate::pictures::tests::own_cache("tests::picture_paste_reports_storage_failure_without_replacing_the_selection").is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let cache = crate::pictures::holding();
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, b"not a directory").unwrap();
        let window = open(None);
        let picture = olo_kit::Image::from_bytes(olo_kit::ImageFormat::Png, std::fs::read(PRINTER).unwrap());
        let item = ClipboardItem::from_entries(vec![ClipboardEntry::Image(picture), ClipboardEntry::String(olo_kit::ClipboardString::new("replacement".into()))]);
        on(&window, move |d, cx| {
            d.reset(doc::Doc::new("original".into(), None), 0..8);
            olo_kit::editor::paste_read(d, 0, item, cx);
        });
        let until = std::time::Instant::now() + Duration::from_secs(8);
        while !says("The picture couldn’t be pasted.") {
            assert!(std::time::Instant::now() < until, "no alert after a failed picture paste: {:?}", said());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(says("couldn’t store") && !says("(os error"), "{:?}", said());
        assert_eq!(on(&window, |d, _| (d.doc.text().to_owned(), d.bytes(), d.doc.undo_name().is_some())), ("original".to_owned(), 0..8, false));
        close_what_is_left();
    }

    /// Paste in a styled document takes a picture only when StyledEdit
    /// can read it, and keeps the text that came with it. An empty picture
    /// or a drawing (SVG) offered beside text pastes the text. So does a
    /// picture whose header reads but whose pixels don't, found on the
    /// paste's worker before it goes in. That text goes in as Paste puts
    /// text, and one put in a table's cells keeps them. An empty text is
    /// none: the selection stays and the alert says why. A picture pasted
    /// again, or twice at once, is decoded once, and one whose held file
    /// was cut short since is held again whole and goes in.
    #[test]
    fn a_picture_styled_edit_cant_read_pastes_the_text_that_came_with_it() {
        // (The paste's worker keeps the picture in the cache: this runs in
        // a cache of its own.)
        if let Some(dir) = crate::pictures::tests::own_cache("tests::a_picture_styled_edit_cant_read_pastes_the_text_that_came_with_it") {
            assert_eq!(crate::pictures::tests::held_in(&dir), 2, "only the two decodable pictures belong in the cache");
            return;
        }
        use olo_kit::{ClipboardData, ClipboardString, Image, ImageFormat};
        use std::time::Instant;
        // (The lint's program, which the alert is read from.)
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        settled(&window, "opened");
        let cells = || Some("cells as text".to_owned());
        let paste = |picture: ClipboardEntry| {
            let item = ClipboardItem::from_entries(vec![picture, ClipboardEntry::String(ClipboardString::new("cells as text".into()))]);
            on(&window, move |d, cx| {
                let mut text = None;
                d.editor(0, cx, &mut |_, doc, _| text = doc.paste(&item, 0..0));
                (text, d.pasted.take().map(|paste| (paste.offered, paste.text)))
            })
        };
        let empty = ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, Vec::new()));
        assert_eq!(paste(empty), (cells(), None), "an empty picture");
        let drawing = ClipboardEntry::Data(ClipboardData { mime: "image/svg+xml".into(), bytes: b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..].into() });
        assert_eq!(paste(drawing), (cells(), None), "a drawing");
        let png = b"\x89PNG\r\n\x1a\nthe rest".to_vec();
        let picture = ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, png));
        assert_eq!(paste(picture.clone()), (None, Some((Some(picture), cells()))), "a picture");

        // A BMP whose header reads (4 × 4) and whose pixels aren't there,
        // given to the paste's worker as a Paste does: its text goes in.
        let mut bmp = b"BM".to_vec();
        for v in [102u32, 0, 54, 40, 4, 4] {
            bmp.extend(v.to_le_bytes());
        }
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(24u16.to_le_bytes());
        bmp.extend([0u8; 24]);
        let before = on(&window, move |d, cx| {
            let image = ClipboardEntry::Data(ClipboardData { mime: "image/bmp".into(), bytes: bmp.into() });
            let text = ClipboardEntry::String(ClipboardString::new("cells as text".into()));
            olo_kit::editor::paste_read(d, 0, ClipboardItem::from_entries(vec![image, text]), cx);
            d.doc.generation
        });
        let until = Instant::now() + HANG_GUARD;
        while on(&window, |d, _| d.doc.generation) == before {
            assert!(Instant::now() < until, "hit the hang guard waiting for the paste's worker");
        }
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "cells as text", "a picture whose pixels can't be read");

        // A picture pasted twice at once, then again: each paste puts it
        // in, and it's decoded once.
        let png_of = |rgba: [u8; 4]| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 4, image::Rgba(rgba))).write_to(&mut png, image::ImageFormat::Png).unwrap();
            png.into_inner()
        };
        let png = png_of([0, 160, 80, 255]);
        let decoded = || crate::pictures::tests::DECODED.load(std::sync::atomic::Ordering::Relaxed);
        let before = decoded();
        let paste_png = |png: &[u8], times: usize| {
            let png = png.to_vec();
            on(&window, move |d, cx| {
                for _ in 0..times {
                    let image = ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, png.clone()));
                    let text = ClipboardEntry::String(ClipboardString::new("cells as text".into()));
                    olo_kit::editor::paste_read(d, 0, ClipboardItem::from_entries(vec![image, text]), cx);
                }
            });
        };
        let until_pasted = |what: &str, done: fn(&DocView) -> bool| {
            let until = Instant::now() + HANG_GUARD;
            while !on(&window, move |d, _| done(d)) {
                assert!(Instant::now() < until, "hit the hang guard waiting for {what}");
            }
        };
        let keep_only_cells = || {
            on(&window, |d, _| {
                let (from, to) = ("cells as text".len(), d.doc.text().len());
                let change = d.doc.replace(from..to, "", from..from);
                d.changed(change, from..from);
            })
        };
        paste_png(&png, 2);
        until_pasted("two pictures pasted", |d| d.doc.pictures_in(0..d.doc.text().len()).len() >= 2);
        paste_png(&png, 1);
        until_pasted("three pictures pasted", |d| d.doc.pictures_in(0..d.doc.text().len()).len() >= 3);
        assert_eq!(decoded() - before, 1, "a picture pasted twice at once, then again, decoded again");
        keep_only_cells();

        // A picture whose held file was cut short since it was held is held
        // again whole when pasted, and goes in, not its text.
        let red = png_of([200, 40, 40, 255]);
        let held = crate::pictures::hold(&red).expect("a picture held");
        std::fs::write(&held, &red[..red.len() / 2]).unwrap();
        paste_png(&red, 1);
        until_pasted("a picture held again", |d| d.doc.pictures_in(0..d.doc.text().len()).len() == 1);
        assert!(!on(&window, |d, _| d.doc.text().contains("cells as textcells as text")), "the text of a picture held again went in");
        assert_eq!(std::fs::read(&held).unwrap(), red, "the picture wasn’t held again whole");
        keep_only_cells();

        // An empty text is no text: the selection stays, and the alert
        // says why nothing went in.
        let unread = || PathBuf::from("/nonexistent/0123456789abcdef.png");
        on(&window, |d, _| d.editor.select(d.doc.text(), 0..d.doc.text().len()));
        let document = on(&window, |d, _| d.documents);
        window.messenger().send(DocMsg::Picture(document, unread(), None, Some(String::new()), None));
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "cells as text", "an empty text took the selection away");
        assert!(says(tr("StyledEdit couldn’t read the picture on the clipboard.")), "nothing went in, and nothing said why: {:?}", said());
        window.close();

        // Text put across a table's first cell and its tab keeps the
        // cells: its newline is a space, and the tab stays.
        let table = open(None);
        settled(&table, "opened");
        let counts = |t: &str| (t.matches('\t').count(), t.matches('\n').count());
        assert!(on(&table, |d, cx| d.command("table:insert", cx)), "no table inserted");
        // (The editor knows a table's cells from its layout: drawn, as the
        // table is before anyone pastes in it.)
        let (drawn, laid) = mpsc::channel();
        table.with(move |cx| {
            cx.flush_then(move |_| {
                let _ = drawn.send(());
            })
        });
        laid.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the table to be drawn");
        let before = on(&table, move |d, _| {
            let first = d.doc.text().find('\t').expect("a table's cells");
            d.editor.select(d.doc.text(), 0..first + 1);
            counts(d.doc.text())
        });
        let document = on(&table, |d, _| d.documents);
        table.messenger().send(DocMsg::Picture(document, unread(), None, Some("x\ny".into()), None));
        assert_eq!(on(&table, move |d, _| (counts(d.doc.text()), d.doc.text().contains("x y"))), (before, true), "text pasted in a table's cells broke them");
        table.close();
        close_what_is_left();
    }

    /// A document's panels close with its window, and a name chosen in
    /// one is handled exactly once, whichever comes first: the name or
    /// the window's closing. A panel is a window on a looper of its own.
    /// A Save As panel stayed open when its document closed, and a name
    /// chosen in it then went to a window that had gone: nothing was
    /// written and nothing was said. A name chosen as the window closed
    /// waited in the window's queue behind the close, and was dropped
    /// the same way.
    #[test]
    fn a_documents_panels_close_with_it_and_a_name_chosen_is_handled_once() {
        if !own_program("a_documents_panels_close_with_it_and_a_name_chosen_is_handled_once") {
            return;
        }
        let app_ended = styled_edit();
        let more_documents = olo_kit::expect_window();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        // A document with unsaved typing and its Save As panel open. The
        // panel offers the document's own name, and its note of what the
        // format keeps is in (Save waits for it).
        let with_panel = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "Agenda").unwrap();
            let window = open(Some(&path));
            settled(&window, "opened");
            let panel = on(&window, |d, cx| {
                typed(d, " one");
                d.ask_panel(Purpose::SaveAs(After::Nothing), cx);
                match &d.panels.last().expect("the panel it opened").window {
                    PanelWindow::File(panel) => panel.clone(),
                    PanelWindow::Print(_) => unreachable!("a file panel was asked for"),
                }
            });
            settled(&window, "its Save panel's note worked out");
            (path, window, panel)
        };
        // (These documents are idle: the alert says the document closed,
        // not that it was being read or saved.)
        let refused = |name: &str| said_times(&super::not_saved_closed_said(name));

        // The window closes with its panel open: the panel closes too.
        // The cancellation the closing panel sends says nothing.
        let (path, window, panel) = with_panel("Closes.txt");
        window.close();
        ended(&panel, "a panel whose document closed");
        assert_eq!(refused("Closes.txt"), 0, "{:?}", said());
        assert_eq!(text_in(&path), "Agenda");

        // The window closes first. The name is chosen in a panel that
        // hasn't yet taken the window's request to close.
        let (path, window, panel) = with_panel("Window first.txt");
        asked(&panel);
        let go = paused(&panel);
        panel.messenger().send(file_panel::PanelMsg::Replace(true));
        window.close();
        ended(&window, "a document closed with its panel stopped");
        let _ = go.send(());
        ended(&panel, "a panel that chose a name after its document closed");
        hub(|_| {});
        assert_eq!(refused("Window first.txt"), 1, "{:?}", said());
        assert_eq!(text_in(&path), "Agenda");

        // The name is chosen first. The window's close is ahead of it in
        // the window's queue.
        let (path, window, panel) = with_panel("Name first.txt");
        let go = paused(&window);
        window.close();
        choose(&panel);
        ended(&panel, "a panel that chose a name");
        let _ = go.send(());
        ended(&window, "a document closed ahead of a chosen name");
        hub(|_| {});
        assert_eq!(refused("Name first.txt"), 1, "{:?}", said());
        assert_eq!(text_in(&path), "Agenda");
        close_what_is_left();
        drop(more_documents);
        app_ended.recv_timeout(HANG_GUARD).expect("StyledEdit did not exit after the panel refusals");
    }

    /// StyledEdit keeps no window of its own: it ends when its last
    /// window closes. A name refused in Save As as the last document
    /// closes is said in an alert of the app's, which keeps StyledEdit
    /// running until it is answered. Said in an alert of the document's,
    /// it closed with the document and nobody read it.
    ///
    /// (A program of the test's own: `own_program`.)
    #[test]
    fn a_refused_name_is_still_said_when_the_last_document_has_closed() {
        if !own_program("a_refused_name_is_still_said_when_the_last_document_has_closed") {
            return;
        }
        let program_ended = olo_kit::lint::program_that_ends(|_| {});
        let scratch = tempfile::tempdir().unwrap();
        let (path, copy) = (scratch.path().join("Last.txt"), scratch.path().join("Copy.txt"));
        std::fs::write(&path, "Agenda").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        let release = hold_next(&window);
        let name = copy.clone();
        on(&window, move |d, cx| {
            typed(d, " one");
            d.command("save", cx);
            d.chosen(Purpose::SaveAs(After::Nothing), Some(name), cx);
            d.leave(After::Close, cx);
        });
        released(&window, release, "the last document's save");
        ended(&window, "the last document closing");
        assert_eq!(said_times(&super::not_saved_while_busy_said("Copy.txt")), 1, "the refusal went with the last document: {:?}", said());
        assert!(!olo_kit::is_quitting() && olo_kit::window_count() == 1, "StyledEdit is ending with the refusal unread");
        assert!(!copy.exists());
        assert_eq!(text_in(&path), "Agenda one");

        // Quit closes the alert, and StyledEdit ends.
        olo_kit::close_all_and_quit();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit ran on with no window open");
    }

    /// A file chosen in Import as the last document closes still opens
    /// as a document, and one that can't be read is still said. The file
    /// is read on a worker, and StyledEdit ends with its last window: it
    /// ended before the worker answered, so nothing opened and nothing
    /// was said. StyledEdit expects the window from the moment it starts
    /// the read (`Hub::import`).
    #[test]
    fn a_file_imported_as_the_last_document_closes_opens_or_is_said_not_to() {
        if !own_program("a_file_imported_as_the_last_document_closes_opens_or_is_said_not_to") {
            return;
        }
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (last, notes, missing) = (dir.join("Last.txt"), dir.join("Notes.md"), dir.join("Missing.md"));
        std::fs::write(&last, "Agenda").unwrap();
        std::fs::write(&notes, "Minutes").unwrap();

        // Notes.md is chosen in Import as Last.txt, the only document,
        // closes. The read is held, and StyledEdit runs on for it.
        let window = opened(&last);
        let (release, answered) = hold_import();
        chosen_as_it_closed(&window, Purpose::Import, &notes);
        assert_eq!(files(&documents()), [], "the closed document is still listed");
        assert!(!olo_kit::is_quitting() && olo_kit::window_count() == 1, "StyledEdit is ending with a file being imported");
        imported(release, answered);
        let documents_now = documents();
        assert_eq!(files(&documents_now), [None], "the file imported as the last document closed opened no document");
        let document = documents_now[0].1.clone();
        assert_eq!(on(&document, |d, _| d.doc.text().to_owned()), "Minutes");
        assert_eq!(olo_kit::window_count(), 1, "the document counts once: the window StyledEdit expected is given back");

        // The same with a file that can't be read: the alert says so,
        // and StyledEdit runs on for it. (Last.txt is opened again for
        // its panel, which lists the folder of the document it belongs
        // to, and the imported document closes first.)
        let window = opened(&last);
        document.close();
        ended(&document, "the imported document closing");
        let (release, answered) = hold_import();
        chosen_as_it_closed(&window, Purpose::Import, &missing);
        assert_eq!(files(&documents()), [], "the closed documents are still listed");
        imported(release, answered);
        let not_imported = olo_kit::tr!("“{}” couldn’t be imported.", "Missing.md");
        assert_import_error(&not_imported, tr("The file is no longer in that folder."));
        assert!(!olo_kit::is_quitting() && olo_kit::window_count() == 1, "StyledEdit is ending with the alert unread");

        // Quit closes the alert, and StyledEdit ends.
        olo_kit::close_all_and_quit();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit ran on with no window open");
    }

    /// A file chosen in Open as its own document closes is shown again,
    /// in a new window. The app heard of the choice before it heard that
    /// the document had closed: it found the file open, brought the
    /// closing window forward, and no window showed the file. Chosen as
    /// another document closes, a file that is open keeps its window and
    /// gets no second one.
    #[test]
    fn a_file_chosen_in_open_as_its_document_closes_is_shown_again() {
        if !own_program("a_file_chosen_in_open_as_its_document_closes_is_shown_again") {
            return;
        }
        let program_ended = styled_edit();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (agenda, budget) = (dir.join("Agenda.txt"), dir.join("Budget.txt"));
        std::fs::write(&agenda, "Agenda").unwrap();
        std::fs::write(&budget, "Budget").unwrap();

        // Agenda.txt is chosen in its own document's Open panel as that
        // document, the only one, closes.
        let first = opened(&agenda);
        chosen_as_it_closed(&first, Purpose::Open, &agenda);
        let documents_now = documents();
        assert_eq!(files(&documents_now), [Some(agenda.clone())], "no window shows the file chosen as its document closed");
        let again = documents_now[0].1.clone();
        settled(&again, "opened again");
        assert_eq!(on(&again, |d, _| d.doc.text().to_owned()), "Agenda");
        assert_eq!(olo_kit::window_count(), 1);

        // Agenda.txt is chosen in Budget.txt's Open panel as Budget.txt
        // closes: the window that shows Agenda.txt is the one there is.
        let other = opened(&budget);
        chosen_as_it_closed(&other, Purpose::Open, &agenda);
        let documents_now = documents();
        assert_eq!(files(&documents_now), [Some(agenda.clone())], "a file that was open was opened a second time, or lost its window");
        assert!(documents_now[0].1.id() == again.id() && !closed(&again), "the file's window was replaced");
        assert_eq!(olo_kit::window_count(), 1);

        // StyledEdit still ends with its last document.
        again.close();
        program_ended.recv_timeout(HANG_GUARD).expect("StyledEdit ran on with no window open");
    }

    /// A file whose stored styles can't be read shows as plain text that
    /// can't be changed, and says why, by whichever road it comes in:
    /// opened, read again after another program wrote it, and in a
    /// window restored by an upgrade (with unsaved changes too, which
    /// isn't read from its file). Changed and saved, the document would
    /// replace what is left of the styles with none.
    #[test]
    fn a_file_whose_styles_cant_be_read_is_read_only_by_every_road_it_comes_in() {
        let Some(_lint) = panel_lint() else { return };
        // (Where the disk keeps attributes: the account's own folder.)
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();

        // Opened.
        let path = damaged(dir, "Opened.txt");
        let window = open(Some(&path));
        settled(&window, "opened");
        assert_kept_as_read(&window, "opened");
        assert!(says(&alert_about("Opened.txt")), "{:?}", said());
        // Save writes nothing to it: it asks where instead.
        assert!(!on(&window, |d, cx| {
            d.command("save", cx);
            d.saving()
        }));
        // Saved under its own name all the same, it is an old document:
        // its original is kept beside it, the stored styles as they were.
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        let damaged_styles = doc::testing::stored_styles(&path);
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of("Opened.txt")));
        // (Return: Replace.)
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&path), "Agenda");
        let original = dir.join(second_of("Opened.txt"));
        assert!(damaged_styles.is_some() && doc::testing::stored_styles(&original) == damaged_styles, "the original wasn’t kept with its styles as they were");
        window.close();

        // Read whole, then another program tears its stored styles and
        // nothing else: the file's text, length and time of writing are
        // as they were. Then the same program mends them.
        let path = styled(dir, "Rewritten.txt");
        let window = open(Some(&path));
        settled(&window, "read whole");
        assert!(!says(tr("Styles unreadable")), "a file read whole is said to be unreadable: {:?}", said());
        // (Header & Footer is opened while the document can be changed.)
        on(&window, |d, cx| d.open_margins(cx));
        doc::testing::damage_styles(&path);
        window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
        settled(&window, "its styles torn by another program");
        // What was begun before finishes now: the picture chosen in
        // Insert Picture arrives, and OK is pressed in Header & Footer.
        // Neither changes a document that can't be changed any more.
        let document = on(&window, |d, _| d.documents);
        window.messenger().send(DocMsg::Picture(document, dir.join("Photo.png"), Some((64, 48).into()), None, None));
        on(&window, |d, cx| {
            let margins = d.margins.expect("Header & Footer is open");
            margins.update(cx, |m, cx| m.done(true, cx));
        });
        assert_kept_as_read(&window, "its styles torn by another program");
        assert!(on(&window, |d, _| !d.doc.edited()), "a header and footer were set on a document that can’t be changed");
        assert!(says(&alert_about("Rewritten.txt")), "{:?}", said());
        // (The same bit turned back: the styles are whole again.)
        doc::testing::damage_styles(&path);
        window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
        settled(&window, "its styles mended by another program");
        assert!(!says(&read_only_said()), "its styles mended, the document still can’t be changed: {:?}", said());
        assert!(on(&window, |d, _| d.doc.runs().iter().any(|run| run.style.bold)), "its styles mended, the document doesn’t show them");
        assert!(can_be_changed(&window), "its styles mended, the document still can’t be changed");
        window.close();

        // Restored, as a build from before this one saved its windows:
        // one with nothing unsaved, one with unsaved changes.
        let (clean, edited) = (damaged(dir, "Clean.txt"), damaged(dir, "Edited.txt"));
        let hub = restored(serde_json::json!([saved_window(&clean, false, false), unsaved_over(&edited, false)]));
        for (open, road) in hub.docs.iter().zip(["restored", "restored with unsaved changes"]) {
            settled(&open.window, road);
            assert_kept_as_read(&open.window, road);
        }
        assert!(says(&alert_about("Clean.txt")) && says(&alert_about("Edited.txt")), "{:?}", said());
        // The unsaved changes are still there to be saved somewhere else.
        assert!(on(&hub.docs[1].window, |d, _| d.doc.edited()));
        for open in &hub.docs {
            open.window.close();
        }

        // Restored with unsaved changes over a file that can't be opened
        // to look at its styles (it may be written, not read), which the
        // window knew to be unreadable. Not having looked is no proof
        // that they can be read now: the window stays as it was, and
        // its Save writes nothing to the file. (An account that may
        // open any file, as root may, gets an answer instead.)
        let locked = damaged(dir, "Locked.txt");
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o200)).unwrap();
        if std::fs::File::open(&locked).is_err() {
            let hub = restored(serde_json::json!([unsaved_over(&locked, true)]));
            let window = &hub.docs[0].window;
            settled(window, "restored over a file that can’t be looked at");
            assert_kept_as_read(window, "restored over a file that can’t be looked at");
            assert!(!says(&alert_about("Locked.txt")), "what the window said before the upgrade is said again: {:?}", said());
            assert!(!on(window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            window.close();
            // The same of one whose styles the window knew nothing
            // against: it can't be changed, and nothing is said of
            // styles nobody looked at.
            let hub = restored(serde_json::json!([unsaved_over(&locked, false)]));
            let window = &hub.docs[0].window;
            settled(window, "restored over a file that was never looked at");
            assert!(!can_be_changed(window), "a file that couldn’t be looked at can be changed and saved in place");
            assert!(says(&read_only_said()) && !says(tr("Styles unreadable")), "{:?}", said());
            window.close();
        }

        // Restored with unsaved changes over a path that has become a
        // pipe nobody writes to: looking at its styles ends (opening
        // such a pipe to read waits for a writer), and the window is as
        // it was, its Save not held back for good.
        let pipe = dir.join("Pipe.txt");
        let name = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(pipe.as_os_str())).unwrap();
        // SAFETY: `name` is a NUL-terminated path that lives past the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
        let hub = restored(serde_json::json!([unsaved_over(&pipe, false)]));
        let window = &hub.docs[0].window;
        settled(window, "restored over a pipe");
        assert!(on(window, |d, _| d.doc.edited() && !d.styles_unreadable));
        assert!(can_be_changed(window), "a window over a pipe can’t be changed");
        window.close();

        // Restored with unsaved changes, its file not looked at yet (the
        // answer is held here, and given by the test): Save writes
        // nothing to the file, and asks where. Checking its styles
        // can't establish which version the old window read.
        let unlooked = dir.join("Unlooked.txt");
        std::fs::write(&unlooked, "Agenda").unwrap();
        let stored = std::fs::read(&unlooked).unwrap();
        let hub = restored(serde_json::json!([unsaved_over(&unlooked, false)]));
        let window = &hub.docs[0].window;
        settled(window, "restored over a whole file");
        on(window, |d, cx| {
            let change = d.doc.replace(0..0, "New ", 0..0);
            d.changed(change, 4..4);
            d.checking_styles = true;
            d.command("save", cx);
        });
        assert!(on(window, |d, _| !d.saving() && d.doc.edited()), "Save wrote a file whose styles hadn’t been looked at");
        assert_eq!(std::fs::read(&unlooked).unwrap(), stored);
        let path = unlooked.clone();
        // The answer comes while the Save panel is open. The next Save
        // still needs permission to replace the file.
        on(window, move |d, cx| d.styles_looked_at(path.clone(), stamp(&path), doc::styles_seen(&path), cx));
        settled(window, "checked the file under the open panel");
        assert!(on(window, |d, _| !d.saving() && d.doc.edited()), "the answer about the file saved the document by itself");
        assert_eq!(std::fs::read(&unlooked).unwrap(), stored);
        let panel = save_panel(window);
        to_panel(window, &panel, file_panel::PanelMsg::Cancel);
        ended(&panel, "the Save panel put away");
        on(window, |d, cx| {
            d.command("save", cx);
        });
        shown(window, &olo_kit::tr!("StyledEdit can’t tell whether “{}” changed outside this window. Save it under another name, or replace it.", "Unlooked.txt"));
        assert_eq!(std::fs::read(&unlooked).unwrap(), stored);
        let panel = save_panel(window);
        to_panel(window, &panel, file_panel::PanelMsg::Save);
        shown(window, &replace_said("Unlooked.txt"));
        to_panel(window, &panel, file_panel::PanelMsg::Replace(true));
        settled(window, "confirmed the replacement after checking styles");
        assert_eq!(text_in(&unlooked), "New Agenda");
        window.close();

        // The answer about a restored window's styles, overtaken. The
        // worker found them whole (its answer is held here), another
        // program tore them, and then the answer came. Changes aren't
        // followed under unsaved work, so the window must not go by an
        // answer about a file that has changed since: it looks again,
        // Save asking where meanwhile, and ends read-only. Then the
        // other way: torn when looked at, mended when the answer came.
        let stale = styled(dir, "Stale.txt");
        let hub = restored(serde_json::json!([unsaved_over(&stale, false)]));
        let window = &hub.docs[0].window;
        settled(window, "restored over a whole file");
        let (path, looked_at) = (stale.clone(), stamp(&stale));
        doc::testing::damage_styles(&stale);
        window.messenger().send(DocMsg::OnDisk(vec![stale.clone()]));
        let asked_where = on(window, move |d, cx| {
            d.checking_styles = true;
            d.styles_looked_at(path, looked_at, Ok(doc::Seen { unreadable: false, ..doc::Seen::default() }), cx);
            d.command("save", cx);
            !d.saving()
        });
        assert!(asked_where, "an answer older than the file let Save write over styles nobody had looked at");
        settled(window, "its styles torn before the answer came");
        assert_kept_as_read(window, "its styles torn before the answer came");
        assert!(says(&alert_about("Stale.txt")) && on(window, |d, _| d.doc.edited()), "{:?}", said());
        let (path, looked_at) = (stale.clone(), stamp(&stale));
        doc::testing::damage_styles(&stale);
        on(window, move |d, cx| {
            d.checking_styles = true;
            d.styles_looked_at(path, looked_at, Ok(doc::Seen { unreadable: true, ..doc::Seen::default() }), cx);
        });
        settled(window, "its styles mended before the answer came");
        // (The Save panel the first Save opened, put away.)
        let panel = save_panel(window);
        to_panel(window, &panel, file_panel::PanelMsg::Cancel);
        ended(&panel, "the Save panel put away");
        // (An old document: its Save keeps the original, through the
        // panel, as any old document's does.)
        on(window, |d, cx| {
            d.command("save", cx);
        });
        settled(window, "saved to its file once its styles were whole");
        assert_eq!(
            on(window, |d, _| (d.read_only, d.legacy, d.saving.as_ref().map(|s| s.why))),
            (false, Some(true), Some(super::Why::Plain)),
            "mended before the answer came, the window still can’t save to its file"
        );
        window.close();

        // A file appears after a read found nothing. On a first read
        // the file appears before the reader answers. On Revert it
        // appears after the final check but before the window hears
        // back. Both windows must show the file with the torn styles.
        for unsaved in [false, true] {
            let road = if unsaved { "a file put there during a Revert’s read" } else { "a file put there during a first read" };
            let appeared = dir.join(if unsaved { "Reverted.txt" } else { "Appeared.txt" });
            let window = open(Some(&appeared));
            settled(&window, "opened where nothing is");
            on(&window, move |d, _| {
                if unsaved {
                    let change = d.doc.replace(0..0, "Draft", 0..0);
                    d.changed(change, 5..5);
                }
                // (The read under way, its answer held here.)
                d.work = Work::Reading(d.path.clone().unwrap());
            });
            let missing = || window.messenger().send(DocMsg::Loaded(appeared.clone(), Stamp::Missing, Err(std::io::ErrorKind::NotFound.into())));
            let checking = unsaved.then(|| {
                let (release, taken) = (hold_next(&window), stamp_taken(&window));
                missing();
                taken.recv_timeout(HANG_GUARD).expect("waiting for the missing file check");
                release
            });
            damaged(dir, appeared.file_name().unwrap().to_str().unwrap());
            let stored = std::fs::read(&appeared).unwrap();
            window.messenger().send(DocMsg::OnDisk(vec![appeared.clone()]));
            if let Some(release) = checking {
                assert!(!can_be_changed(&window), "Revert let the window change while it checked the file");
                released(&window, release, road);
            } else {
                missing();
                settled(&window, road);
            }
            assert_kept_as_read(&window, road);
            assert!(says(&alert_about(&super::file_name(&appeared))), "{road}: {:?}", said());
            assert!(!on(&window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            assert_eq!(std::fs::read(&appeared).unwrap(), stored, "{road}");
            window.close();
        }

        // A read that was overtaken: another program tore the styles
        // after the worker read the file and before the window took
        // its answer. The window must not pair what was read before
        // with the file as it is after. Then the same the other way,
        // the styles mended after a read of the torn file.
        let overtaken = styled(dir, "Overtaken.txt");
        let window = open(Some(&overtaken));
        settled(&window, "read whole");
        let (read_at, read) = (stamp(&overtaken), doc::load(&overtaken).map(Box::new));
        doc::testing::damage_styles(&overtaken);
        reading(&window);
        window.messenger().send(DocMsg::Loaded(overtaken.clone(), read_at, read));
        settled(&window, "torn after it was read");
        assert_kept_as_read(&window, "torn after it was read");
        assert!(says(&alert_about("Overtaken.txt")), "{:?}", said());
        let (read_at, read) = (stamp(&overtaken), doc::load(&overtaken).map(Box::new));
        doc::testing::damage_styles(&overtaken);
        reading(&window);
        window.messenger().send(DocMsg::Loaded(overtaken.clone(), read_at, read));
        settled(&window, "mended after it was read");
        assert!(on(&window, |d, _| d.doc.runs().iter().any(|run| run.style.bold)), "mended after it was read, the document doesn’t show its styles");
        assert!(can_be_changed(&window), "mended after it was read, the document still can’t be changed");
        window.close();

        // Restored with nothing unsaved, known to be unreadable, while
        // a folder on the way to it can't be searched: the file is
        // there and couldn't be opened, which is not a new document.
        // With the folder open again, nothing typed and no Save can
        // replace the file. (Skipped for an account that may search
        // any folder, as root may.)
        let shut = dir.join("Shut");
        std::fs::create_dir(&shut).unwrap();
        let inside = damaged(&shut, "Inside.txt");
        let stored = std::fs::read(&inside).unwrap();
        searchable(&shut, false);
        if std::fs::metadata(&inside).is_err() {
            let hub = restored(serde_json::json!([saved_window(&inside, false, true)]));
            let window = &hub.docs[0].window;
            settled(window, "restored where its folder can’t be searched");
            searchable(&shut, true);
            assert!(!can_be_changed(window), "a file that couldn’t be opened became a new document that can be changed");
            assert!(!on(window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            assert_eq!(std::fs::read(&inside).unwrap(), stored);
            window.close();

            // An answer that nothing was there, which can't be checked
            // when it comes: a file was put at the path and the folder
            // shut. Not being able to look is not the file being
            // missing, so this is no new document either.
            for (name, with_draft) in [("Late.txt", false), ("Draft.txt", true)] {
                let late = shut.join(name);
                let window = open(Some(&late));
                settled(&window, "opened where nothing is");
                if with_draft {
                    on(&window, |d, _| typed(d, "Minutes"));
                }
                reading(&window);
                damaged(&shut, name);
                searchable(&shut, false);
                window.messenger().send(DocMsg::Loaded(late.clone(), Stamp::Missing, Err(std::io::ErrorKind::NotFound.into())));
                settled(&window, "nothing there, then a folder that can’t be searched");
                searchable(&shut, true);
                if with_draft {
                    assert_eq!(answer(&window, |d| (d.doc.text().to_owned(), d.doc.edited())), Some(("Minutes".into(), true)));
                } else {
                    assert!(!can_be_changed(&window), "an unchecked reply left a blank document open for editing");
                }
                window.close();
            }

            // The same of a restored window's styles: the worker found
            // no file, one with torn styles was put there and the
            // folder shut before its answer came. Open again, the
            // window can't write that file.
            let hidden = shut.join("Hidden.txt");
            let hub = restored(serde_json::json!([unsaved_over(&hidden, false)]));
            let window = &hub.docs[0].window;
            settled(window, "restored where nothing is");
            damaged(&shut, "Hidden.txt");
            let stored = std::fs::read(&hidden).unwrap();
            searchable(&shut, false);
            let path = hidden.clone();
            on(window, move |d, cx| {
                d.checking_styles = true;
                d.styles_looked_at(path, Stamp::Missing, Ok(doc::Seen { unreadable: false, ..doc::Seen::default() }), cx);
            });
            settled(window, "checked the restored file in an inaccessible folder");
            searchable(&shut, true);
            assert!(!can_be_changed(window), "an answer about styles that couldn’t be checked left the file writable");
            assert!(!on(window, |d, cx| {
                d.command("save", cx);
                d.saving()
            }));
            assert_eq!(std::fs::read(&hidden).unwrap(), stored);
            window.close();
        }
        searchable(&shut, true);
    }

    /// What the menus show greyed does nothing by any other road. An
    /// agent gives a command by name, with no menu to stop it: Save
    /// while the file is still being read would write an empty document
    /// over it, and a spelling command about a word that is no longer
    /// the text at its place would change other text, or cut a letter
    /// in half and take the app down. (A document that can't be changed
    /// is covered where the roads are: `can_be_changed`.)
    #[test]
    fn a_command_the_menus_show_greyed_does_nothing_when_an_agent_gives_it() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();

        // Save, given in the same turn that starts the read.
        let loading = damaged(dir, "Loading.txt");
        let stored = std::fs::read(&loading).unwrap();
        let (tx, taken) = mpsc::channel();
        let path = loading.clone();
        let window = olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| {
            let mut d = DocView::new(1, shared(), Some(path.clone()), 1, cx);
            d.load(path, cx);
            let _ = tx.send(d.command("save", cx));
            d
        });
        settled(&window, "saved while it was read");
        assert_eq!(std::fs::read(&loading).unwrap(), stored, "a Save while the file was being read wrote over it");
        assert_eq!(taken.recv_timeout(HANG_GUARD).ok(), Some(false), "the Save was refused, and the agent heard it was taken");
        window.close();

        // The misspelled word last right-clicked, “teh” at the start,
        // as the right-click leaves it. Then the text changes under it.
        let misspelled = || Some(Misspelled { at: 0..3, word: "teh".into(), guesses: vec!["the".into()] });
        let spelling = dir.join("Spelling.txt");
        std::fs::write(&spelling, "teh cat").unwrap();
        let window = open(Some(&spelling));
        settled(&window, "opened");
        // By an edit: a letter typed before it.
        let after_edit = on(&window, move |d, cx| {
            d.spell = misspelled();
            let change = d.doc.replace(0..0, "x", 0..0);
            d.changed(change, 1..1);
            let taken = [d.command("spell:0", cx), d.command("spell:learn", cx)];
            (taken, d.doc.text().to_owned())
        });
        assert_eq!(after_edit, ([false, false], "xteh cat".to_owned()), "a guess for a word that has moved went into the text");
        window.close();
        // By a reload: another program writes “abé” over the file, and
        // the word's end is now inside its last letter.
        let window = open(Some(&spelling));
        settled(&window, "opened again");
        on(&window, move |d, _| d.spell = misspelled());
        std::fs::write(&spelling, "abé").unwrap();
        window.messenger().send(DocMsg::OnDisk(vec![spelling.clone()]));
        settled(&window, "written by another program");
        let (tx, rx) = mpsc::channel();
        window.update(move |d, cx| {
            let _ = tx.send((d.command("spell:learn", cx), d.command("spell:0", cx), d.doc.text().to_owned()));
        });
        assert_eq!(rx.recv_timeout(HANG_GUARD).ok(), Some((false, false, "abé".to_owned())), "a spelling command about a word that is gone ran, or took the window down");
        window.close();
    }

    /// Put a complete sequence on the display queue before the looper
    /// takes the first key. The compositor still sees the original window.
    fn burst(cx: &olo_kit::WindowCx, keys: &[&str]) {
        for key in keys {
            cx.headless_key(key).recv_timeout(HANG_GUARD).unwrap();
        }
    }

    #[test]
    fn find_and_replace_keep_queued_keys_in_order() {
        let _lint = olo_kit::lint::Lint::new();
        // The lint app has no StyledEdit shortcut profile. Its Replace
        // fallback is the menu's Ctrl+R.
        const CASES: &[(&[&str], &str)] = &[
            (&["ctrl-f", "p->p", "e->e", "t->t", "a->a", "l->l", "enter", "z->z"], "start z finish"),
            (&["ctrl-r", "p->p", "e->e", "t->t", "a->a", "l->l", "tab", "r->r", "o->o", "s->s", "e->e", "enter"], "start rose finish"),
        ];
        for &(keys, expected) in CASES {
            let window = open(None);
            on(&window, |d, _| {
                typed(d, "start petal finish");
                d.select_bytes(0..0);
            });
            olo_kit::lint::drawn(&window, move |cx| burst(cx, keys));
            let result = on(&window, |d, cx| (d.doc.text().to_owned(), d.finds.iter().flatten().any(|w| w.is_open(cx))));
            window.close();
            assert_eq!(result, (expected.to_owned(), false), "{keys:?}");
        }
    }

    #[test]
    fn escape_from_find_returns_queued_letters_to_the_document() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        on(&window, |d, _| {
            typed(d, "start petal finish");
            d.select_bytes(0..0);
            d.shared.common().search.find = "start".into();
        });
        olo_kit::lint::drawn(&window, |cx| burst(cx, &["ctrl-f", "p->p", "e->e", "t->t", "a->a", "l->l"]));
        let panel = on(&window, |d, cx| {
            assert_eq!(d.doc.text(), "start petal finish");
            d.finds[0].unwrap().handle(cx)
        });
        olo_kit::lint::drawn(&panel, |cx| {
            let tree = olo_kit::agent::tree(cx);
            assert!(tree.nodes.iter().any(|n| n.role == "TextInput" && n.value.as_deref() == Some("petal")));
            burst(cx, &["escape", "r->r", "o->o", "w->w"]);
        });
        let result = on(&window, |d, cx| (d.doc.text().to_owned(), d.finds[0].unwrap().is_open(cx)));
        window.close();
        assert_eq!(result, ("rowstart petal finish".into(), false));
    }

    #[test]
    fn the_german_replace_window_replaces_every_occurrence() {
        use olo_kit::{lint, point, px};
        if !own_program("the_german_replace_window_replaces_every_occurrence") {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("de");
        let window = open(None);
        let panel = on(&window, |d, cx| {
            typed(d, "red blue red");
            d.select_bytes(0..0);
            d.shared.common().search.find = "red".into();
            d.shared.common().search.replace = "green".into();
            d.open_find(true, cx);
            d.finds[1].unwrap().handle(cx)
        });
        for (language, title, find, replace) in [("en", "Replace", "Find", "Replace with"), ("de", "Ersetzen", "Suchen", "Ersetzen durch")] {
            panel.update(move |_, cx| {
                olo_kit::words::set(language);
                cx.refresh();
            });
            let (caption, fields, lines) = lint::drawn(&panel, |cx| {
                let fields = olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| n.role == "TextInput").collect::<Vec<_>>();
                (cx.window_title().to_string(), fields, olo_kit::review::drawn_lines(cx))
            });
            for label in [find, replace] {
                let painted = format!("{label}:");
                assert!(lines.iter().any(|(s, _, _)| s == &painted), "Missing {painted} in {lines:?}");
            }
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].x, fields[1].x);
            assert_eq!((caption.as_str(), fields[0].name.as_deref(), fields[1].name.as_deref()), (title, Some(find), Some(replace)));
        }
        for (role, label) in [("CheckBox", "Alle Vorkommen ersetzen"), ("Button", "Alle ersetzen")] {
            let click = lint::drawn(&panel, move |cx| {
                olo_kit::agent::tree(cx)
                    .nodes
                    .into_iter()
                    .find(|n| n.role == role && n.name.as_deref() == Some(label))
                    .map(|n| cx.headless_click(point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0))))
            });
            click.unwrap_or_else(|| panic!("Missing {label}")).recv_timeout(HANG_GUARD).unwrap();
        }
        let text = on(&window, |d, _| d.doc.text().to_owned());
        window.close();
        assert_eq!(text, "green blue green");
    }

    /// Type into Replace and press Return before its button redraws.
    /// Return the document and, if still open, the dialog's Find text.
    fn quick_replace(query: &'static str, keys: &'static [&'static str]) -> (String, Option<String>) {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        let panel = on(&window, move |d, cx| {
            typed(d, "petal petal");
            d.select_bytes(0..0);
            d.shared.common().search.find = query.into();
            d.shared.common().search.replace = "rose".into();
            d.open_find(true, cx);
            d.finds[1].unwrap().handle(cx)
        });
        olo_kit::lint::drawn(&panel, move |cx| {
            for key in keys {
                cx.headless_key(key).recv_timeout(HANG_GUARD).unwrap();
            }
            // A queued release keeps the looper from drawing between keys.
            cx.headless_button(Default::default(), olo_kit::MouseButton::Right, false).recv_timeout(HANG_GUARD).unwrap();
        });
        let result = on(&window, |d, cx| {
            let find = d.finds[1].and_then(|dialog| dialog.update(cx, |v, cx| v.find.read(cx).text().to_owned()));
            (d.doc.text().to_owned(), find)
        });
        window.close();
        result
    }

    #[test]
    fn replace_return_after_clearing_find_keeps_the_dialog_open() {
        assert_eq!(quick_replace("petal", &["ctrl-a", "backspace", "enter"]), ("petal petal".into(), Some(String::new())));
    }

    #[test]
    fn replace_return_after_typing_a_query_replaces_one_match() {
        assert_eq!(quick_replace("", &["p->p", "e->e", "t->t", "a->a", "l->l", "enter"]), ("rose petal".into(), None));
        assert_eq!(quick_replace("", &["p->p", "e->e", "t->t", "a->a", "l->l", "tab", "ctrl-a", "b->b", "enter"]), ("b petal".into(), None));
    }

    /// Find and Replace share the last search for the menus. The two
    /// windows can submit before the document receives either request.
    #[test]
    fn queued_find_and_replace_use_the_words_in_each_window() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        on(&window, |d, cx| {
            typed(d, "red blue red");
            d.select_bytes(0..0);
            d.open_find(true, cx);
            d.open_find(false, cx);
        });
        on(&window, |d, cx| {
            for (dialog, query) in [(1, "blue"), (0, "red")] {
                d.finds[dialog]
                    .unwrap()
                    .update(cx, |v, cx| {
                        v.find.update(cx, |f, cx| f.set_text(query, cx));
                        if v.replace {
                            v.with.update(cx, |f, cx| f.set_text("sea", cx));
                        }
                        v.done(true, cx);
                    })
                    .unwrap();
            }
        });
        let (text, found) = on(&window, |d, _| (d.doc.text().to_owned(), d.bytes()));
        window.close();
        assert_eq!(text, "red sea red");
        assert_eq!(found, 8..11);
    }

    #[test]
    fn stylededit_remembers_only_the_three_search_switches_after_quit() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("styled-find-");
        let file = dir.path().join("styled-edit-find.json");
        let start = || {
            let app = shared();
            app.common().search = super::Search::opening(file.clone());
            let window = olo_kit::open_window(WindowOptions::new("Document", 560.0, 440.0), move |cx| DocView::new(1, app, None, 1, cx));
            on(&window, |d, cx| d.open_find(true, cx));
            window
        };
        let search = |window: &WindowHandle<DocView>| {
            on(window, |d, cx| {
                d.finds[1]
                    .unwrap()
                    .update(cx, |v, cx| {
                        v.find.update(cx, |f, cx| f.set_text("private query", cx));
                        v.with.update(cx, |f, cx| f.set_text("private replacement", cx));
                        v.s.case = true;
                        v.s.wrap = false;
                        v.s.backwards = true;
                        v.s.all = true;
                        v.done(true, cx);
                    })
                    .unwrap();
            });
            window.close();
            olo_kit::store::flush();
        };
        search(&start());
        let again = start();
        let choices =
            on(&again, |d, cx| d.finds[1].unwrap().update(cx, |v, cx| (v.s.case, v.s.wrap, v.s.backwards, v.s.all, v.find.read(cx).text().is_empty(), v.with.read(cx).text().is_empty())).unwrap());
        assert_eq!(choices, (true, false, true, false, true, true));
        again.close();
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(!saved.contains("private"));

        let newer = r#"{"case":false,"wrap":true,"backwards":false,"newer":42}"#;
        std::fs::write(&file, newer).unwrap();
        search(&start());
        assert_eq!(std::fs::read_to_string(file).unwrap(), newer);
    }

    #[test]
    fn the_spelling_menu_names_the_fallback_dictionary() {
        if olo_xdg::reference::privileged() {
            return;
        }
        let home = crate::test_dir::new("styled-spell-");
        let ran = olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            let dict = home.path().join("hunspell");
            std::fs::create_dir(&dict).unwrap();
            std::fs::write(dict.join("en_US.aff"), "SET UTF-8\n").unwrap();
            std::fs::write(dict.join("en_US.dic"), "1\ncolouring\n").unwrap();
            child
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path())
                .env("XDG_DATA_HOME", home.path())
                .env("XDG_DATA_DIRS", home.path())
                .env("LC_ALL", "zz_ZZ.UTF-8")
                .env("OLO_LANGUAGE", "de");
        });
        if ran.is_some() {
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        on(&window, |d, cx| {
            d.shared.common().spelling = true;
            olo_kit::spell::checker(&cx.invalidator());
        });
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while olo_kit::spell::loaded().is_none() {
            assert!(std::time::Instant::now() < until, "the test dictionary did not load");
            std::thread::sleep(Duration::from_millis(10));
        }
        let language = on(&window, |d, _| {
            let menus = super::doc_menus(&d.shared.common(), d, super::style::c(super::theme::palette().document_text));
            menus.iter().find_map(|m| m.find_action("spelling")).unwrap().detail.as_ref().map(|value| value.prefix.to_string())
        });
        assert_eq!(language.as_deref(), Some(tr("English (US)")));
        window.close();
    }

    #[test]
    fn markdown_code_and_find_selection_have_distinct_shortcuts() {
        let _lint = olo_kit::lint::Lint::new();
        let window = open(None);
        let shortcuts = on(&window, |d, _| {
            d.reset(doc::Doc::new("Draft".to_owned(), None), 0..5);
            d.choose_language("markdown");
            let menus = super::doc_menus(&d.shared.common(), d, super::style::c(super::theme::palette().document_text));
            ["find-selection", "md:code"].map(|command| menus.iter().find_map(|m| m.find_action(command)).and_then(|a| a.shortcut).unwrap())
        });
        assert_ne!(shortcuts[0], shortcuts[1]);
        window.close();
    }

    #[test]
    fn menus_say_the_commands_they_always_did() {
        let kinds: Vec<String> = super::doc::Kind::ALL.iter().map(|(_, _, id)| format!("kind:{id}")).collect();
        assert_eq!(kinds, super::KIND_COMMANDS);
        let sizes: Vec<(String, String)> = super::doc::SIZES.iter().map(|s| (format!("{s}"), format!("size:{s}"))).collect();
        assert_eq!(sizes, super::SIZE_ITEMS.map(|(l, c)| (l.to_owned(), c.to_owned())));
        let colors: Vec<String> = (0..super::COLORS.len()).map(|k| format!("color:{k}")).collect();
        assert_eq!(colors, super::COLOR_COMMANDS);
        let headings: Vec<(String, String)> = (1..=6).map(|n| (format!("Heading {n}"), format!("md:heading-{n}"))).collect();
        assert_eq!(headings, super::MD_HEADINGS.map(|(l, c)| (l.to_owned(), c.to_owned())));
    }

    /// Replace replaces as the search it's given says, in the document
    /// it's given (two documents' Replace windows, each its own search),
    /// and says whether it replaced anything: the next match, every one,
    /// none where there's no match, nothing to find, or the document is
    /// read-only (left as it was).
    #[test]
    fn replace_says_whether_it_replaced() {
        use super::{Doc, Search, replace_in};
        let search = |find: &str, with: &str, all: bool| Search { find: find.into(), replace: with.into(), wrap: true, all, ..Search::default() };
        // Two documents, two searches: each its own.
        let (mut a, mut b) = (Doc::new("one cat, two cats".into(), None), Doc::new("red fox, red hen".into(), None));
        let (sa, sb) = (search("cat", "dog", false), search("red", "blue", true));
        let (_, selected) = replace_in(&mut a, &sa, 0..0, false).unwrap();
        assert_eq!((a.text(), selected), ("one dog, two cats", 4..7));
        replace_in(&mut b, &sb, 0..0, false).unwrap();
        assert_eq!(b.text(), "blue fox, blue hen");
        // The next one from what's selected (the selection if it's one).
        replace_in(&mut a, &sa, 4..7, false).unwrap();
        assert_eq!(a.text(), "one dog, two dogs");
        // None left: nothing replaced, said so.
        assert!(replace_in(&mut a, &sa, 0..0, false).is_none());
        assert!(replace_in(&mut a, &search("cat", "dog", true), 0..0, false).is_none());
        // Nothing to find, or read-only: nothing, the text as it was.
        assert!(replace_in(&mut a, &search("", "x", false), 0..0, false).is_none());
        assert!(replace_in(&mut b, &search("fox", "cat", true), 0..0, true).is_none());
        assert_eq!((a.text(), b.text()), ("one dog, two dogs", "blue fox, blue hen"));
        // All, case-sensitive: only those that match.
        let mut c = Doc::new("Ab ab AB ab".into(), None);
        let (_, at) = replace_in(&mut c, &Search { case: true, ..search("ab", "x", true) }, 3..5, false).unwrap();
        assert_eq!((c.text(), at), ("Ab x AB x", 3..3));
    }

    /// The question that keeps an old document's original carries the
    /// second name it shows, and its answer keeps the original there.
    /// Taken by another file after the question was asked, nothing is
    /// replaced, and the panel asks again with the next free name, where
    /// Replace keeps the original and leaves the other file alone.
    /// Before, the answer went by a name kept beside the panel, which a
    /// check whose answer was dropped could write.
    #[test]
    fn the_question_that_keeps_the_original_is_answered_for_the_name_it_shows() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let name = std::ffi::OsStr::new("Minutes.txt");
        let own = styled(dir, "Minutes.txt");
        let window = open(Some(&own));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let mut seconds = crate::entry::second_names(name);
        let (first, next) = (seconds.next().unwrap(), seconds.next().unwrap());
        let keeps = |second: &std::ffi::OsStr| olo_kit::tr!("The original file will be kept in this folder as “{}”.", second.to_string_lossy());
        shown(&window, &keeps(&first));
        std::fs::write(dir.join(&first), "Their copy").unwrap();
        // (Return: Replace.)
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &keeps(&next));
        assert_eq!(doc::load(&own).unwrap().text, "Agenda", "replaced with the original kept nowhere");
        let again = save_panel(&window);
        to_panel(&window, &again, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(std::fs::read(&own).unwrap(), b"Agenda for Monday");
        let original = doc::load(&dir.join(&next)).unwrap();
        assert!(original.text == "Agenda" && original.runs.is_some_and(|runs| runs[0].style.bold), "the original isn’t kept under the name the question showed");
        assert_eq!(text_in(&dir.join(&first)), "Their copy");
        window.close();
        // Taken as the save runs, and a colour given meanwhile: the panel
        // asks again once its note is in, naming the colours, and keeps
        // the original under the next name (finding 25). Before, the
        // question asked again was built from the note as it was.
        let notes = styled(dir, "Notes.md");
        let name = std::ffi::OsStr::new("Notes.md");
        let mut seconds = crate::entry::second_names(name);
        let (first, next) = (seconds.next().unwrap(), seconds.next().unwrap());
        let window = open(Some(&notes));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &keeps(&first));
        let release = hold_next(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        std::fs::write(dir.join(&first), "Their copy").unwrap();
        on(&window, |d, cx| {
            d.command("select-all", cx);
            d.command("color:2", cx);
        });
        released(&window, release, "the writer let go");
        let again = reopened(&window);
        let colours = on(&window, |d, _| d.keeps_now().and_then(|k| k.lost(crate::keeps::Saved::Markdown, false)).map(|l| l.said())).expect("Markdown keeps the colors");
        shown(&window, &colours);
        shown(&window, &keeps(&next));
        to_panel(&window, &again, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&notes), "**Agenda for Monday**\n");
        let original = doc::load(&dir.join(&next)).unwrap();
        assert!(original.text == "Agenda" && original.runs.is_some_and(|runs| runs[0].style.bold), "the original isn’t kept under the next name");
        assert_eq!(text_in(&dir.join(&first)), "Their copy");
        window.close();
        // A colour given while the check of the name is under way: that
        // check no longer answers, no question shows, and Save asks again
        // with the colours named (code review's finding 3 on FIX 3).
        let late = styled(dir, "Late.md");
        let window = open(Some(&late));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        let (release, checks) = gate_next(dir);
        panel.messenger().send(file_panel::PanelMsg::Save);
        assert_eq!(check_entered(&checks), late);
        on(&window, |d, cx| {
            d.command("select-all", cx);
            d.command("color:2", cx);
        });
        settled(&window, "the notes worked out");
        // (The panel comes to rest once the late answer is in.)
        let (tx, rest) = mpsc::channel();
        panel.update(move |v, _| {
            v.at_rest(Box::new(move || {
                let _ = tx.send(());
            }))
        });
        let _ = release.send(());
        rest.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the late answer");
        let colours = on(&window, |d, _| d.keeps_now().and_then(|k| k.lost(crate::keeps::Saved::Markdown, false)).map(|l| l.said())).expect("Markdown keeps the colors");
        shown(&window, &colours);
        let second = std::ffi::OsString::from(second_of("Late.md"));
        assert!(!says(&keeps(&second)), "the late answer’s question was shown: {:?}", said());
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &keeps(&second));
        to_panel(&window, &panel, file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        assert_eq!(text_in(&late), "Agenda");
        window.close();
    }

    /// A window restored from a build that kept nothing of its file,
    /// shown as Markdown with unsaved changes (“# Agenda”) over `path`.
    fn restored_from_an_older_build(path: &Path) -> (Hub, WindowHandle<DocView>) {
        let mut state = unsaved_over(path, false);
        state["mode"] = "markdown".into();
        state["edited"] = serde_json::json!(["# Agenda", [{ "len": 8, "style": Style::default() }]]);
        let hub = restored(serde_json::json!([state]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored");
        (hub, window)
    }

    /// An old file under a window that an older build kept showing its
    /// source with unsaved changes keeps its original (design ruling on
    /// point D). Restored, the window stays as it was, in Markdown; Save
    /// opens the panel saying nothing of why, and the file's own name
    /// asks with the question that keeps the original, which Replace
    /// keeps there, styles and all, under the window's text as it stands.
    /// The next Save writes in place. Before, the window wrote over the
    /// old file in place with nothing kept.
    #[test]
    fn an_old_file_under_a_window_restored_in_markdown_keeps_its_original() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let path = styled(scratch.path(), "Notes.txt");
        let (_hub, window) = restored_from_an_older_build(&path);
        assert_eq!(on(&window, |d, _| (d.mode.id(), d.legacy, d.doc.text().to_owned())), ("markdown".to_owned(), Some(true), "# Agenda".to_owned()));
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        assert_eq!(on(&window, |d, _| d.saving.as_ref().and_then(|s| s.said.clone())), None, "the panel says why it opened");
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let second = second_of("Notes.txt");
        shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second));
        assert_eq!(text_in(&path), "Agenda");
        // (Return: Replace.)
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&path), "# Agenda");
        let original = doc::load(&scratch.path().join(&second)).unwrap();
        assert!(original.text == "Agenda" && original.runs.is_some_and(|runs| runs[0].style.bold), "the original kept without its styles");
        assert_eq!(on(&window, |d, _| (d.mode.id(), d.legacy, d.doc.edited())), ("markdown".to_owned(), Some(false), false));
        on(&window, |d, cx| {
            typed(d, "\n\nMonday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved in place");
        assert!(on(&window, |d, _| d.saving.is_none() && !d.doc.edited()), "the next Save asked where");
        assert_eq!(text_in(&path), "# Agenda\n\nMonday");
        window.close();
    }

    /// The look at a restored window's file answers while its Save panel
    /// is open: the save the panel answers goes by what it found, and
    /// what was to follow the save (a Close) runs once. An old file's own
    /// name asks with the question that keeps the original; an ordinary
    /// file's is replaced as any file is; a file whose look failed isn't
    /// replaced, as nothing says what it holds (design ruling on point
    /// 1), and the document goes to a new name. Before, the panel of a
    /// window showing its source never asked to keep an original, the
    /// answer of the look came too late for it, and a failed look asked
    /// with a question whose Replace was then refused.
    #[test]
    fn a_look_at_the_file_that_answers_under_the_save_panel_decides_its_save() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        // The look answers once the panel is open (as one still under way
        // when Save was pressed): `seen` gives its answer.
        type Look = Box<dyn FnOnce(&Path) -> std::io::Result<doc::Seen> + Send>;
        let under_the_panel = |path: &Path, seen: Look| {
            let (hub, window) = restored_from_an_older_build(path);
            // (The panel opens at once: a window showing its source has
            // no notes to wait for.)
            let at = path.to_owned();
            on(&window, move |d, cx| {
                (d.legacy, d.identity, d.own_entry, d.checking_styles) = (None, None, None, true);
                d.save(None, After::Close, cx);
                assert!(d.saving.as_ref().is_some_and(|s| s.window.is_some()), "no Save panel open");
                d.styles_looked_at(at.clone(), stamp(&at), seen(&at), cx);
            });
            settled(&window, "the look answered");
            (hub, window)
        };
        let keeps = |name: &str| olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of(name));
        // Old: kept, under the window's text, and the window closes.
        let old = styled(dir, "Old.txt");
        let (_hub, window) = under_the_panel(&old, Box::new(doc::styles_seen));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &keeps("Old.txt"));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        ended(&window, "saved and closed");
        assert_eq!(text_in(&old), "# Agenda");
        assert_eq!(doc::load(&dir.join(second_of("Old.txt"))).unwrap().text, "Agenda");
        // Ordinary: asked about as any file, replaced, closed.
        let plain = dir.join("Plain.txt");
        std::fs::write(&plain, "Agenda").unwrap();
        let (_hub, window) = under_the_panel(&plain, Box::new(doc::styles_seen));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &replace_said("Plain.txt"));
        assert!(!says(&keeps("Plain.txt")), "{:?}", said());
        to_panel(&window, &panel, file_panel::PanelMsg::Replace(true));
        ended(&window, "saved and closed");
        assert_eq!(text_in(&plain), "# Agenda");
        assert!(!dir.join(second_of("Plain.txt")).exists(), "an ordinary file’s original was kept");
        // A look that fails: its own name keeps the original, nothing
        // written; a new name is written, and the window closes.
        let unknown = styled(dir, "Unknown.txt");
        let (_hub, window) = under_the_panel(&unknown, Box::new(|_| Err(std::io::ErrorKind::PermissionDenied.into())));
        assert!(!can_be_changed(&window), "a file that couldn’t be looked at can be changed");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &super::unread_said("Unknown.txt"));
        assert!(!says(&keeps("Unknown.txt")), "{:?}", said());
        assert_eq!(doc::load(&unknown).unwrap().text, "Agenda");
        assert!(!dir.join(second_of("Unknown.txt")).exists());
        let elsewhere = dir.join("Elsewhere.txt");
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(elsewhere.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        ended(&window, "saved elsewhere and closed");
        assert_eq!((text_in(&elsewhere), doc::load(&unknown).unwrap().text), ("# Agenda".into(), "Agenda".into()));
    }

    /// A window whose look at its own file failed never writes over that
    /// file, whatever it knew of it (code review's finding 2 on FIX 3).
    /// A plain file and a Rich Text file whose identity the window knows:
    /// Save As to the window's own name is refused with the reason, and
    /// another name saves. A question already up when the look fails, the
    /// ordinary one or the one that keeps the original: its Replace writes
    /// nothing, and the panel says why. Its file removed, the window saves
    /// to the free name and can be changed again. Before, only an old
    /// document's file was refused at the check, Replace wrote over the
    /// others, and the window stayed read-only over the file it made.
    #[test]
    fn a_failed_look_never_replaces_the_windows_own_file() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let rtf = |text: &str| olo_richtext::write_rtf(&super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left)).unwrap();
        // (The look a window kept unsaved by this build makes as it is
        // restored, failing under the open panel: the window knows its
        // file's entry and identity.)
        let fails = |window: &WindowHandle<DocView>| {
            on(window, |d, cx| {
                let at = d.path.clone().unwrap();
                d.checking_styles = true;
                d.styles_looked_at(at.clone(), stamp(&at), Err(std::io::ErrorKind::PermissionDenied.into()), cx);
            });
            settled(window, "the look failed");
        };
        let save_as = |window: &WindowHandle<DocView>, path: &Path| {
            on(window, |d, cx| {
                typed(d, " for Monday");
                d.command("save-as", cx);
            });
            settled(window, "the Save panel open");
            let panel = save_panel(window);
            to_panel(window, &panel, file_panel::PanelMsg::GoTo(path.to_owned()));
            panel
        };
        for (name, bytes) in [("Notes.txt", b"Agenda".to_vec()), ("Report.rtf", rtf("Agenda"))] {
            let path = dir.join(name);
            std::fs::write(&path, &bytes).unwrap();
            let window = open(Some(&path));
            settled(&window, "opened");
            let panel = save_as(&window, &path);
            fails(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            shown(&window, &super::unread_said(name));
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name} was written over");
            let other = dir.join(format!("Other {name}"));
            to_panel(&window, &panel, file_panel::PanelMsg::GoTo(other.clone()));
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            settled(&window, "saved elsewhere");
            assert!(other.exists() && std::fs::read(&path).unwrap() == bytes, "{name}: not saved elsewhere, or written over");
            window.close();
        }
        // The window's file removed after the refusal: the name is free,
        // the save makes the file there, and the window can be changed
        // again (code review's finding 4 on FIX 4).
        let path = dir.join("Gone.txt");
        std::fs::write(&path, "Agenda").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        let panel = save_as(&window, &path);
        fails(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &super::unread_said("Gone.txt"));
        std::fs::remove_file(&path).unwrap();
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(path.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&path), "Agenda for Monday");
        assert!(can_be_changed(&window), "the window stayed read-only over the file it made");
        window.close();
        for old in [false, true] {
            let name = if old { "Old.txt" } else { "Plain.txt" };
            let path = dir.join(name);
            match old {
                true => drop(styled(dir, name)),
                false => std::fs::write(&path, "Agenda").unwrap(),
            }
            let before = std::fs::read(&path).unwrap();
            let window = open(Some(&path));
            settled(&window, "opened");
            let panel = save_as(&window, &path);
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            let question = match old {
                true => olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of(name)),
                false => replace_said(name),
            };
            shown(&window, &question);
            fails(&window);
            to_panel(&window, &panel, if old { file_panel::PanelMsg::Save } else { file_panel::PanelMsg::Replace(true) });
            settled(&window, "refused");
            reopened(&window);
            shown(&window, &super::unread_said(name));
            assert_eq!(std::fs::read(&path).unwrap(), before, "{name} was written over");
            assert!(!dir.join(second_of(name)).exists(), "{name}: an original was kept");
            to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
            settled(&window, "cancelled");
            window.close();
        }
    }

    /// An old document whose name has no room for a second name is saved
    /// under that name once its file has gone, and a folder put there
    /// gets the folder's reason (code review's finding 13 on FIX 3).
    /// Before, the check asked for a second name before it looked at what
    /// was there, and refused both as a file whose original can't be
    /// kept.
    #[test]
    fn a_name_with_no_room_for_a_second_name_saves_once_its_file_has_gone() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let name = format!("{}.txt", "m".repeat(246));
        let path = styled(scratch.path(), &name);
        let window = open(Some(&path));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(path.clone()));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        shown(&window, &olo_kit::tr!("“{}” is a folder. Choose another name, or open the folder to save in it.", name));
        std::fs::remove_dir(&path).unwrap();
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&path), "Agenda for Monday");
        window.close();
    }

    /// An old document at a Rich Text name keeps its original, as one at
    /// any other name does (code review's finding 6 on FIX 3). A clean
    /// window whose Report.rtf became an old document and was read again,
    /// a window over a Minutes.rtf whose styles are damaged, and a window
    /// an older build kept unsaved over such a Notes.rtf, which takes the
    /// identity its look finds: each asks with the question that keeps
    /// the original, and Replace keeps it with its styles. A real Rich
    /// Text file restored so still asks first. Until its look is in, a
    /// restored window's Save opens the panel at once, asks about either
    /// file with that question, and its Replace writes nothing; the look
    /// in, Notes.rtf's original is kept, and Letter.rtf, found while the
    /// question was up, is asked about again with the ordinary question,
    /// which saves it only once answered.
    /// Before, the name alone sent each down the Rich Text road, and the
    /// original was lost, and a look still out let the ordinary question
    /// replace an old document.
    #[test]
    fn an_old_document_at_a_rich_text_name_keeps_its_original() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let rtf = |text: &str| olo_richtext::write_rtf(&super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left)).unwrap();
        let keeps = |name: &str| olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of(name));
        // (Save asks with the question, and Return answers it. The
        // original is kept as it was, its styles damaged or not.)
        let saved_keeping = |window: &WindowHandle<DocView>, path: &Path| {
            let styles = doc::testing::stored_styles(path);
            assert!(styles.is_some());
            let panel = save_panel(window);
            to_panel(window, &panel, file_panel::PanelMsg::GoTo(path.to_owned()));
            to_panel(window, &panel, file_panel::PanelMsg::Save);
            let name = super::file_name(path);
            shown(window, &keeps(&name));
            assert!(!says(&replace_said(&name)), "{:?}", said());
            to_panel(window, &panel, file_panel::PanelMsg::Save);
            settled(window, "saved");
            let original = dir.join(second_of(&name));
            assert!(original.exists(), "{name}: the original wasn’t kept: {:?}", said());
            assert_eq!((text_in(&original), doc::testing::stored_styles(&original)), ("Agenda".to_owned(), styles), "{name}: the original wasn’t kept with its styles");
        };
        // A clean window, its file become an old document and read again.
        let report = dir.join("Report.rtf");
        std::fs::write(&report, rtf("Report")).unwrap();
        let window = open(Some(&report));
        settled(&window, "opened");
        std::fs::rename(styled(dir, "Report.new"), &report).unwrap();
        window.messenger().send(DocMsg::OnDisk(vec![report.clone()]));
        settled(&window, "read again");
        assert_eq!(on(&window, |d, _| (d.doc.text().to_owned(), d.legacy)), ("Agenda".to_owned(), Some(true)));
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "the Save panel open");
        saved_keeping(&window, &report);
        assert_eq!(doc::load(&report).unwrap().text, "Agenda for Monday");
        window.close();
        // Its styles damaged: Save As to its own name.
        let minutes = damaged(dir, "Minutes.rtf");
        let window = open(Some(&minutes));
        settled(&window, "opened");
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        saved_keeping(&window, &minutes);
        window.close();
        // The restored window's look out again, as it is till the look
        // comes back (code review's finding 1 on FIX 4): Save opens the
        // panel at once, and the question that keeps the original, asked
        // of the file at its own name, writes nothing on Replace, twice,
        // the name chosen again after each refusal. (The look held out,
        // the window never comes to rest: each step waits for the panel,
        // or for the writer's answer.)
        let listed = || std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect::<std::collections::BTreeSet<_>>();
        let pending = |window: &WindowHandle<DocView>, path: &Path| {
            let (name, bytes, names) = (super::file_name(path), std::fs::read(path).unwrap(), listed());
            on(window, |d, cx| {
                (d.legacy, d.identity, d.own_entry, d.checking_styles) = (None, None, None, true);
                d.save(None, After::Nothing, cx);
            });
            for _ in 0..2 {
                let panel = save_panel(window);
                to_panel(window, &panel, file_panel::PanelMsg::GoTo(path.to_owned()));
                to_panel(window, &panel, file_panel::PanelMsg::Save);
                assert!(says(&keeps(&name)) && !says(&replace_said(&name)), "{name}: {:?}", said());
                let answered = saved_next(window);
                to_panel(window, &panel, file_panel::PanelMsg::Save);
                answered.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the refusal");
                assert!(says(tr("StyledEdit is still checking this file. Wait for the check to finish, then try again.")), "{name}: {:?}", said());
                assert_eq!((std::fs::read(path).unwrap(), listed()), (bytes.clone(), names.clone()), "{name}: written before its look was in");
            }
        };
        let look_in = |window: &WindowHandle<DocView>, path: &Path| {
            let path = path.to_owned();
            on(window, move |d, cx| d.styles_looked_at(path.clone(), stamp(&path), doc::styles_seen(&path), cx));
            settled(window, "checked the Rich Text file under the open panel");
        };
        // Kept unsaved over such a file by a build that kept no identity.
        let notes = styled(dir, "Notes.rtf");
        let hub = restored(serde_json::json!([unsaved_over(&notes, false)]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored and looked at");
        pending(&window, &notes);
        look_in(&window, &notes);
        saved_keeping(&window, &notes);
        assert_eq!(doc::load(&notes).unwrap().text, "Agenda");
        drop(hub);
        // A real Rich Text file kept so: asked first, nothing replaced.
        let letter = dir.join("Letter.rtf");
        std::fs::write(&letter, rtf("Letter")).unwrap();
        let hub = restored(serde_json::json!([unsaved_over(&letter, false)]));
        let window = hub.docs[0].window.clone();
        settled(&window, "restored and looked at");
        on(&window, |d, cx| d.save(None, After::Nothing, cx));
        settled(&window, "asked");
        assert!(on(&window, |d, _| d.saving.is_some()), "a Rich Text file not known to be the one read was replaced without asking");
        assert_eq!(std::fs::read(&letter).unwrap(), rtf("Letter"));
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        // Its look out again, and in while the question is up: Replace
        // writes nothing, and the ordinary question follows, whose own
        // Replace saves with nothing kept.
        pending(&window, &letter);
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(letter.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        assert!(says(&keeps("Letter.rtf")), "{:?}", said());
        let names = listed();
        look_in(&window, &letter);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let again = reopened(&window);
        shown(&window, &replace_said("Letter.rtf"));
        assert_eq!((std::fs::read(&letter).unwrap(), listed()), (rtf("Letter"), names.clone()), "written on the question asked before the look");
        // (Its Replace asked again, as for any file the window can't tell
        // from the one it read: a restored Rich Text file knows none.)
        let answered = saved_next(&window);
        to_panel(&window, &again, file_panel::PanelMsg::Save);
        answered.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the save");
        let again = reopened(&window);
        shown(&window, &replace_said("Letter.rtf"));
        assert_eq!(std::fs::read(&letter).unwrap(), rtf("Letter"));
        to_panel(&window, &again, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!((doc::load(&letter).unwrap().text, listed()), ("Agenda".to_owned(), names));
        drop(hub);
    }

    /// Whether the window's own file needs its original kept is worked
    /// out again whenever its Save panel opens, and at the write (finding
    /// 12). A plain file given bold while a Save As to another name was
    /// writing, that name taken meanwhile, is asked about with the
    /// question that keeps the original when the panel opens again and
    /// its own name is picked; its bold taken away instead, with the
    /// ordinary question. Before, the panel opened again went by what was
    /// found when it first opened.
    #[test]
    fn the_windows_own_file_is_asked_about_as_the_document_is_when_its_panel_opens_again() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let (notes, other) = (dir.join("Notes.txt"), dir.join("Other.txt"));
        let bold = |window: &WindowHandle<DocView>| {
            on(window, |d, cx| {
                d.command("select-all", cx);
                d.command("bold", cx);
            })
        };
        // What the question about Notes.txt is, bold given (or taken away)
        // while the save to Other.txt writes.
        let asked = |given: bool| {
            std::fs::write(&notes, "Agenda").unwrap();
            let _ = std::fs::remove_file(&other);
            let window = open(Some(&notes));
            settled(&window, "opened");
            if !given {
                bold(&window);
            }
            on(&window, |d, cx| d.command("save-as", cx));
            settled(&window, "the Save panel open");
            let panel = save_panel(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
            to_panel(&window, &panel, file_panel::PanelMsg::GoTo(other.clone()));
            let release = hold_next(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            bold(&window);
            std::fs::write(&other, "Their notes").unwrap();
            released(&window, release, "the writer let go");
            let again = reopened(&window);
            shown(&window, &replace_said("Other.txt"));
            to_panel(&window, &again, file_panel::PanelMsg::Replace(false));
            to_panel(&window, &again, file_panel::PanelMsg::GoTo(notes.clone()));
            to_panel(&window, &again, file_panel::PanelMsg::Save);
            panel_settled(&window);
            let keeps = says(&olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of("Notes.txt")));
            let ordinary = says(&replace_said("Notes.txt"));
            to_panel(&window, &again, file_panel::PanelMsg::Cancel);
            window.close();
            assert_eq!((text_in(&notes), text_in(&other)), ("Agenda".into(), "Their notes".into()));
            (keeps, ordinary)
        };
        assert_eq!(asked(true), (true, false), "given bold, the plain file was asked about as any file");
        assert_eq!(asked(false), (false, true), "its bold taken away, the plain file was asked about with the question that keeps its original");
    }

    /// A Save panel's answer counts only with the note it showed for the
    /// folder it answered from, the document as it is when the window
    /// takes the answer (finding 13). Back in a folder where the header
    /// and footer couldn't be kept, answered with a note for another
    /// folder that came late: nothing is written, and the panel comes
    /// back naming the header and footer. Typed in between the panel's
    /// answer and the window taking it: the same. Before, the note sent
    /// for a folder was worked out under two locks, so another folder's
    /// note could go out under its name and be answered.
    #[test]
    fn a_save_panels_answer_counts_only_with_the_note_for_its_folder() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let (bare, roomy) = (scratch.path().join("Bare"), scratch.path().join("Roomy"));
        std::fs::create_dir(&bare).unwrap();
        std::fs::create_dir(&roomy).unwrap();
        doc::testing::refuse_attributes_in(&bare);
        let notes = bare.join("Notes.md");
        let window = open(None);
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, "Agenda");
            d.doc.page = Some(doc::Page { header: [String::new(), "Minutes".into(), String::new()], ..doc::Page::default() });
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "md".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(notes.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        // (The disk there keeps nothing beside the file: refused, and the
        // panel's note for that folder names the header and footer.)
        let panel = reopened(&window);
        let note = |window: &WindowHandle<DocView>, page_lost: bool| {
            on(window, move |d, _| d.notes_for(page_lost)).into_iter().find(|(id, _)| id == "md").map(|(_, note)| match note {
                file_panel::Note::Checking(t) | file_panel::Note::Keeps(t) | file_panel::Note::Loses(t) => t.to_string(),
            })
        };
        let (kept, lost) = (note(&window, false).unwrap(), note(&window, true).unwrap());
        assert_ne!(kept, lost);
        shown(&window, &lost);
        assert!(!notes.exists());
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(roomy.join("Notes.md")));
        shown(&window, &kept);
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(notes.clone()));
        shown(&window, &lost);
        // The other folder's note, come late under this folder's name.
        let shown_dir = on(&window, |d, _| d.saving.as_ref().and_then(|s| super::lock(&s.state).dir.clone())).unwrap();
        let late = on(&window, |d, _| d.notes_for(false));
        panel.messenger().send(file_panel::PanelMsg::Notes(late, shown_dir));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let panel = reopened(&window);
        shown(&window, &lost);
        assert!(!notes.exists(), "saved on a note that didn’t name the header and footer");
        // Typed in between the panel's answer and the window taking it.
        let at_panel = panel.clone();
        on(&window, move |d, _| {
            at_panel.messenger().send(file_panel::PanelMsg::Save);
            let (tx, answered) = mpsc::channel();
            at_panel.update(move |v, _| {
                v.at_rest(Box::new(move || {
                    let _ = tx.send(());
                }))
            });
            // (Disconnected: the panel answered, and closed.)
            if let Err(mpsc::RecvTimeoutError::Timeout) = answered.recv_timeout(HANG_GUARD) {
                panic!("hit the hang guard waiting for the Save panel’s answer");
            }
            typed(d, " and more");
        });
        let panel = reopened(&window);
        shown(&window, &lost);
        assert!(!notes.exists(), "saved on a note for the document as it was");
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved");
        assert_eq!(text_in(&notes), "Agenda and more\n");
        window.close();
    }

    /// A file whose only old attribute is a paragraph alignment is an old
    /// document: it opens styled, aligned, whatever its name, as its save
    /// treats it (it keeps its original). Before, a Markdown name opened
    /// it as Markdown, and its save still kept the original as an old
    /// document's.
    #[test]
    fn a_file_with_only_an_old_alignment_opens_styled() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Notes.md");
        doc::legacy(&path, "Agenda", &[], &[], Align::Center, true, None).unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        assert_eq!(on(&window, |d, _| (d.mode.id(), d.doc.align, d.legacy)), ("styled".to_owned(), Align::Center, Some(true)));
        window.close();
    }

    #[test]
    fn undo_keeps_a_draft_and_offers_revert_after_another_window_saved() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let alpha = scratch.path().join("Alpha.txt");
        let beta = scratch.path().join("Beta.txt");
        std::fs::write(&alpha, "Plan 3").unwrap();
        std::fs::write(&beta, "Original").unwrap();
        let first = open(Some(&alpha));
        let second = open(Some(&beta));
        settled(&first, "opened Alpha");
        settled(&second, "opened Beta");
        let notify = || second.messenger().send(DocMsg::OnDisk(vec![beta.clone()]));
        let state = || on(&second, |d, _| (d.doc.text().to_owned(), d.may_run("save"), d.may_run("revert")));
        let step = |command: &'static str| on(&second, move |d, cx| assert!(d.command(command, cx)));

        // Save As leaves two windows on the same file. A clean window follows it.
        on(&first, |d, cx| d.command("save-as", cx));
        let panel = panel_settled(&first).unwrap();
        to_panel(&first, &panel, file_panel::PanelMsg::GoTo(beta.clone()));
        to_panel(&first, &panel, file_panel::PanelMsg::Save);
        to_panel(&first, &panel, file_panel::PanelMsg::Replace(true));
        settled(&first, "saved Alpha as Beta");
        assert_eq!(text_in(&beta), "Plan 3");
        notify();
        settled(&second, "read the replacement");
        assert_eq!(state(), ("Plan 3".into(), false, false));

        // A notification for an unchanged file leaves Undo and Redo intact.
        on(&second, |d, _| typed(d, "!"));
        notify();
        settled(&second, "checked the unchanged file");
        step("undo");
        assert_eq!(state(), ("Plan 3".into(), false, false));
        step("redo");
        on(&first, |d, cx| {
            typed(d, "4");
            assert!(d.command("save", cx));
        });
        settled(&first, "saved the first window");
        notify();
        settled(&second, "checked the second window's file");
        assert_eq!(state(), ("Plan 3!".into(), true, true));
        step("undo");
        assert_eq!(state(), ("Plan 3".into(), true, true), "Undo marked an older copy as saved");
        on(&second, |d, cx| {
            assert!(!d.close_requested(cx) && d.asking);
            d.put_away(cx);
        });
        step("redo");
        step("save");
        shown(&second, &olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", "Beta.txt"));
        assert_eq!(text_in(&beta), "Plan 34");
        to_panel(&second, &save_panel(&second), file_panel::PanelMsg::Cancel);
        settled(&second, "canceled the save");
        assert_eq!(state(), ("Plan 3!".into(), true, true));
        step("undo");
        on(&second, |d, cx| d.revert_confirmed(d.revert_token(), cx));
        settled(&second, "reverted to the latest file");
        assert_eq!(state(), ("Plan 34".into(), false, false));

        // Undo can also run before the check of a same-length replacement finishes.
        put_theirs(&beta, "Plan 35")();
        let release = hold_next(&second);
        on(&second, |d, _| typed(d, "!"));
        notify();
        step("undo");
        released(&second, release, "the delayed check");
        assert_eq!(state(), ("Plan 34".into(), true, true));
        step("redo");
        assert_eq!(state(), ("Plan 34!".into(), true, true));
        assert_eq!(text_in(&beta), "Plan 35");
        first.close();
        second.close();
    }

    #[test]
    fn a_replacement_before_the_save_reply_is_read_again() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Report.txt");
        for notify_first in [true, false] {
            std::fs::write(&path, "Draft").unwrap();
            let window = open(Some(&path));
            settled(&window, "opened the draft");
            let (generation, known, text) = on(&window, |d, cx| {
                typed(d, " saved");
                d.start_writing(d.path.clone().unwrap(), d.doc.generation, After::Nothing, cx);
                (d.doc.generation, d.known.clone(), d.doc.text().to_owned())
            });
            let outcome = crate::saving::save_text(&path, known.as_ref(), &text, true, None, &crate::entry::System);
            assert_eq!(text_in(&path), text);
            put_theirs(&path, "Their file")();
            let changed = || window.messenger().send(DocMsg::OnDisk(vec![path.clone()]));
            if notify_first {
                changed();
            }
            window.messenger().send(DocMsg::Saved(generation, path.clone(), Box::new(outcome)));
            if !notify_first {
                changed();
            }
            settled(&window, "reading the replacement");
            assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Their file", "notification before reply: {notify_first}");
            window.close();
        }
    }

    /// A change on disk to the window's file waits while a Save is in
    /// hand, from the Save panel's first opening (design ruling A on
    /// finding 9): the document the panel was opened for stays, and the
    /// change is read once the save ends with nothing saved (cancelled,
    /// or failed). A save to another name leaves the window on that one.
    /// The window's own file, asked about as another than it read, is
    /// asked about again, and saved over only on that answer. Before, the
    /// window read the change under the open panel, and a Replace of a
    /// file another program had put at its own name went through on the
    /// first answer.
    #[test]
    fn a_change_on_disk_waits_for_the_save_in_hand() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let theirs = |path: &Path, text: &str| {
            let new = path.with_extension("new");
            std::fs::write(&new, text).unwrap();
            std::fs::rename(&new, path).unwrap();
        };
        let text = |window: &WindowHandle<DocView>| on(window, |d, _| d.doc.text().to_owned());
        let changed_under_the_panel = |path: &Path| {
            let window = open(Some(path));
            settled(&window, "opened");
            on(&window, |d, cx| d.command("save-as", cx));
            settled(&window, "the Save panel open");
            theirs(path, "Their notes");
            window.messenger().send(DocMsg::OnDisk(vec![path.to_owned()]));
            settled(&window, "told of the change");
            assert_eq!(text(&window), "Agenda", "read under the open panel");
            window
        };
        // Cancelled: read then.
        let notes = dir.join("Notes.txt");
        std::fs::write(&notes, "Agenda").unwrap();
        let window = changed_under_the_panel(&notes);
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        assert_eq!(text(&window), "Their notes");
        window.close();
        // Cancelled, and Save As opened and cancelled again before the
        // first stamp came back: the change still waits, and is read once
        // the stamps are in.
        std::fs::write(&notes, "Agenda").unwrap();
        let window = changed_under_the_panel(&notes);
        let release = hold_next(&window);
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        on(&window, |d, cx| d.command("save-as", cx));
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        released(&window, release, "the first stamp");
        assert_eq!(text(&window), "Their notes", "the change was lost to the stamp asked for first");
        window.close();
        // A stamp taken before a Replace of the window's own file, its
        // answer coming once that save is done: the save isn't read
        // again, and Undo keeps its step (code review's finding 3 on
        // FIX 4).
        let report = dir.join("Stamped.rtf");
        std::fs::write(&report, olo_richtext::write_rtf(&super::convert::to_rich("Report", &[Run { len: 6, style: Style::default() }], &[], Align::Left)).unwrap()).unwrap();
        let window = open(Some(&report));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.command("save", cx);
        });
        settled(&window, "saved");
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        window.messenger().send(DocMsg::OnDisk(vec![report.clone()]));
        settled(&window, "told of the change");
        let (release, taken) = (hold_next(&window), stamp_taken(&window));
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        taken.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the stamp to be taken");
        on(&window, |d, cx| d.command("save-as", cx));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(report.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        assert!(says(&replace_said("Stamped.rtf")), "{:?}", said());
        let saved = saved_next(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        saved.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the save");
        assert!(on(&window, |d, _| d.saving.is_none() && !d.doc.edited()), "not saved");
        released(&window, release, "the stamp taken before the save");
        assert_eq!(on(&window, |d, _| (d.doc.text().to_owned(), d.doc.undo_name().is_some())), ("Report for Monday".to_owned(), true), "the save was read again");
        window.close();
        // Saved under another name: the window is that file's.
        std::fs::write(&notes, "Agenda").unwrap();
        let window = changed_under_the_panel(&notes);
        let copy = dir.join("Copy.txt");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(copy.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "saved as a copy");
        assert_eq!((text(&window), text_in(&copy), text_in(&notes)), ("Agenda".into(), "Agenda".into(), "Their notes".into()));
        window.close();
        // Failed: read then.
        std::fs::write(&notes, "Agenda").unwrap();
        let window = changed_under_the_panel(&notes);
        on(&window, |d, _| d.calls = Some(Box::new(SyncFails)));
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(dir.join("Failed.txt")));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        settled(&window, "failed");
        assert_eq!(on(&window, |d, _| (d.doc.text().to_owned(), d.path.clone())), ("Their notes".to_owned(), Some(notes.clone())));
        window.close();
        // Its own file, put there by another program since it was read.
        let report = dir.join("Report.rtf");
        let rtf = |text: &str| olo_richtext::write_rtf(&super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left)).unwrap();
        std::fs::write(&report, rtf("Report")).unwrap();
        let window = open(Some(&report));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let new = report.with_extension("new");
        std::fs::write(&new, rtf("Their report")).unwrap();
        std::fs::rename(&new, &report).unwrap();
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(report.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        let question = replace_said("Report.rtf");
        shown(&window, &question);
        // Another file put there after the question, before its Replace:
        // the question asked again is about that file, and its own first
        // Replace is refused too.
        std::fs::write(&new, rtf("Their other report")).unwrap();
        std::fs::rename(&new, &report).unwrap();
        to_panel(&window, &panel, file_panel::PanelMsg::Replace(true));
        settled(&window, "refused");
        let again = reopened(&window);
        shown(&window, &question);
        assert_eq!(std::fs::read(&report).unwrap(), rtf("Their other report"), "replaced on the first answer");
        to_panel(&window, &again, file_panel::PanelMsg::Replace(true));
        settled(&window, "refused");
        let again = reopened(&window);
        shown(&window, &question);
        assert_eq!(std::fs::read(&report).unwrap(), rtf("Their other report"), "replaced on the first answer about the file put there after the question");
        // That question cancelled, the name changed away and back, and a
        // third file put there: its first Replace is refused too, and the
        // question asked again about it is the one that replaces it.
        to_panel(&window, &again, file_panel::PanelMsg::Replace(false));
        to_panel(&window, &again, file_panel::PanelMsg::GoTo(dir.join("Other.rtf")));
        to_panel(&window, &again, file_panel::PanelMsg::GoTo(report.clone()));
        std::fs::write(&new, rtf("Their third report")).unwrap();
        std::fs::rename(&new, &report).unwrap();
        to_panel(&window, &again, file_panel::PanelMsg::Save);
        shown(&window, &question);
        to_panel(&window, &again, file_panel::PanelMsg::Replace(true));
        settled(&window, "refused");
        let third = reopened(&window);
        shown(&window, &question);
        assert_eq!(std::fs::read(&report).unwrap(), rtf("Their third report"), "replaced on the first answer after the question was cancelled");
        to_panel(&window, &third, file_panel::PanelMsg::Replace(true));
        settled(&window, "replaced on the second");
        assert_eq!(doc::load(&report).unwrap().text, "Report for Monday");
        window.close();
        // The file's kind changed under the open panel: the panel stays as
        // it opened (a panel with formats, or one without), and the change
        // is read once it is put away. A window showing its source, its
        // file become an old document:
        let page = dir.join("Page.md");
        std::fs::write(&page, "# Agenda").unwrap();
        let shows = |window: &WindowHandle<DocView>| on(window, |d, _| (d.mode.id(), d.saving.as_ref().map(|s| s.formats), d.doc.text().to_owned()));
        let window = open(Some(&page));
        settled(&window, "opened");
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        let before = shows(&window);
        assert_eq!(before, ("markdown".to_owned(), Some(false), "# Agenda".to_owned()));
        let old = styled(dir, "Page.new");
        std::fs::rename(&old, &page).unwrap();
        window.messenger().send(DocMsg::OnDisk(vec![page.clone()]));
        settled(&window, "told of the change");
        assert_eq!(shows(&window), before, "the change was read under the open panel");
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        assert_eq!(shows(&window), ("styled".to_owned(), None, "Agenda".to_owned()));
        window.close();
        // A styled window, its file become plain Markdown.
        let minutes = styled(dir, "Minutes.md");
        let window = open(Some(&minutes));
        settled(&window, "opened");
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        let before = shows(&window);
        assert_eq!(before, ("styled".to_owned(), Some(true), "Agenda".to_owned()));
        let format = olo_kit::words::tr(crate::keeps::Saved::Markdown.label()).to_owned();
        assert!(shows_value(&format), "{:?}", values());
        theirs(&minutes, "# Their minutes");
        window.messenger().send(DocMsg::OnDisk(vec![minutes.clone()]));
        settled(&window, "told of the change");
        assert_eq!(shows(&window), before, "the change was read under the open panel");
        assert!(shows_value(&format), "the panel’s format changed: {:?}", values());
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        assert_eq!(shows(&window), ("markdown".to_owned(), None, "# Their minutes".to_owned()));
        window.close();
    }

    /// Save pressed again while the panel's check of the name is under
    /// way waits for that check: one check, however often it is pressed,
    /// and the save goes through on its answer. The same of a name Save
    /// gave its extension, pressed again with nothing typed. Checks for
    /// other names, asked for meanwhile, wait for the first to end, and
    /// only the latest runs and counts. Before, every press started a
    /// check of its own, and a press after the extension was added was a
    /// check of another name.
    #[test]
    fn save_pressed_again_waits_for_the_check_under_way() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().to_owned();
        // A window with a file of its own, its Save As panel open on
        // Plain Text (no extension added) or Rich Text (".rtf" added).
        let save_as = |name: &str, format: &str| {
            let window = open(None);
            settled(&window, "opened");
            let at = dir.join(name);
            on(&window, move |d, cx| {
                typed(d, "Agenda");
                d.save(Some(at), After::Nothing, cx);
            });
            settled(&window, "saved");
            on(&window, |d, cx| {
                typed(d, " for Monday");
                d.command("save-as", cx);
            });
            settled(&window, "the Save panel open");
            let panel = save_panel(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, format.into()));
            (window, panel)
        };
        let pressed = |window: &WindowHandle<DocView>, panel: &WindowHandle<file_panel::PanelView>| {
            panel.messenger().send(file_panel::PanelMsg::Save);
            on(window, |_, _| ());
            let (tx, rx) = mpsc::channel();
            panel.update(move |_, _| {
                let _ = tx.send(());
            });
            rx.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the Save panel");
        };
        // The held check let go, the panel's checks all answered, and the
        // window's save of the answer ended.
        let ended = |window: &WindowHandle<DocView>, panel: &WindowHandle<file_panel::PanelView>, release: mpsc::Sender<()>| {
            let (tx, rest) = mpsc::channel();
            panel.update(move |v, _| {
                v.at_rest(Box::new(move || {
                    let _ = tx.send(());
                }))
            });
            let _ = release.send(());
            // (Disconnected: the panel answered, and closed.)
            if let Err(mpsc::RecvTimeoutError::Timeout) = rest.recv_timeout(HANG_GUARD) {
                panic!("hit the hang guard waiting for the Save panel’s checks");
            }
            on(window, |_, _| ());
            settled(window, "saved");
        };
        // Five presses on one name: one check, and the save through.
        let (window, panel) = save_as("Untitled.txt", "txt");
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(dir.join("First.txt")));
        let (release, checks) = gate_next(&dir);
        for _ in 0..5 {
            pressed(&window, &panel);
        }
        assert_eq!(check_entered(&checks), dir.join("First.txt"));
        ended(&window, &panel, release);
        assert_eq!(text_in(&dir.join("First.txt")), "Agenda for Monday");
        assert_eq!(checks.try_iter().count(), 0, "Save pressed again made another check");
        window.close();
        // A name Save gives ".rtf", pressed again with nothing typed.
        let (window, panel) = save_as("Report.rtf", "rtf");
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(dir.join("Notes")));
        let (release, checks) = gate_next(&dir);
        pressed(&window, &panel);
        assert_eq!(check_entered(&checks), dir.join("Notes.rtf"));
        assert!(values().iter().any(|v| v == "Notes.rtf"), "the name field doesn’t show the extension added: {:?}", values());
        pressed(&window, &panel);
        ended(&window, &panel, release);
        assert_eq!(doc::load(&dir.join("Notes.rtf")).unwrap().text, "Agenda for Monday");
        assert_eq!(checks.try_iter().count(), 0, "Save pressed again after the extension was added made another check");
        window.close();
        // Other names asked for meanwhile: the latest runs, and is saved.
        let (window, panel) = save_as("Draft.txt", "txt");
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(dir.join("One.txt")));
        let (release, checks) = gate_next(&dir);
        pressed(&window, &panel);
        assert_eq!(check_entered(&checks), dir.join("One.txt"));
        for name in ["Two.txt", "Three.txt"] {
            panel.messenger().send(file_panel::PanelMsg::GoTo(dir.join(name)));
            pressed(&window, &panel);
        }
        ended(&window, &panel, release);
        assert_eq!(checks.try_iter().collect::<Vec<_>>(), [dir.join("Three.txt")]);
        assert_eq!(text_in(&dir.join("Three.txt")), "Agenda for Monday");
        assert!(!dir.join("One.txt").exists() && !dir.join("Two.txt").exists());
        window.close();
    }

    /// Revert to Saved is dimmed while the window's Save is in hand, from
    /// the panel's first opening (design ruling a on point G): an agent's
    /// revert is refused and a confirmation that comes in that span is
    /// dropped, as is one asked before a save began. Cancelled, Revert
    /// runs again.
    #[test]
    fn revert_waits_while_a_save_is_in_hand() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("Notes.txt");
        std::fs::write(&path, "Agenda").unwrap();
        let window = open(Some(&path));
        settled(&window, "opened");
        let asked = on(&window, |d, _| {
            typed(d, " for Monday");
            d.revert_token()
        });
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        let before = asked.clone();
        let refused = on(&window, move |d, cx| {
            let may = d.may_run("revert");
            d.revert_confirmed(before, cx);
            let now = d.revert_token();
            d.revert_confirmed(now, cx);
            (may, d.doc.text().to_owned())
        });
        settled(&window, "revert asked for");
        assert_eq!(refused, (false, "Agenda for Monday".to_owned()), "reverted under the Save panel");
        to_panel(&window, &save_panel(&window), file_panel::PanelMsg::Cancel);
        settled(&window, "cancelled");
        let old = asked.clone();
        assert!(on(&window, move |d, cx| {
            d.revert_confirmed(old, cx);
            d.may_run("revert")
        }));
        settled(&window, "an old confirmation");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Agenda for Monday", "a confirmation asked before the save reverted");
        on(&window, |d, cx| {
            let now = d.revert_token();
            d.revert_confirmed(now, cx);
        });
        settled(&window, "reverted");
        assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Agenda");
        window.close();
    }

    /// A save of the window's own Rich Text file whose folder won't sync
    /// once the new file is there leaves the window unsaved, its file the
    /// one now there: Save again replaces that file, and a file another
    /// program puts there meanwhile is refused as changed. A save over
    /// another file that won't sync leaves the window on its own file.
    /// Before, the window kept the identity of the file the failed save
    /// had replaced, so Save again was refused as a change by another
    /// program.
    #[test]
    fn a_save_that_wont_sync_leaves_the_new_file_as_the_windows() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let rtf = |text: &str| olo_richtext::write_rtf(&super::convert::to_rich(text, &[Run { len: text.len(), style: Style::default() }], &[], Align::Left)).unwrap();
        let changed = olo_kit::tr!("“{}” changed outside this window. Save it under another name, or replace it.", "Report.rtf");
        let report = dir.join("Report.rtf");
        std::fs::write(&report, rtf("Report")).unwrap();
        let window = open(Some(&report));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.calls = Some(Box::new(SyncFails));
            d.save(None, After::Nothing, cx);
        });
        shown(&window, &olo_kit::tr!("“{}” couldn’t be saved.", "Report.rtf"));
        assert!(says(tr("The computer couldn’t read or write the file.")), "{:?}", said());
        assert!(on(&window, |d, _| d.doc.edited() && d.saving.is_none()), "marked saved, or asked where");
        on(&window, |d, cx| {
            d.calls = None;
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved again");
        assert!(on(&window, |d, _| !d.doc.edited() && d.saving.is_none()), "Save again was refused");
        assert_eq!(doc::load(&report).unwrap().text, "Report for Monday");
        on(&window, |d, cx| {
            typed(d, " and Tuesday");
            d.calls = Some(Box::new(SyncFails));
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "not synced");
        let new = report.with_extension("new");
        std::fs::write(&new, rtf("Their report")).unwrap();
        std::fs::rename(&new, &report).unwrap();
        on(&window, |d, cx| {
            d.calls = None;
            d.save(None, After::Nothing, cx);
        });
        shown(&window, &changed);
        assert_eq!(std::fs::read(&report).unwrap(), rtf("Their report"));
        window.close();
        // Over another file.
        let (a, b) = (dir.join("A.rtf"), dir.join("B.rtf"));
        std::fs::write(&a, rtf("A")).unwrap();
        std::fs::write(&b, rtf("B")).unwrap();
        let window = open(Some(&a));
        settled(&window, "opened");
        on(&window, |d, cx| {
            typed(d, " for Monday");
            d.calls = Some(Box::new(SyncFails));
            d.command("save-as", cx);
        });
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(b.clone()));
        to_panel(&window, &panel, file_panel::PanelMsg::Save);
        to_panel(&window, &panel, file_panel::PanelMsg::Replace(true));
        settled(&window, "not synced");
        assert_eq!(on(&window, |d, _| (d.path.clone(), d.doc.edited())), (Some(a.clone()), true));
        on(&window, |d, cx| {
            d.calls = None;
            d.save(None, After::Nothing, cx);
        });
        settled(&window, "saved over its own");
        assert_eq!((doc::load(&a).unwrap().text, on(&window, |d, _| d.doc.edited())), ("A for Monday".into(), false));
        window.close();
    }

    /// An old document left with only words, its file under any Markdown
    /// name, starts on Markdown under that name, spelled as it is; and
    /// Document ▸ Language offers no other language until it is saved
    /// (design ruling B on finding 3). Two Returns save it there with the
    /// original kept, the original's name spelled as the file's. A name
    /// typed under another Markdown extension stays as typed, and Plain
    /// Text gives it .txt. Before, “Notes.mdown” started on Plain Text,
    /// and the window could be switched to Markdown, which wrote over the
    /// old file in place.
    #[test]
    fn an_old_markdown_file_left_with_only_words_starts_on_markdown() {
        let Some(_lint) = panel_lint() else { return };
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let offered = |window: &WindowHandle<DocView>| {
            on(window, |d, _| {
                let items = super::language_menu(d).items;
                items
                    .iter()
                    .filter_map(|i| match i {
                        olo_kit::menu::MenuItem::Action(a) if a.enabled => Some(a.command.to_string()),
                        _ => None,
                    })
                    .count()
            })
        };
        for name in ["Notes.mdown", "Notes.MD"] {
            let path = styled(dir, name);
            let window = open(Some(&path));
            settled(&window, "opened");
            on(&window, |d, cx| {
                d.command("select-all", cx);
                d.command("bold", cx);
            });
            assert_eq!(offered(&window), 1, "{name}: another language offered before the save");
            assert!(!on(&window, |d, cx| {
                d.command("language:markdown", cx);
                d.may_run("language:markdown") || d.mode.id() != "styled"
            }));
            on(&window, |d, cx| d.save(None, After::Nothing, cx));
            settled(&window, "the Save panel open");
            assert!(shows_value(name) && shows_value(olo_kit::words::tr("Markdown")), "{name}: {:?}", values());
            let panel = save_panel(&window);
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            shown(&window, &olo_kit::tr!("The original file will be kept in this folder as “{}”.", second_of(name)));
            to_panel(&window, &panel, file_panel::PanelMsg::Save);
            settled(&window, "saved");
            assert_eq!(text_in(&path), "Agenda\n", "{name}");
            assert!(doc::load(&dir.join(second_of(name))).unwrap().runs.is_some(), "{name}: the original kept without its styles");
            assert!(offered(&window) > 1, "{name}: no other language offered after the save");
            window.close();
        }
        let window = open(None);
        settled(&window, "opened");
        on(&window, |d, _| typed(d, "Agenda"));
        on(&window, |d, cx| d.command("save-as", cx));
        settled(&window, "the Save panel open");
        let panel = save_panel(&window);
        to_panel(&window, &panel, file_panel::PanelMsg::GoTo(dir.join("x.mkd")));
        assert!(shows_value("x.mkd") && shows_value(olo_kit::words::tr("Markdown")), "{:?}", values());
        to_panel(&window, &panel, file_panel::PanelMsg::Choice(0, "txt".into()));
        assert!(shows_value("x.txt"), "{:?}", values());
        window.close();
    }
}
