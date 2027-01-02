//! Viewer: a window for any file Quick Look can preview (Tracker's pop-out
//! button opens one), and a PDF editor: fill in forms, add text, draw,
//! sign, then Save (appended to the original as an incremental update),
//! Save As, or Export a flattened copy. Pictures can be rotated, flipped,
//! cropped and resized (olo-preview's `edit`), then saved. On olo-kit:
//! each document is its window's own view (`Doc`), told what its workers
//! find; the app's looper (`Hub`) knows which files are open, follows
//! them on disk and opens the windows.

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

mod crop;
mod pdfdoc;
mod pdftext;
mod pdfview;
mod pdfwork;
mod present;
mod save_all;
mod signature;
mod video_edit;

use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak, mpsc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use olo_kit::{
    Bounds, Child, ClickEvent, Corner, Cx, Element, ExternalPaths, FocusHandle, FontWeight, Gamut, InteractiveElement as _, IntoElement as _, KeyDownEvent, LocalWindow, Menu, MenuBar, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, RenderImage, Styled as _, View, ViewRef, WindowCx, WindowHandle, WindowOptions, agent, canvas, div,
    file_panel::{self, FilePanel, PanelResult},
    files::{self, Kind},
    instance::{self, Launch},
    metrics as m, point, px, size,
    style::{self, Align},
    theme,
    widgets::{
        Alert, Button, CheckBox, Leaving, MenuField, Segment, SegmentedControl, TextControl, TextField, TextFieldEvent, Unsaved, ask_to_save, button_width, open_alert, segmented_width, text_field,
    },
};
use olo_preview::{
    Body, Item,
    edit::{self, EditEvent, Editor, Op, SaveWhy},
    kit::{PreviewEvent, PreviewView, VideoZoom},
};
use olo_protocol::notifications::FileId;
use serde::{Deserialize, Serialize};

use crop::CropFrame;
use pdfview::{Fit, PdfView, Tool};
use pdfwork::Event;
use signature::{Pad, Signature};

const APP_ID: &str = "olo.viewer";

const PDF_TOOLS: [(&str, Tool, &str); 3] = [("Select", Tool::Select, "tool-select"), ("Text", Tool::Text, "tool-text"), ("Draw", Tool::Draw, "tool-draw")];
const SIGN_WIDTH: f32 = 72.0;
const ZOOM_BUTTON_WIDTH: f32 = 28.0;
const ZOOM_LABEL_WIDTH: f32 = 44.0;

/// Width for the separate tools, Sign, zoom and the page. The fixed
/// part is measured once per language; a long page number gets its own room.
fn tools_fold(page_width: f32) -> f32 {
    thread_local! {
        static TOOLS_FOLD: std::cell::Cell<(&'static str, f32)> = const { std::cell::Cell::new(("", 0.0)) };
    }
    let language = olo_kit::words::current().code;
    TOOLS_FOLD.with(|kept| {
        let (was, fixed) = kept.get();
        if was == language {
            return fixed + page_width;
        }
        // button_width includes the kit's ordinary minimum. Where that
        // determined the width, use the toolbar button's smaller minimum.
        let compact = |label: &str, min: f32| {
            let w = button_width(label, false);
            if w > m::BUTTON_MIN_WIDTH {
                return w;
            }
            let text = style::text_width(olo_kit::words::of_text(label), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
            ((f32::from(text) + 2.0 * m::CONTROL_PAD).max(min) / 2.0).ceil() * 2.0
        };
        let tools = segmented_width(&PDF_TOOLS.iter().map(|(label, _, _)| Segment::new(*label)).collect::<Vec<_>>());
        let left = tools + compact("Sign…", SIGN_WIDTH) + m::SPACING + 2.0 * m::TIGHT;
        let zoom = compact("−", ZOOM_BUTTON_WIDTH) + ZOOM_LABEL_WIDTH + compact("+", ZOOM_BUTTON_WIDTH) + 2.0 * m::TIGHT;
        let fixed = left + zoom + 4.0 * m::SPACING; // Both insets and the gaps to the info canvas.
        kept.set((language, fixed));
        fixed + page_width
    })
}

/// The labels that fit between Sign and zoom. Keep the current page
/// ahead of the read-only note, even when the note alone would fit.
fn pdf_info_fits(room: f32, page: f32, note: f32) -> (bool, bool) {
    (room >= page, room >= page + 2.0 * m::SPACING + note)
}

/// What a window asks of the app (through the proxy, to its looper).
enum ToHub {
    Copied {
        window: u64,
        id: u64,
        /// A Find field's context menu copies through the kit without
        /// sending the window a Copy command.
        clipboard_at_start: u64,
        result: Option<Result<olo_kit::ClipboardItem, edit::CopyError>>,
    },
    CopyChanged,
    /// A file to show in a window of its own (or its window forward).
    Open(PathBuf),
    /// A window shows this file now (another than it opened with).
    Showing(u64, PathBuf),
    Closed(u64),
    /// Open files, or the folders they are in, changed on disk.
    OnDisk(Vec<PathBuf>),
    /// A look following a file panel (`--follow`): the file to show now.
    LookAt(PathBuf),
    /// The panel put its look away, or has gone itself.
    LookOver,
    /// The signatures kept changed: every window's menus say them again.
    Signatures,
    /// Quit: Save All's act over every window.
    Quit,
    /// Save All's act, from a window, the question or a notice.
    Act(save_all::ActWord),
    /// A test's look at the hub, after everything sent to it so far.
    #[cfg(test)]
    Test(Box<dyn FnOnce(&mut Hub) + Send>),
}

#[derive(Clone, Copy)]
pub(crate) enum EditRequest {
    Video,
    Recording(olo_protocol::notifications::FileId),
}

impl EditRequest {
    fn check(self, path: &Path, metadata: &std::fs::Metadata) -> Result<(), String> {
        if let Self::Recording(receipt) = self
            && receipt != olo_protocol::notifications::FileId::of_meta(metadata)
        {
            return Err(olo_kit::tr!("“{}” changed outside this window.", file_name(path)));
        }
        Ok(())
    }
}

/// What a document's window is told: by its workers, and by the app.
pub(crate) enum DocMsg {
    /// What the PDF worker of a load (`Doc::load_id`) sent, and the name
    /// of the file it was loaded from.
    Pdf(u64, Arc<str>, Event),
    /// The file of a load (`Doc::load_id`), as it was found (None: it isn't there).
    Stat(u64, Option<(std::fs::Metadata, Item)>),
    Siblings(PathBuf, Vec<PathBuf>),
    Edit(u64, EditEvent),
    CopyFinished(u64, Option<edit::CopyError>),
    CopyChanged,
    OnDisk(Vec<PathBuf>),
    /// What the disk says of the file since it told of a change, for the
    /// load it was asked in: the file and what was known of it when it was
    /// asked, and what it is now (None: it isn't there).
    Now(u64, (PathBuf, Option<files::Identity>), Option<files::Identity>),
    /// The copy a look that only shows wrote of its file (Save As), for the
    /// load it was asked in: where to, and the file written, or why not.
    Written(u64, PathBuf, Result<files::Identity, String>),
    /// Another file in this window (a look's panel chose it), asking
    /// about unsaved changes first.
    LookAt(PathBuf),
    /// A look put away: closed, once a save under way is done.
    LookOver,
    /// A video trimmed (`Doc::trim_command`): where the trimmed copy
    /// went, or why not.
    Trimmed(u64, Result<PathBuf, String>),
    /// The video editor's (`video_edit`): a picture for its timeline
    /// (which, the scale it's made for, it), the waveform's peaks, how far
    /// an export is, and what it made (with the edits it made it of).
    EditPicture(u64, usize, f32, Arc<RenderImage>),
    EditPicturesFailed(u64, f32, String),
    EditPeaks(u64, f32, Result<Option<Vec<f32>>, String>),
    ExportProgress(u64, f32),
    Exported(u64, Result<(PathBuf, files::Identity), String>, video_edit::Edits),
    /// A file panel of this window's answered.
    Chosen(u64, Purpose, PathBuf, After),
    /// What Save All's act asks.
    Act(olo_kit::save_all::ToWindow<save_all::At, save_all::Plan>),
    /// Save All's act is over.
    ActOver,
    /// A file panel asked for an act's question was cancelled.
    PanelCancelled(u64, After),
    /// What a Save All row's export of the video editor's (which) made.
    RowExported(u64, save_all::RowEnd, video_edit::Edits),
    /// The video read for its editor, for the load it was asked in.
    VideoOpened(u64, Result<video_edit::Opened, String>),
    /// Opened again with `--edit`: its video's editor.
    EditVideo(EditRequest),
    /// The signatures changed.
    Signatures,
    /// Give a talk from the file (`--present`).
    Present(present::Start),
    /// What a talk's workers say, with its number.
    Talk(u64, present::Word),
    /// The slides written as a PDF where asked, or why not.
    SlidesWritten(present::Written),
    /// The file and any image data gathered for a drag.
    DragReady(Weak<()>, Option<olo_kit::OutgoingDrag>),
    /// The drag ended.
    Dragged,
}

enum Content {
    /// Waiting for the file's details.
    Loading,
    Pdf(Child<PdfView>),
    Other(Child<PreviewView>),
    Failed(String),
}

/// What to do once the document is saved (or its changes discarded).
#[derive(Clone, Debug, PartialEq)]
enum After {
    Nothing,
    Close,
    Open(PathBuf),
    /// Tell Save All's act (its question about this one window, Save).
    Act(olo_kit::save_all::Turn),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Purpose {
    Open,
    SaveAs,
    Export,
    /// A Markdown document's slides, or its slides and notes, as a PDF.
    Slides {
        notes: bool,
    },
}

/// Editing a picture: its steps, and the frame while cropping.
struct ImageEdit {
    editor: Editor,
    crop: Option<CropFrame>,
}

/// What every window of the app knows.
struct Shared {
    /// Started with `--look` (a file panel's Space): a look at a file,
    /// its own process, put away with Space or Escape, as Quick Look.
    look: bool,
    /// The look follows the panel that asked for it (`--follow`): the
    /// arrows ask it for the file before or after (`step -1`, `step 1` on
    /// stdout), and it says what to show (a path a line on stdin), so the
    /// look steps through the panel's list as the panel's selection does.
    follow: bool,
    /// The look only shows (`--view-only`): the file is a copy its app
    /// deletes, so an edit saved in it would be lost (`refused_in_a_look`).
    view_only: bool,
    copies: Arc<edit::Copies>,
    signatures: Mutex<Vec<Signature>>,
    video: Arc<Mutex<olo_protocol::VideoSettings>>,
    save_video: std::sync::mpsc::Sender<olo_protocol::VideoSettings>,
    /// An upgrade waits for unsaved windows and for workers that can
    /// outlive their windows.
    busy: Mutex<Activity>,
}

#[derive(Default)]
struct Activity {
    upgrading: bool,
    flags: Vec<Weak<AtomicBool>>,
}

impl Activity {
    fn flag(&mut self, initial: bool) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(initial));
        self.flags.retain(|b| b.strong_count() > 0);
        self.flags.push(Arc::downgrade(&flag));
        flag
    }
}

impl Shared {
    fn activity(&self) -> std::sync::MutexGuard<'_, Activity> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn upgrade_waits(&self) -> bool {
        self.activity().flags.iter().any(|b| b.upgrade().is_some_and(|b| b.load(Ordering::Relaxed)))
    }

    fn signatures(&self) -> std::sync::MutexGuard<'_, Vec<Signature>> {
        self.signatures.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sign_menu(&self, title: &str) -> Menu {
        let signatures = self.signatures();
        let mut sign = Menu::new(title.to_owned());
        for (k, s) in signatures.iter().enumerate() {
            sign = sign.item(signature::label(s, k), format!("sign:{k}"));
        }
        sign = sign.separator().item("New Signature…", "new-signature");
        if !signatures.is_empty() {
            let mut del = Menu::new("Delete Signature");
            for (k, s) in signatures.iter().enumerate() {
                del = del.item(signature::label(s, k), format!("unsign:{k}"));
            }
            sign = sign.submenu(del);
        }
        sign
    }
}

/// The commands a look that only shows refuses: what would change the file
/// it shows, open another, or hand on where it is.
fn refused_in_a_look(command: &str) -> bool {
    use olo_protocol::airplay::{MENU_COMMAND, SETTINGS_COMMAND};
    matches!(
        command,
        "open"
            | "save"
            | "revert"
            | "undo"
            | "redo"
            | "delete"
            | "rotate-left"
            | "rotate-right"
            | "flip-h"
            | "flip-v"
            | "crop"
            | "crop-cancel"
            | "resize"
            | "trim"
            | "trim-save"
            | "trim-cancel"
            | "tool-text"
            | "tool-draw"
            | "new-signature"
            | olo_kit::tracker::COMMAND
            | SETTINGS_COMMAND
    ) || ["edit-", "ink:", "sign:", "unsign:", MENU_COMMAND].iter().any(|kind| command.starts_with(kind))
}

/// The app's looper: the windows open and the files they show, followed
/// as they change on disk.
struct Hub {
    docs: Vec<Open>,
    shared: Arc<Shared>,
    /// The window a look opens over (`--over=HANDLE`, the file panel's,
    /// exported: xdg-foreign).
    over: Option<String>,
    /// The open files and their folders, followed as they change: a file
    /// another program changed is shown again unless it has changes here,
    /// and Previous / Next know new files.
    watch: Option<FileWatch>,
    next: u64,
    /// Save All's act over the windows (Quit, Close All).
    save_all: save_all::HubAct,
}

struct Open {
    id: u64,
    path: PathBuf,
    window: WindowHandle<Doc>,
}

/// Adding a watch can wait on a mount. The same worker owns and drops
/// the watch, and takes only the latest list of files when it returns.
struct FileWatch {
    worker: olo_kit::LooperHandle,
    files: olo_kit::app_kit::Latest<BTreeSet<PathBuf>>,
}

impl FileWatch {
    fn new() -> Self {
        Self { worker: olo_kit::app_kit::Looper::spawn("viewer-watch", |_| {}), files: Default::default() }
    }

    fn follow(&self, files: BTreeSet<PathBuf>) {
        self.files.put(&self.worker, files, |worker, files| {
            let mut paths = files.clone();
            paths.extend(files.iter().filter_map(|p| p.parent().map(Path::to_path_buf)));
            // Watch tests pause on the folder. Leave a pause on the file
            // for the worker that checks which recording it opened.
            #[cfg(test)]
            for path in paths.difference(&files) {
                key_tests::answers(path);
            }
            if let Some(watch) = worker.state::<olo_kit::watch::Watch>() {
                watch.set(paths);
            } else if let Some(watch) = olo_kit::watch::watch(paths, |changed| to_hub(ToHub::OnDisk(changed.to_vec()))) {
                worker.set_state(watch);
            }
            // Check for a replacement between opening the file (or Save
            // As) and installing its watch.
            let added: Vec<_> = match worker.state::<BTreeSet<PathBuf>>() {
                Some(previous) => files.difference(previous).cloned().collect(),
                None => files.iter().cloned().collect(),
            };
            worker.set_state(files);
            if !added.is_empty() {
                to_hub(ToHub::OnDisk(added));
            }
        });
    }
}

impl Drop for FileWatch {
    fn drop(&mut self) {
        self.worker.quit();
    }
}

/// The compositor can still be answering F when the user presses
/// Escape. Keep only the last choice until that answer arrives.
struct FullScreenRequest {
    sent: bool,
    wanted: bool,
    timeout: olo_kit::TimerId,
}

struct Doc {
    id: u64,
    shared: Arc<Shared>,
    /// Unsaved or being saved. An upgrade checks this between draws.
    busy_said: Arc<AtomicBool>,
    copying: Option<u64>,
    /// Only the press that asked for the picture can start its drag.
    dragging: Option<Arc<()>>,
    close_after_copy: bool,
    path: PathBuf,
    content: Content,
    /// The files beside it, for Previous / Next.
    siblings: Vec<PathBuf>,
    title: String,
    sized: bool,
    writing: Option<PendingSave>,
    write_queue: VecDeque<QueuedWrite>,
    leave_after_writes: Option<PendingDeparture>,
    save_question: Option<SaveQuestion>,
    next_save_question: u64,
    /// The Save As panel the act's question opened, while it may be up.
    act_panel: Option<olo_kit::WindowHandle<file_panel::PanelView>>,
    /// Save As and Export belong to this document. Close them when
    /// the window closes or moves on to a different document.
    panels: Vec<(Purpose, olo_kit::WindowHandle<file_panel::PanelView>)>,
    pad: Option<LocalWindow<Pad>>,
    resize: Option<LocalWindow<Resize>>,
    /// The file as it was when it was last loaded, where what shows it
    /// doesn't say which it read ([`Doc::shown_file`]).
    loaded_as: Option<files::Identity>,
    /// The same lookup as loaded_as. Only use this for a preview whose
    /// decoder confirms that it read that file.
    loaded_id: Option<FileId>,
    /// The recording selected in Screenshot. Keep checking it if the
    /// directory changes or this window returns after an upgrade.
    recording: Option<FileId>,
    /// The file is being looked at on a thread, for a load ([`Doc::found`])
    /// or as the disk told of a change to it ([`Doc::is_now`]), and whether
    /// it has told of another since.
    looking: Option<bool>,
    /// Another program changed the file while it was busy here ([`Doc::busy`]): asked about
    /// again once it isn't ([`Doc::settled`]).
    missed: bool,
    /// Save All's act counted it exporting with this editor, and waits to
    /// hear that export has ended (`act_export_done`) or the editor gone.
    act_waits: Option<u64>,
    /// Where the window was when Viewer agreed to end the session.
    act_watch: Option<save_all::At>,
    saved_revision: u64,
    /// The screen is kept awake (a video is playing).
    awake: bool,
    /// The window is full screen (as last drawn): its menu bar hidden,
    /// a picture or a video all there is.
    fullscreen: bool,
    full_screen_request: Option<FullScreenRequest>,
    /// Presentation: still a window, with nothing in it but what it
    /// shows (no menu bar, no tool bar), for sharing the window as it is
    /// (in a call, on a television). A PDF is then a page at a time, as
    /// full screen.
    presenting: bool,
    /// The window's size before Presentation took it to its page's shape.
    before_presenting: Option<olo_kit::Size<Pixels>>,
    /// The talk being given from the file (`present`), and what tells one
    /// talk's workers from another's.
    talk: Option<present::Talk>,
    next_talk: u64,
    /// The unattended talk to begin once the file is there and can be read.
    waits_for_file: Option<present::Waiting>,
    /// The page a PDF opens on (the one it showed before an upgrade in
    /// place), for the first file this window loads.
    start_page: usize,
    /// Which file load owns the current workers.
    load_id: u64,
    /// What the window draws in (asked for as what it shows needs).
    gamut: Gamut,
    edit: Option<ImageEdit>,
    /// The file as last opened or saved here (when it was written, how
    /// long), to tell another program's change from our own save.
    on_disk: Option<files::Identity>,
    focus: FocusHandle,
    /// A press on the picture while cropping, and whether it has dragged.
    crop_press: Option<bool>,
    /// While a worker writes a trimmed copy, this flag stops it.
    trimming: Option<Arc<AtomicBool>>,
    /// A video being edited (`video_edit`).
    video_edit: Option<video_edit::VideoEdit>,
    /// Keep the player size until the timeline closes, even if Done
    /// runs while the compositor holds the window in a tile.
    timeline_size: Option<video_edit::TimelineSize>,
    next_video_edit: u64,
    /// Its video being read for an editor (`start_video_edit`).
    opening_video: bool,
    /// Opened to be edited (`--edit`): the editor as soon as it shows.
    pending_edit: Option<EditRequest>,
    /// How fast its sound or video plays (View ▸ Playback Speed): kept
    /// as it goes to the file before or after, and over an upgrade.
    speed: f64,
    /// What Save All asked of it and isn't done.
    act: Option<save_all::ActHere>,
    /// The act's count, asked while a write or a copy was under way:
    /// answered once the window is idle (`Doc::act_idle`). Kept apart from
    /// `act`, so a row being written keeps its report.
    count_owed: Option<olo_kit::save_all::Turn>,
    /// The file as its edits were read from it or it was last written
    /// here. A save in place may replace only that file.
    read_as: Option<files::Identity>,
}

struct PendingSave {
    id: u64,
    target: SaveTarget,
}

struct QueuedWrite {
    target: SaveTarget,
    edits: SaveEdits,
}

enum SaveTarget {
    InPlace,
    SaveAs(PathBuf),
    Flatten(PathBuf),
    /// Save As in a look that only shows: a file beside what it shows,
    /// which it goes on showing.
    Copy(PathBuf),
    /// A Save All row's: in place, or to the new file the window then
    /// shows.
    Row,
}

impl SaveTarget {
    fn path<'a>(&'a self, current: &'a Path) -> &'a Path {
        match self {
            Self::InPlace | Self::Row => current,
            Self::SaveAs(path) | Self::Flatten(path) | Self::Copy(path) => path,
        }
    }
}

enum SaveEdits {
    Picture(Vec<Op>),
    Pdf(pdfdoc::Model),
    /// The file's own bytes (`Doc::as_it_is`).
    AsItIs,
}

/// The id of a file copied as it is (`SaveEdits::AsItIs`): no worker's, which
/// count from 0.
const AS_IT_IS: u64 = u64::MAX;

struct SaveQuestion {
    id: u64,
    window: LocalWindow<Alert>,
    after: After,
    revision: QuestionRevision,
}

struct PendingDeparture {
    after: After,
    discard: Option<QuestionRevision>,
}

struct QuestionRevision {
    saved_revision: u64,
    edits: QuestionEdits,
}

enum QuestionEdits {
    Picture(Vec<Op>),
    Pdf(pdfview::QuestionEdits),
}

/// The files open, kept for an upgrade.
#[derive(Serialize, Deserialize)]
struct Saved {
    files: Vec<PathBuf>,
    /// Each file's playback speed (1 for one that plays nothing).
    #[serde(default)]
    speeds: Vec<f64>,
    /// How each was being shown (a PDF's page, Presentation).
    #[serde(default)]
    shown: Vec<Shown>,
}

/// How a window was showing its file: a PDF's page, and Presentation
/// (with the size its window had before, to go back to).
#[derive(Serialize, Deserialize, Clone, Default)]
struct Shown {
    #[serde(default)]
    page: usize,
    #[serde(default)]
    presenting: bool,
    #[serde(default)]
    before: Option<(f32, f32)>,
    /// The size its window had (what it shows, in points), to come back
    /// at: a window opened anew is sized to its document, one brought
    /// back keeps the size it was given. (Found 2026-11-17: after a
    /// reload in place every window went back to its document's size.)
    #[serde(default)]
    size: Option<(f32, f32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recording: Option<SavedRecording>,
    /// The talk being given from it.
    #[serde(default)]
    talk: Option<present::Saved>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
struct SavedRecording {
    id: FileId,
    edit: bool,
}

/// What one window keeps (`View::save_state`).
#[derive(Serialize, Deserialize)]
struct SavedDoc {
    file: PathBuf,
    speed: f64,
    #[serde(default)]
    shown: Shown,
}

fn is_pdf(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// The least a document's window is (its content): a PDF's wider, for
/// its tool bar.
fn least_size(_path: &Path) -> (f32, f32) {
    // (One for every document a window shows: Go to the next file shows it
    // in the same window, whose least is fixed as it opens; a picture's
    // after a PDF's was asked for under the PDF's, and a PDF's toolbar
    // could be squeezed to a picture's: review, 2026-11-28.)
    (pdfview::MIN_WIDTH.max(360.0), 220.0)
}

/// `size` no smaller than `least`: what a window asks to be (as it opens,
/// to suit its picture) never under the least it says it has. A small
/// picture's window was 320 across under a least of 360 (QA, 2026-11-28).
fn at_least(size: (f32, f32), least: (f32, f32)) -> (f32, f32) {
    (size.0.max(least.0), size.1.max(least.1))
}

/// Of the file at `path`, asked on a thread as [`look_at`] is.
fn stamp(path: &Path) -> Option<files::Identity> {
    #[cfg(test)]
    key_tests::answers(path);
    std::fs::metadata(path).ok().map(|meta| files::Identity::of(&meta))
}

/// Of a file as a save here wrote it.
fn stamp_of_saved(file: files::Identity) -> (std::time::SystemTime, u64) {
    let (secs, nanos) = file.written;
    let since = std::time::Duration::new(secs.try_into().unwrap_or(0), nanos.try_into().unwrap_or(0));
    (std::time::UNIX_EPOCH + since, file.size)
}

/// The file at `path` for a load, on its thread: a disk may be long in
/// saying, or never say.
fn look_at(path: &Path) -> Option<(std::fs::Metadata, Item)> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(test)]
    key_tests::answers(path);
    let item = Item::of(path, &meta);
    Some((meta, item))
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// A worker can look up the folder or disk named by a save error.
fn save_reason(to: &Path, why: &SaveWhy) -> String {
    match why {
        SaveWhy::Io(at, error) => olo_kit::widgets::FailureWords::file_error(to, at, error),
        _ => why.to_string(),
    }
}

fn save_alert(name: &str, reason: &str) -> String {
    let title = olo_kit::tr!("“{}” couldn’t be saved.", style::one_line(name));
    format!("{title}\n\n{reason}")
}

/// A save another file came in on as it went (`SaveWhy::Unfinished`),
/// said so the person can find what is left: `name` is the file's,
/// `displaced` the hidden name the undo left, and `elsewhere` the folder
/// that is in when a link at the name led out of the file's own.
fn unfinished(name: &str, displaced: &std::ffi::OsStr, back: bool, elsewhere: Option<&Path>) -> String {
    let displaced = displaced.to_string_lossy();
    match (back, elsewhere.map(olo_kit::go_to::shown)) {
        (false, None) => olo_kit::tr!("“{}” changed while it was being saved, and Viewer couldn’t return the file to that name. What was there is now named “{}” in the same folder.", name, displaced),
        (false, Some(folder)) => {
            olo_kit::tr!("“{}” changed while it was being saved, and Viewer couldn’t return the file to that name. What was there is now named “{}” in “{}”.", name, displaced, folder)
        }
        (true, None) => olo_kit::tr!(
            "“{}” changed while it was being saved, so your changes weren’t saved. What was there is back under that name. A file left over from the save, which may hold another program’s changes, is now named “{}” in the same folder.",
            name,
            displaced
        ),
        (true, Some(folder)) => olo_kit::tr!(
            "“{}” changed while it was being saved, so your changes weren’t saved. What was there is back under that name. A file left over from the save, which may hold another program’s changes, is now named “{}” in “{}”.",
            name,
            displaced,
            folder
        ),
    }
}

/// A save refused because the folder of `to` can make no new file
/// without the risk of replacing another, said as Save All says it.
fn no_safe_new_file(to: &Path) -> String {
    let folder = to.parent().map(file_name).unwrap_or_default();
    olo_kit::tr!("New files can’t be saved in “{}” without the risk of replacing another file.", folder)
}

/// The files Viewer can step to, plus the current name even if the
/// file moved or the person opened a folder directly. The arrows can
/// still step from that position in the list.
fn list_siblings(path: &Path) -> Vec<PathBuf> {
    let Some(dir) = path.parent() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        .map(|e| e.path())
        .filter(|p| p != path)
        .filter(|p| !matches!(files::kind_for(p, false, 0o644), Kind::Folder | Kind::Executable | Kind::Application))
        .chain(std::iter::once(path.to_owned()))
        .collect();
    v.sort_by_key(|p| file_name(p).to_lowercase());
    v
}

/// The screen's size the window is on (points), for sizing it to what
/// it shows.
fn screen_of(cx: &WindowCx) -> Option<(f32, f32)> {
    let size = |b: &Bounds<Pixels>| (f32::from(b.size.width), f32::from(b.size.height));
    cx.display_bounds().map(|b| size(&b)).or_else(screen)
}

/// The smallest screen (a window not on one yet could open on any).
pub(crate) fn screen() -> Option<(f32, f32)> {
    olo_kit::displays().iter().map(|b| (f32::from(b.size.width), f32::from(b.size.height))).min_by(|a, b| (a.0 * a.1).total_cmp(&(b.0 * b.1)))
}

/// A number for each thing previewed (what loads for one before isn't
/// taken for the next).
fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn to_hub(message: ToHub) {
    olo_kit::proxy().send(message);
}

/// What the PDF worker of load `load`, reading `path`, sends its document:
/// each event with its load and the name of the file the worker reads.
/// A Save As it adopts is that file from then on, as the document takes
/// it (`Doc::pdf_event`). Named as the worker sends, in its order, so a
/// write that fails after an adoption names the adopted file, however
/// late the document hears of either.
fn pdf_messages(doc: olo_kit::Messenger<DocMsg>, load: u64, path: &Path) -> impl Fn(Event) + Send + use<> {
    let name = std::cell::RefCell::new(Arc::<str>::from(file_name(path)));
    move |ev| {
        if let Event::Saved { to: saved_as, adopted: Some(_), .. } = &ev {
            *name.borrow_mut() = file_name(saved_as).into();
        }
        doc.send(DocMsg::Pdf(load, name.borrow().clone(), ev));
    }
}

impl Hub {
    /// `path` in a window of its own (`edit`: its video's editor;
    /// `speed`: how fast it plays, kept over an upgrade), or its window
    /// brought forward.
    fn open_file(&mut self, path: PathBuf, edit: bool, speed: Option<f64>) {
        self.open_file_as(path, edit.then_some(EditRequest::Video), speed, Shown::default());
    }

    /// A talk from the file at `path`, as a command line asked for one.
    fn give_talk(&self, path: &Path, start: Option<&present::Start>) {
        if let Some(start) = start
            && let Some(doc) = self.docs.iter().find(|d| d.path == path)
        {
            doc.window.messenger().send(DocMsg::Present(start.clone()));
        }
    }

    /// [`Self::open_file`], shown as it was (after an upgrade in place).
    fn open_file_as(&mut self, path: PathBuf, edit: Option<EditRequest>, speed: Option<f64>, shown: Shown) {
        self.open_file_at(path, edit, speed, shown, None);
    }

    fn open_file_at(&mut self, path: PathBuf, edit: Option<EditRequest>, speed: Option<f64>, shown: Shown, place: Option<olo_kit::RaisePlace>) {
        self.docs.retain(|d| d.window.is_open());
        let edit = shown.recording.filter(|r| r.edit).map(|r| EditRequest::Recording(r.id)).or(edit);
        if let Some(doc) = self.docs.iter().find(|d| d.path == path) {
            if let Some(request) = shown.recording.filter(|r| !r.edit) {
                doc.window.update(move |d, cx| {
                    if d.path != path {
                        return;
                    }
                    let displayed = matches!(&d.content, Content::Other(p) if d.loaded_as.is_some() && p.read(cx).shown_file() == d.loaded_as);
                    if displayed && d.loaded_id == Some(request.id) {
                        d.recording = Some(request.id);
                        cx.activate_window();
                    } else {
                        d.error(olo_kit::tr!("“{}” changed outside this window.", file_name(&path)), cx);
                    }
                });
                return;
            }
            if let Some(place) = place {
                place.add(&doc.window);
            } else {
                olo_kit::raise(Some(&doc.window));
            }
            if let Some(edit) = edit {
                doc.window.messenger().send(DocMsg::EditVideo(edit));
            }
            return;
        }
        let title = file_name(&path);
        let least = least_size(&path);
        // Older versions saved the buffer dimensions divided by the display scale.
        let (w, h) = shown.size.unwrap_or((720.0, 560.0));
        let (w, h) = at_least((w.round(), h.round()), least);
        let mut options = WindowOptions::new(title, w, h).min_size(least.0, least.1);
        if let Some(place) = place {
            options = options.raised_at(place);
        }
        // A look floats over the panel that asked, as Quick Look does:
        // never a tile or a tab.
        if self.shared.look {
            options = options.dialog();
            if let Some(handle) = &self.over {
                options = options.foreign_parent(handle.clone());
            }
        }
        self.next += 1;
        let (id, shared, opened) = (self.next, self.shared.clone(), path.clone());
        let window = olo_kit::open_window(options, move |cx| Doc::new(id, shared, opened, edit, speed.unwrap_or(1.0), shown, cx));
        self.docs.push(Open { id, path, window });
        self.follow_files();
        self.act_opened(id);
    }

    /// Follow the open files and their folders (as they are now).
    fn follow_files(&mut self) {
        self.watch.get_or_insert_with(FileWatch::new).follow(self.docs.iter().map(|d| d.path.clone()).collect());
    }

    /// Open…, with no document to ask from (started with no file): the
    /// app ends with the panel if nothing is chosen.
    fn open_panel(&self) {
        let dir = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
        file_panel::show("Open", FilePanel::open(dir), |answer| {
            if let PanelResult::Chosen(path) = answer.result {
                to_hub(ToHub::Open(path));
            }
        });
    }

    /// The files named on the command line Viewer started with, named
    /// whole from the folder it started in.
    fn open_from_command_line(&mut self, args: &[String]) {
        self.handle_args(args, std::env::current_dir().ok().as_deref());
    }

    fn handle_args(&mut self, args: &[String], cwd: Option<&Path>) {
        if self.show_saved_args(args) {
            return;
        }
        // One receipt belongs to one absolute path, including when a
        // running Viewer receives the request from another process.
        if args.iter().any(|a| a.starts_with("--saved-recording")) {
            let _hold = olo_kit::expect_window();
            if let [flag, receipt, path] = args
                && matches!(flag.as_str(), "--edit" | "--play")
                && Path::new(path).is_absolute()
                && let Some(id) = receipt.strip_prefix("--saved-recording=").and_then(FileId::parse)
            {
                let recording = Some(SavedRecording { id, edit: flag == "--edit" });
                self.open_file_as(path.into(), None, None, Shown { recording, ..Shown::default() });
            }
            return;
        }
        // `--edit`: a video opened in its editor (Screenshot's card's Edit).
        let edit = args.iter().any(|a| a == "--edit");
        // `--present`: a talk given from it, from a slide and on a display
        // if they are named.
        let (files, present) = present::asked_for(args);
        let mut files = files.into_iter().map(|a| {
            let p = PathBuf::from(a);
            match (p.is_absolute(), cwd) {
                (false, Some(cwd)) => cwd.join(p),
                _ => p,
            }
        });
        let Some(first) = files.next() else {
            self.docs.retain(|d| d.window.is_open());
            if self.docs.is_empty() {
                self.open_panel();
            }
            return;
        };
        let mut rest = files.peekable();
        if rest.peek().is_none() && self.docs.is_empty() {
            self.open_file(first.clone(), edit, None);
            return self.give_talk(&first, present.as_ref());
        }
        // Keep first-seen order for Save All. Quick Look names its
        // selection last, so reserve places from the end. A later launch
        // with one file can also supersede a batch still opening.
        let paths = std::iter::once(first).chain(rest).collect::<Vec<_>>();
        let mut group = olo_kit::RaiseGroup::new();
        let mut places = std::collections::BTreeMap::new();
        for path in paths.iter().rev() {
            places.entry(path).or_insert_with(|| (!group.is_full()).then(|| group.place()));
        }
        for path in &paths {
            if let Some(place) = places.remove(path) {
                self.open_file_at(path.clone(), edit.then_some(EditRequest::Video), None, Shown::default(), place);
                self.give_talk(path, present.as_ref());
            }
        }
    }

    fn tell_all(&mut self, message: impl Fn() -> DocMsg) {
        self.docs.retain(|d| d.window.is_open());
        for d in &self.docs {
            d.window.messenger().send(message());
        }
    }

    fn message(&mut self, message: Box<dyn std::any::Any + Send>) {
        let message = match message.downcast::<Launch>() {
            Ok(launch) => return self.handle_args(&launch.args, launch.cwd.as_deref()),
            Err(m) => m,
        };
        let Ok(msg) = message.downcast::<ToHub>() else { return };
        match *msg {
            ToHub::CopyChanged => self.tell_all(|| DocMsg::CopyChanged),
            ToHub::Copied { window, id, clipboard_at_start, result } => {
                // Write before releasing a pending close. The kit keeps
                // serving our clipboard after the last window closes.
                let mut error = None;
                if self.shared.copies.current(id)
                    && olo_kit::clipboard::copies() == clipboard_at_start
                    && let Some(result) = result
                {
                    match result {
                        Ok(item) => olo_kit::clipboard::write(item),
                        Err(e) => error = Some(e),
                    }
                }
                if let Some(d) = self.docs.iter().find(|d| d.id == window) {
                    d.window.messenger().send(DocMsg::CopyFinished(id, error));
                }
            }
            ToHub::Open(path) => self.open_file(path, false, None),
            ToHub::Showing(id, path) => {
                if let Some(d) = self.docs.iter_mut().find(|d| d.id == id) {
                    d.path = path;
                }
                self.follow_files();
            }
            ToHub::Closed(id) => {
                self.docs.retain(|d| d.id != id);
                self.follow_files();
                self.act_closed(id);
            }
            ToHub::OnDisk(paths) => self.tell_all(|| DocMsg::OnDisk(paths.clone())),
            // The look's one window, on the file the panel has selected now.
            ToHub::LookAt(path) => {
                if let Some(d) = self.docs.first() {
                    d.window.messenger().send(DocMsg::LookAt(path));
                }
            }
            // (Closed as the person would: a save under way is done first.)
            ToHub::LookOver => match self.docs.first() {
                Some(d) => drop(d.window.messenger().send(DocMsg::LookOver)),
                None => olo_kit::close_all_and_quit(),
            },
            ToHub::Signatures => self.tell_all(|| DocMsg::Signatures),
            ToHub::Quit => self.start_act(None),
            ToHub::Act(word) => self.act_word(word),
            #[cfg(test)]
            ToHub::Test(f) => f(self),
        }
    }
}

impl Doc {
    fn new(id: u64, shared: Arc<Shared>, path: PathBuf, edit: Option<EditRequest>, speed: f64, shown: Shown, cx: &mut Cx<Self>) -> Doc {
        let busy_said = shared.activity().flag(false);
        let mut doc = Doc {
            id,
            shared,
            busy_said,
            copying: None,
            dragging: None,
            close_after_copy: false,
            path: path.clone(),
            content: Content::Loading,
            siblings: Vec::new(),
            title: String::new(),
            sized: false,
            writing: None,
            write_queue: VecDeque::new(),
            leave_after_writes: None,
            save_question: None,
            next_save_question: 0,
            act_panel: None,
            panels: Vec::new(),
            pad: None,
            resize: None,
            loaded_as: None,
            loaded_id: None,
            recording: shown.recording.map(|r| r.id),
            looking: None,
            missed: false,
            act_waits: None,
            act_watch: None,
            saved_revision: 0,
            awake: false,
            fullscreen: false,
            full_screen_request: None,
            presenting: shown.presenting,
            before_presenting: shown.before.map(|(w, h)| size(px(w.round()), px(h.round()))),
            talk: None,
            next_talk: 0,
            waits_for_file: None,
            start_page: shown.page,
            load_id: 0,
            gamut: Gamut::Srgb,
            edit: None,
            trimming: None,
            video_edit: None,
            timeline_size: None,
            next_video_edit: 0,
            opening_video: false,
            pending_edit: edit,
            speed,
            on_disk: None,
            focus: FocusHandle::new(),
            crop_press: None,
            act: None,
            count_owed: None,
            read_as: None,
        };
        doc.load(path, cx);
        // (Brought back at the size it had: not sized to its document.)
        doc.sized = shown.size.is_some();
        // (And the talk given from it goes on, at its slide.)
        if let Some(back) = shown.talk {
            doc.present(present::Start { unattended: back.unattended, back: Some(back), ..Default::default() }, cx);
        }
        doc
    }

    /// (Re)load `path` into this window.
    fn load(&mut self, path: PathBuf, cx: &mut Cx<Self>) {
        // (The next file plays at the speed this one did.)
        if let Content::Other(p) = &self.content {
            self.speed = p.read(cx).chosen_rate();
        }
        self.dragging = None;
        if self.shared.follow
            && let Some(path) = path.to_str().filter(|s| !s.contains(['\n', '\r']))
        {
            tell_panel(format!("showing {path}"));
        }
        (self.on_disk, self.loaded_as, self.looking, self.missed) = (None, None, Some(false), false);
        self.read_as = None;
        self.loaded_id = None;
        self.act_document_changed(cx);
        if path != self.path {
            // Keep the return size while presenting successive PDFs.
            // A deferred restore belongs to the previous document.
            if !self.presenting || !is_pdf(&path) {
                self.before_presenting = None;
            }
            self.recording = None;
            self.pending_edit = None;
            self.close_after_copy = false;
            self.end_talk(cx);
        }
        self.path = path.clone();
        self.talk_file_changed(cx);
        self.sized = false;
        self.edit = None;
        self.timeline_size = None;
        self.retire_video_editor(cx);
        self.retire_trim();
        self.writing = None;
        self.write_queue.clear();
        self.leave_after_writes = None;
        self.close_panels(cx);
        self.title = file_name(&path);
        cx.set_window_title(self.title.clone());
        agent::set_path(cx, Some(path.clone()));
        // (sRGB again till a wide photo shows.)
        self.draw_in(Gamut::Srgb, false, cx);
        let to = cx.messenger();
        // (Each load its own: a late page, failure or opening from the
        // last file's worker never reaches this one's view.)
        self.load_id += 1;
        self.opening_video = false;
        if is_pdf(&path) && self.recording.is_none() && !matches!(self.pending_edit, Some(EditRequest::Recording(_))) {
            let tx = pdfwork::start(path.clone(), pdf_messages(to.clone(), self.load_id, &path));
            // (The page it was on before an upgrade in place, once.)
            let page = std::mem::take(&mut self.start_page);
            let view_only = self.shared.view_only;
            let pdf = cx.new_view(|_| PdfView::new(tx).starting_at(page).view_only(view_only));
            // (The tool bar says its page and zoom.)
            cx.subscribe(&pdf, |_: &mut Doc, _: &pdfview::Changed, cx| cx.invalidate());
            self.content = Content::Pdf(pdf);
        } else {
            self.content = Content::Loading;
            let (p, sending, load) = (path.clone(), to.clone(), self.load_id);
            std::thread::spawn(move || sending.send(DocMsg::Stat(load, look_at(&p))));
        }
        std::thread::spawn(move || {
            let s = list_siblings(&path);
            to.send(DocMsg::Siblings(path, s));
        });
        cx.invalidate();
        // (A count the act was owed, now that nothing is being written.)
        self.act_idle(cx);
    }

    /// Draw the window in `gamut` from now on (Display P3 while it shows
    /// a photo wider than sRGB, else sRGB; `only_on_hdr`: only on a
    /// display whose HDR is on). Whether it does.
    fn draw_in(&mut self, gamut: Gamut, only_on_hdr: bool, cx: &mut Cx<Self>) -> bool {
        if self.gamut == gamut {
            return true;
        }
        let drawn = cx.set_gamut(gamut, only_on_hdr);
        if drawn {
            self.gamut = gamut;
        }
        drawn
    }

    /// The window drawn for what its preview shows: for a picture in
    /// `gamut`; and with `hdr_video` (a preview playing HDR video), in
    /// HDR10 when the window is on a display whose HDR is on and can draw
    /// in it, the video's pictures then HDR10's; else as the picture is
    /// (P3 for a wide one), the video's mapped for SDR.
    fn set_video_gamut(&mut self, gamut: Gamut, hdr_video: bool, cx: &mut Cx<Self>) {
        let hdr = hdr_video && self.draw_in(Gamut::Hdr10, true, cx);
        if hdr_video && let Content::Other(p) = &self.content {
            p.read(cx).draw_video_hdr(hdr);
        }
        if !hdr {
            // (Wide still: an HDR video's pictures are BT.2020's.)
            let gamut = if hdr_video || gamut == Gamut::Hdr10 { Gamut::DisplayP3 } else { gamut };
            self.draw_in(gamut, false, cx);
        }
    }

    /// The file being loaded, as the thread that looked at it says it is
    /// (None: it isn't there), before anything of it is read. What the
    /// disk told of it meanwhile is heard again now.
    fn found(&mut self, meta: Option<&std::fs::Metadata>, cx: &mut Cx<Self>) {
        self.on_disk = meta.map(files::Identity::of);
        self.loaded_as = meta.filter(|meta| meta.is_file()).map(files::Identity::of);
        self.loaded_id = meta.filter(|meta| meta.is_file()).map(FileId::of_meta);
        if self.looking.take() == Some(true) {
            cx.send(DocMsg::OnDisk(vec![self.path.clone()]));
        }
    }

    fn stat(&mut self, item: Option<Item>, cx: &mut Cx<Self>) {
        match item {
            Some(item) => {
                let (speed, generation) = (self.speed, next_generation());
                // (A presentation: the slide it was at before an upgrade
                // in place, once.)
                let page = std::mem::take(&mut self.start_page);
                let (focus, view_only) = (self.focus.clone(), self.shared.view_only);
                let recording = self.recording.map(EditRequest::Recording).or(self.pending_edit);
                let preview = cx.new_view(|cx| {
                    let mut p = if let Some(request @ EditRequest::Recording(_)) = recording {
                        let path = item.path.clone();
                        PreviewView::recording(item, generation, move |meta| request.check(&path, meta), cx)
                    } else {
                        PreviewView::new(item, generation, true, cx)
                    };
                    p.start_at_page(page);
                    if !view_only {
                        p.offer_reveal();
                    }
                    p.set_playback_rate(speed, cx);
                    // (A field in it gives the keyboard back to the document.)
                    p.keyboard_home(focus, cx);
                    p
                });
                cx.subscribe(&preview, |d: &mut Doc, e: &PreviewEvent, cx| d.preview_event(e, cx));
                // Dragging the picture out where it doesn't pan: the file.
                // (Not a copy that goes away: what took it would lose it.)
                if !view_only {
                    let (doc, image) = (cx.view_ref(), preview.read(cx).image_view().downgrade());
                    image.update(cx, move |v, _| v.on_drag_out(move |cx| doc.update(cx, |d, cx| d.drag_out(cx))));
                }
                self.content = Content::Other(preview);
            }
            None => self.content = Content::Failed(olo_kit::tr!("“{}” can’t be found.", file_name(&self.path))),
        }
        cx.invalidate();
    }

    /// What the preview told.
    fn preview_event(&mut self, e: &PreviewEvent, cx: &mut Cx<Self>) {
        // Each picture of a video: only the editor follows (its playhead,
        // and what's cut passed over).
        if *e == PreviewEvent::Played {
            return self.skip_cuts(cx);
        }
        let Content::Other(prev) = &self.content else { return };
        // A photo wider than sRGB shown whole: the window draws in
        // Display P3 while it shows one (`Gamut`). A video wider than
        // sRGB (BT.2020, P3) too, from its first picture; an HDR one in
        // HDR10 on a display whose HDR is on.
        if matches!(*e, PreviewEvent::Shown | PreviewEvent::Gamut) {
            let (gamut, hdr) = {
                let p = prev.read(cx);
                (p.gamut(cx), p.video_is_hdr())
            };
            self.set_video_gamut(gamut, hdr, cx);
        }
        if *e == PreviewEvent::Shown && !self.sized {
            self.sized = true;
            self.resize_to(cx);
        }
        // Opened to be edited (`--edit`): the editor, once the video
        // shows.
        let Content::Other(prev) = &self.content else { return };
        if *e == PreviewEvent::Shown && prev.read(cx).is_video() && let Some(request) = self.pending_edit.take() {
            self.edit_video_for(request, cx);
        }
        cx.invalidate();
    }

    /// The picture dragged out of the window: the file.
    fn drag_out(&mut self, cx: &mut Cx<Self>) {
        let cropping = self.edit.as_ref().is_some_and(|e| e.crop.is_some());
        if !cropping {
            let (path, shown) = (self.path.clone(), self.shown_file(cx));
            let press = Arc::downgrade(self.dragging.insert(Arc::new(())));
            cx.work(
                move || {
                    let drag = file_drag(&path, shown, &press);
                    (press, drag)
                },
                |(press, drag)| DocMsg::DragReady(press, drag),
            );
            cx.invalidate();
        }
    }

    /// The window's size for what the preview shows, within its screen.
    fn resize_to(&self, cx: &mut Cx<Self>) {
        let Content::Other(prev) = &self.content else { return };
        let s = screen_of(cx).map(|(w, h)| (w as u32, h as u32));
        // (A look fits what it shows: no taller than the Frame allows.)
        let tallest = self.shared.look.then(olo_kit::screen_room);
        let (w, h) = prev.read(cx).ideal_size(s, olo_kit::menu::BAR_HEIGHT, tallest);
        let (w, h) = at_least((w as f32, h as f32), least_size(&self.path));
        cx.resize_window(size(px(w), px(h)));
    }

    fn pdf_event(&mut self, mut ev: Event, cx: &mut Cx<Self>) {
        if !matches!(self.content, Content::Pdf(_)) || matches!(&ev, Event::Saved { id, .. } | Event::SaveFailed { id, .. } if !self.is_current_write(*id)) {
            return;
        }
        let mut error = None;
        let mut saved = None;
        let mut failed = None;
        let destination = self.writing.as_ref().map_or(self.path.as_path(), |save| save.target.path(&self.path));
        match &mut ev {
            Event::Found(meta) => return self.found(Some(meta), cx),
            Event::Failed(e) => {
                error = Some(e.clone());
                // (Not found by the load either.)
                if self.looking.is_some() && self.on_disk.is_none() {
                    self.found(None, cx);
                }
            }
            Event::Opened { source, .. } => self.read_as = *source,
            // (A Save All row's failure is said in the question's report.)
            Event::SaveFailed { id, reason, why } if self.row_write(*id) => {
                self.row_failed(why.take(), reason.clone());
                failed = Some(*id);
            }
            Event::SaveFailed { id, why: Some(SaveWhy::Changed), .. } => {
                error = Some(olo_kit::tr!("“{}” changed outside this window.", file_name(destination)));
                failed = Some(*id);
            }
            Event::SaveFailed { id, why: Some(SaveWhy::NoSafeWay), .. } => {
                error = Some(no_safe_new_file(destination));
                failed = Some(*id);
            }
            Event::SaveFailed { id, why: Some(SaveWhy::Unfinished { displaced, back, elsewhere }), .. } => {
                error = Some(unfinished(&file_name(destination), displaced, *back, elsewhere.as_deref()));
                failed = Some(*id);
            }
            Event::SaveFailed { id, reason, .. } => {
                error = Some(save_alert(&file_name(destination), reason));
                failed = Some(*id);
            }
            Event::Saved { id, to, adopted, identity } => saved = Some((*id, to.clone(), adopted.is_some(), *identity)),
            _ => {}
        }
        let Content::Pdf(v) = &self.content else { return };
        let opened = v.update(cx, |v, cx| v.event(ev, cx));
        // Presentation sizes the page without the toolbars. Leave that
        // fit or a pending return to the ordinary window to full_screen_state.
        if opened && !self.sized && !self.presenting && self.before_presenting.is_none() {
            self.sized = true;
            let s = screen_of(cx);
            let tallest = self.shared.look.then(olo_kit::screen_room);
            let (w, h) = v.update(cx, |p, _| p.ideal_size(s, olo_kit::menu::BAR_HEIGHT + m::TOOLBAR_HEIGHT + 1.0, tallest));
            let (w, h) = at_least((w, h), least_size(&self.path));
            cx.resize_window(size(px(w), px(h)));
        }
        let loaded = v.read(cx).loaded();
        if let Some(e) = &error
            && !loaded
        {
            self.content = Content::Failed(e.clone());
            error = None;
        }
        if let Some(e) = error {
            self.error(e, cx);
        }
        if let Some((id, to, adopted, identity)) = saved {
            self.save_finished(id, to, adopted, identity, cx);
        } else if let Some(id) = failed {
            self.save_failed(id, cx);
        }
        cx.invalidate();
    }

    fn edit_event(&mut self, ev: EditEvent, cx: &mut Cx<Self>) {
        if matches!(&ev, EditEvent::Saved { id, .. } | EditEvent::SaveFailed { id, .. } if !self.is_current_write(*id)) {
            return;
        }
        let Some(e) = &mut self.edit else { return };
        e.editor.handle(&ev);
        match ev {
            EditEvent::Shown { image, pixels, steps, source, .. } => {
                if steps == e.editor.ops().len()
                    && let Content::Other(prev) = &self.content
                {
                    prev.update(cx, |p, cx| p.show_edited(image, pixels, cx));
                }
                // (What the edits are made on, as the editor read it, until
                // a save here writes the file.)
                self.read_as = self.read_as.or(source);
            }
            EditEvent::Saved { id, to, identity, .. } => self.save_finished(id, to, true, identity, cx),
            // (A Save All row's failure is said in the question's report.)
            EditEvent::SaveFailed { id, reason, why, .. } if self.row_write(id) => {
                self.row_failed(Some(why), reason);
                self.save_failed(id, cx);
            }
            EditEvent::SaveFailed { id, to, why: SaveWhy::Changed, .. } => {
                self.error(olo_kit::tr!("“{}” changed outside this window.", file_name(&to)), cx);
                self.save_failed(id, cx);
            }
            EditEvent::SaveFailed { id, to, why: SaveWhy::NoSafeWay, .. } => {
                self.error(no_safe_new_file(&to), cx);
                self.save_failed(id, cx);
            }
            EditEvent::SaveFailed { id, to, why: SaveWhy::Unfinished { displaced, back, elsewhere }, .. } => {
                self.error(unfinished(&file_name(&to), &displaced, back, elsewhere.as_deref()), cx);
                self.save_failed(id, cx);
            }
            EditEvent::SaveFailed { id, to, reason, .. } => {
                self.error(save_alert(&file_name(&to), &reason), cx);
                self.save_failed(id, cx);
            }
            EditEvent::Failed(m) => self.error(m, cx),
        }
        self.update_title(cx);
        cx.invalidate();
    }

    fn on_disk_changed(&mut self, paths: &[PathBuf], cx: &mut Cx<Self>) {
        // A file beside it came or went: Previous / Next know.
        if self.path.parent().is_some_and(|dir| paths.iter().any(|p| p == dir)) {
            let (to, path) = (cx.messenger(), self.path.clone());
            std::thread::spawn(move || {
                let s = list_siblings(&path);
                to.send(DocMsg::Siblings(path, s));
            });
        }
        // Written by another program (not our own save), and nothing here
        // unsaved: shown again as it is now (the window keeps its size).
        if !paths.contains(&self.path) {
            return;
        }
        // (Asked already what it is: heard again once that is known.)
        if let Some(changed) = &mut self.looking {
            *changed = true;
            return;
        }
        self.looking = Some(false);
        let (to, load, known) = (cx.messenger(), self.load_id, (self.path.clone(), self.on_disk));
        std::thread::spawn(move || {
            let now = stamp(&known.0);
            to.send(DocMsg::Now(load, known, now));
        });
    }

    /// The file as the thread that asked the disk says it is now, `known`
    /// what was known of it then: shown again where another program changed
    /// it. What was saved here since, or the disk told of, is asked about
    /// again.
    fn is_now(&mut self, known: (PathBuf, Option<files::Identity>), now: Option<files::Identity>, cx: &mut Cx<Self>) {
        let changed = self.looking.take() == Some(true);
        let saved = known.0 != self.path || known.1 != self.on_disk;
        let theirs = !saved && now.is_some() && now != self.on_disk;
        if theirs && !self.busy(cx) {
            self.load(self.path.clone(), cx);
            self.sized = true;
            return;
        }
        self.missed |= theirs;
        if saved || changed {
            cx.send(DocMsg::OnDisk(vec![self.path.clone()]));
        }
    }

    /// Nothing here is unsaved or being written any more: what the disk told of the file
    /// meanwhile, passed over for that, is heard again.
    pub(crate) fn settled(&mut self, cx: &mut Cx<Self>) {
        if self.missed && !self.busy(cx) {
            self.missed = false;
            cx.send(DocMsg::OnDisk(vec![self.path.clone()]));
        }
    }

    /// Unsaved, or being saved.
    fn busy(&self, cx: &WindowCx) -> bool {
        self.dirty(cx) || self.writes_pending() || self.trimming.is_some() || self.video_edit.as_ref().is_some_and(|e| e.exporting.is_some())
    }

    fn dirty(&self, cx: &WindowCx) -> bool {
        matches!(&self.content, Content::Pdf(v) if v.read(cx).dirty()) || self.edit.as_ref().is_some_and(|e| e.editor.dirty()) || self.video_edit.as_ref().is_some_and(|e| e.unsaved())
    }

    fn update_title(&mut self, cx: &mut Cx<Self>) {
        let mut title = file_name(&self.path);
        if self.dirty(cx) {
            title.push_str(" · ");
            title.push_str(olo_kit::words::tr("Edited"));
        }
        if title != self.title {
            self.title = title;
            cx.set_window_title(self.title.clone());
        }
    }

    /// Save the document in place; `after` runs once it's written.
    fn save(&mut self, after: After, cx: &mut Cx<Self>) {
        if self.edit.is_some() && edit::save_format(&self.path).is_none() && !self.save_targets().any(|target| matches!(target, SaveTarget::SaveAs(_))) {
            return self.ask_panel_after(Purpose::SaveAs, after, cx);
        }
        self.write(SaveTarget::InPlace, after, cx);
    }

    fn edits_to_save(&mut self, cx: &mut Cx<Self>) -> Option<SaveEdits> {
        if let Some(e) = &self.edit {
            Some(SaveEdits::Picture(e.editor.ops().to_vec()))
        } else if let Content::Pdf(v) = &self.content {
            if !v.read(cx).editable {
                self.error(olo_kit::words::tr("This PDF can’t be edited, so it can’t be saved.").into(), cx);
                return None;
            }
            // Export commits any typing to its PDF field or mark. If a
            // question covers those edits, it still covers them after
            // the text leaves the editor.
            let asked = self.save_question.as_ref().is_some_and(|q| self.revision_is_current(&q.revision, cx));
            let model = v.update(cx, |v, cx| v.edits_to_save(cx));
            if asked && let Some(q) = &mut self.save_question {
                q.revision.edits = QuestionEdits::Pdf(v.read(cx).question_edits());
            }
            Some(SaveEdits::Pdf(model))
        } else {
            None
        }
    }

    /// Whether a look's Save As to `to` is its file as it is: a PDF, or a
    /// picture in the format it has already (made again it would lose
    /// quality, or an animation all but its first picture).
    fn as_it_is(&self, to: &Path) -> bool {
        is_pdf(&self.path) || (edit::save_format(to).is_some() && edit::save_format(to) == edit::save_format(&self.path))
    }

    /// The file shown, as it was read.
    fn shown_file(&self, cx: &Cx<Self>) -> Option<files::Identity> {
        let drawn = || if let Content::Other(p) = &self.content { p.read(cx).shown_file() } else { None };
        self.read_as.or_else(drawn).or(self.loaded_as)
    }

    /// The file shown written to `to` as it is, on a thread: never another
    /// put at its name since, which nobody has seen here.
    fn copy_as_it_is(&self, to: PathBuf, cx: &Cx<Self>) {
        let (from, shown, load, done) = (self.path.clone(), self.shown_file(cx), self.load_id, cx.messenger());
        std::thread::spawn(move || {
            let copy = || {
                let mut file = std::fs::File::open(&from).map_err(|e| edit::SaveWhy::Io(from.clone(), e))?;
                edit::publish_file(&mut file, shown, &to, &edit::Put::Over).map(|(_, file)| file)
            };
            let written = copy().map_err(|why| save_reason(&to, &why));
            done.send(DocMsg::Written(load, to, written));
        });
    }

    fn write(&mut self, target: SaveTarget, after: After, cx: &mut Cx<Self>) {
        let edits = match &target {
            SaveTarget::Copy(to) if self.as_it_is(to) => Some(SaveEdits::AsItIs),
            _ => self.edits_to_save(cx),
        };
        let Some(edits) = edits else { return };
        if after != After::Nothing {
            self.leave_after_writes.get_or_insert(PendingDeparture { after, discard: None });
        }
        if matches!(target, SaveTarget::SaveAs(_))
            && let Some(question) = self.save_question.take()
        {
            self.leave_after_writes.get_or_insert(PendingDeparture { after: question.after, discard: None });
            question.window.close(cx);
        }
        self.write_queue.push_back(QueuedWrite { target, edits });
        self.advance_writes(cx);
    }

    /// Apply each write's reply before resolving the next write's destination.
    fn advance_writes(&mut self, cx: &mut Cx<Self>) {
        while self.writing.is_none()
            && let Some(QueuedWrite { target, edits }) = self.write_queue.pop_front()
        {
            let checked = matches!(target, SaveTarget::InPlace).then(|| self.read_as.map_or(edit::Put::OverRead, edit::Put::OverOnly));
            let to = target.path(&self.path).to_path_buf();
            let name = file_name(&to);
            let id = match (edits, &mut self.edit, &self.content) {
                (SaveEdits::AsItIs, ..) => {
                    self.copy_as_it_is(to, cx);
                    Ok(AS_IT_IS)
                }
                (SaveEdits::Picture(ops), Some(e), _) => match checked {
                    Some(put) => e.editor.save_put(self.path.clone(), to, ops, put, None),
                    None => e.editor.save_snapshot(self.path.clone(), to, ops),
                },
                (SaveEdits::Pdf(model), _, Content::Pdf(v)) => match checked {
                    Some(put) => v.update(cx, |v, _| v.save_put(to, model, false, put, None)),
                    None => v.update(cx, |v, _| v.save_snapshot(to, model, matches!(target, SaveTarget::Flatten(_)))),
                },
                _ => {
                    self.write_failed(&target);
                    continue;
                }
            };
            match id {
                Ok(id) => {
                    self.writing = Some(PendingSave { id, target });
                    self.check_watch(cx);
                    cx.invalidate();
                }
                Err(reason) => {
                    self.error(save_alert(&name, &reason), cx);
                    self.write_failed(&target);
                }
            }
        }
        self.settled(cx);
        if !self.writes_pending()
            && let Some(PendingDeparture { after, discard }) = self.leave_after_writes.take()
            && !matches!(&after, After::Open(path) if self.path == *path)
        {
            if discard.as_ref().is_some_and(|revision| self.revision_is_current(revision, cx)) {
                self.finish(after, cx);
            } else {
                self.leave(after, cx);
            }
        }
        self.act_idle(cx);
    }

    fn writes_pending(&self) -> bool {
        self.writing.is_some() || !self.write_queue.is_empty()
    }

    fn save_targets(&self) -> impl Iterator<Item = &SaveTarget> {
        self.writing.iter().map(|save| &save.target).chain(self.write_queue.iter().map(|save| &save.target))
    }

    fn baseline_write_pending(&self) -> bool {
        self.save_targets().any(|target| !matches!(target, SaveTarget::Flatten(_) | SaveTarget::Copy(_)))
    }

    fn is_current_write(&self, id: u64) -> bool {
        self.writing.as_ref().is_some_and(|save| save.id == id)
    }

    fn write_failed(&mut self, target: &SaveTarget) {
        // (The act's question was answered Save: a write that failed ends
        // the act, and says why in its own alert.)
        if let Some(PendingDeparture { after: After::Act(turn), .. }) = self.leave_after_writes.take() {
            self.act_one(turn, olo_kit::save_all::OneWord::Ended);
        }
        if matches!(target, SaveTarget::SaveAs(_)) {
            // In-place saves before the next Save As were meant for the failed destination.
            let mut next_destination = false;
            self.write_queue.retain(|write| {
                next_destination |= matches!(write.target, SaveTarget::SaveAs(_));
                next_destination || !matches!(write.target, SaveTarget::InPlace)
            });
        }
    }

    fn save_failed(&mut self, id: u64, cx: &mut Cx<Self>) {
        let Some(save) = self.writing.take_if(|save| save.id == id) else { return };
        self.write_failed(&save.target);
        self.advance_writes(cx);
    }

    fn save_finished(&mut self, id: u64, to: PathBuf, adopted: bool, identity: Option<files::Identity>, cx: &mut Cx<Self>) {
        let Some(save) = self.writing.take_if(|save| save.id == id) else { return };
        let adopted = adopted && !matches!(save.target, SaveTarget::Copy(_));
        if adopted || self.path == to {
            self.recording = None;
            self.loaded_id = None;
            self.on_disk = identity;
            self.read_as = identity;
        }
        if adopted {
            self.saved_revision += 1;
        }
        if matches!(save.target, SaveTarget::Row) {
            self.row_saved(to.clone(), identity);
        }
        // (A row's new file is what the window shows from now on, as Save
        // As's.)
        if matches!(save.target, SaveTarget::SaveAs(_) | SaveTarget::Row) && adopted && self.path != to {
            self.path = to.clone();
            agent::set_path(cx, Some(to.clone()));
            to_hub(ToHub::Showing(self.id, to.clone()));
            if let Content::Other(prev) = &self.content {
                let path = to.clone();
                let name = file_name(&path);
                let stamp = self.on_disk.map(stamp_of_saved);
                prev.update(cx, move |p, _| {
                    p.item.path = path;
                    p.item.name = name;
                    if let Some((modified, size)) = stamp {
                        p.item.modified = Some(modified);
                        p.item.size = size;
                    }
                });
            }
            self.siblings.clear();
            // Another writer could already have replaced the new file
            // while the worker's reply was on its way.
            self.on_disk_changed(std::slice::from_ref(&to), cx);
            let sending = cx.messenger();
            std::thread::spawn(move || {
                let siblings = list_siblings(&to);
                sending.send(DocMsg::Siblings(to, siblings));
            });
        }
        self.update_title(cx);
        self.advance_writes(cx);
    }

    pub(crate) fn error(&self, message: String, cx: &mut Cx<Self>) {
        let _ = open_alert(cx, "Viewer", "warning", &message, &["OK"], |_, _| {});
    }

    /// A file panel for this document: what's chosen comes back to it
    /// (`DocMsg::Chosen`).
    fn ask_panel(&mut self, purpose: Purpose, cx: &mut Cx<Self>) {
        self.ask_panel_after(purpose, After::Nothing, cx);
    }

    fn close_panels(&mut self, cx: &mut Cx<Self>) {
        if let Some(question) = self.save_question.take() {
            question.window.close(cx);
        }
        for (_, panel) in self.panels.drain(..) {
            panel.close();
        }
        if let Some(pad) = self.pad.take() {
            pad.close(cx);
        }
        if let Some(resize) = self.resize.take() {
            resize.close(cx);
        }
    }

    fn ask_panel_after(&mut self, purpose: Purpose, after: After, cx: &mut Cx<Self>) {
        // (Asked for again in a look, the one that is up comes forward.)
        self.panels.retain(|(_, panel)| panel.is_open());
        if self.shared.look
            && let Some((_, panel)) = self.panels.iter().find(|(of, _)| *of == purpose && after == After::Nothing)
        {
            panel.with(|cx| cx.activate_window());
            return;
        }
        let path = &self.path;
        let home = || std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
        // (A look's file is in a folder that goes away: its copy is offered
        // at home, by the name it has.)
        let view_only = self.shared.view_only;
        let dir = path.parent().filter(|_| !view_only).map_or_else(home, Path::to_path_buf);
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let named = |suffix: &str, ext: &str| match path.extension() {
            Some(e) if view_only && e.eq_ignore_ascii_case(ext) => file_name(path),
            _ if view_only => format!("{stem}.{ext}"),
            _ => format!("{stem}{suffix}.{ext}"),
        };
        let (title, panel) = match purpose {
            Purpose::Open => ("Open", FilePanel::open(dir)),
            Purpose::SaveAs if !is_pdf(path) => {
                // A picture: its own format if we write it, else PNG.
                let ext = Some(path.as_path()).filter(|p| edit::save_format(p).is_some()).and_then(Path::extension).map_or("png".into(), |e| e.to_string_lossy().to_lowercase());
                ("Save As", FilePanel::save(dir, named(" copy", &ext)).types(&["png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff", "gif"]))
            }
            Purpose::SaveAs => ("Save As", FilePanel::save(dir, named(" copy", "pdf")).types(&["pdf"])),
            Purpose::Export => ("Export Flattened PDF", FilePanel::save(dir, named(" (flattened)", "pdf")).types(&["pdf"])),
            Purpose::Slides { notes: false } => ("Export Slides as PDF", FilePanel::save(dir, format!("{stem}.pdf")).types(&["pdf"])),
            Purpose::Slides { notes: true } => ("Export Slides and Notes as PDF", FilePanel::save(dir, format!("{stem} (notes).pdf")).types(&["pdf"])),
        };
        let (to, load, for_act) = (cx.messenger(), self.load_id, matches!(after, After::Act(_)));
        let panel = file_panel::show(title, panel, move |answer| match answer.result {
            PanelResult::Chosen(path) => {
                to.send(DocMsg::Chosen(load, purpose, path, after.clone()));
            }
            // (Cancelled for Save All's question: the act ends.)
            _ if matches!(after, After::Act(_)) => {
                to.send(DocMsg::PanelCancelled(load, after.clone()));
            }
            _ => {}
        });
        // (Kept for the act: a second Quit brings it forward.)
        if for_act {
            self.act_panel = Some(panel);
        } else if self.shared.look || purpose != Purpose::Open {
            self.panels.push((purpose, panel));
        }
    }

    /// What a file panel of this document's chose.
    fn chosen(&mut self, purpose: Purpose, path: PathBuf, after: After, cx: &mut Cx<Self>) {
        match purpose {
            Purpose::Open => to_hub(ToHub::Open(path)),
            Purpose::SaveAs if !is_pdf(&self.path) => {
                // A picture: written there (with any edits), then shown.
                if edit::save_format(&path).is_none() {
                    self.error(olo_kit::words::tr("Pictures can be saved as PNG, JPEG, WebP, BMP, TIFF or GIF.").into(), cx);
                    // (Chosen for the act's Save: nothing is written, and
                    // the act ends, as when its panel is cancelled.)
                    if let After::Act(turn) = after {
                        self.act_one(turn, olo_kit::save_all::OneWord::Ended);
                    }
                    return;
                }
                if self.shared.view_only && self.as_it_is(&path) {
                    return self.write(SaveTarget::Copy(path), after, cx);
                }
                self.ensure_editor(cx);
                self.write(self.save_as(path), after, cx);
            }
            Purpose::SaveAs => self.write(self.save_as(path), after, cx),
            Purpose::Export => self.write(SaveTarget::Flatten(path), after, cx),
            Purpose::Slides { notes } => self.export_slides(path, notes, cx),
        }
    }

    /// What Save As to `path` writes: the file the window shows from then on,
    /// but in a look that only shows.
    fn save_as(&self, path: PathBuf) -> SaveTarget {
        if self.shared.view_only { SaveTarget::Copy(path) } else { SaveTarget::SaveAs(path) }
    }

    fn revision_is_current(&self, revision: &QuestionRevision, cx: &WindowCx) -> bool {
        revision.saved_revision == self.saved_revision
            && match (&revision.edits, &self.edit, &self.content) {
                (QuestionEdits::Picture(ops), Some(e), _) => e.editor.ops() == ops,
                (QuestionEdits::Pdf(edits), _, Content::Pdf(v)) => v.read(cx).matches_question_edits(edits),
                _ => false,
            }
    }

    /// The edits a question asks about, as they are now.
    fn question_revision(&self, cx: &WindowCx) -> Option<QuestionRevision> {
        let edits = match (&self.edit, &self.content) {
            (Some(e), _) => QuestionEdits::Picture(e.editor.ops().to_vec()),
            (_, Content::Pdf(v)) => QuestionEdits::Pdf(v.read(cx).question_edits()),
            _ => return None,
        };
        Some(QuestionRevision { saved_revision: self.saved_revision, edits })
    }

    /// Close or move on, asking about unsaved changes.
    fn leave(&mut self, after: After, cx: &mut Cx<Self>) {
        // Saved for Save All's question about this window: the act counts
        // again once every write has ended.
        if let After::Act(turn) = after {
            if self.writes_pending() {
                self.leave_after_writes = Some(PendingDeparture { after, discard: None });
                return;
            }
            return self.act_one(turn, olo_kit::save_all::OneWord::Saved);
        }
        if let Some(question) = &self.save_question
            && (self.writes_pending() || (self.dirty(cx) && self.revision_is_current(&question.revision, cx)))
            && question.window.with(cx, |cx| cx.activate_window()).is_some()
        {
            return;
        }
        if let Some(question) = self.save_question.take() {
            question.window.close(cx);
            // (The act's own question, stale or about nothing unsaved now:
            // the act asks about the window as it is now, and closes it with
            // the rest if nothing is.)
            if let After::Act(turn) = question.after {
                return self.act_one(turn, olo_kit::save_all::OneWord::Changed);
            }
        }
        if after == After::Close && self.copying.is_some_and(|id| self.shared.copies.current(id)) {
            self.close_after_copy = true;
            return;
        }
        if self.writes_pending() {
            // (The act's own save under way: the act closes the window once
            // it goes through, and a failure ends the act with the window
            // left, as a Close that failed would.)
            if matches!(self.leave_after_writes, Some(PendingDeparture { after: After::Act(_), .. })) {
                return;
            }
            if self.leave_after_writes.as_ref().is_none_or(|pending| pending.after != after) {
                self.leave_after_writes = Some(PendingDeparture { after, discard: None });
            }
            return;
        }
        if self.video_edit.is_some() {
            return self.leave_video_edit(after, cx);
        }
        if !self.dirty(cx) {
            return self.finish(after, cx);
        }
        let Some(revision) = self.question_revision(cx) else { return };
        let (name, leaving) = (file_name(&self.path), if after == After::Close { Leaving::Closing } else { Leaving::MovingOn });
        let (doc, id) = (cx.view_ref(), self.next_save_question);
        self.next_save_question += 1;
        let window = ask_to_save(cx, "Viewer", &name, leaving, move |choice, cx| {
            let choice = *choice;
            doc.update(cx, move |d, cx| {
                let Some(question) = d.save_question.take_if(|question| question.id == id) else { return };
                match choice {
                    Some(Unsaved::DontSave) if d.baseline_write_pending() || !d.revision_is_current(&question.revision, cx) => d.leave(question.after, cx),
                    Some(Unsaved::DontSave) if d.writes_pending() => {
                        d.leave_after_writes = Some(PendingDeparture { after: question.after, discard: Some(question.revision) });
                    }
                    Some(Unsaved::DontSave) => d.finish(question.after, cx),
                    Some(Unsaved::Save) => d.save(question.after, cx),
                    None => {}
                }
            })
        });
        self.save_question = window.map(|window| SaveQuestion { id, window, after, revision });
    }

    fn finish(&mut self, after: After, cx: &mut Cx<Self>) {
        match after {
            After::Nothing => {}
            // (The app hears as the window goes: `window_closing`.)
            After::Close => cx.close_window(),
            After::Open(p) => {
                to_hub(ToHub::Showing(self.id, p.clone()));
                self.load(p, cx);
            }
            After::Act(turn) => self.act_one(turn, olo_kit::save_all::OneWord::Saved),
        }
    }

    /// Previous (-1) or next (+1) file in the folder.
    fn step(&mut self, d: isize, cx: &mut Cx<Self>) {
        // (A look at a copy: the file before or after is its app's to show.)
        if self.shared.view_only {
            return ask_for_step(d);
        }
        let Some(i) = self.siblings.iter().position(|p| *p == self.path) else { return };
        let j = i as isize + d;
        if j < 0 || j as usize >= self.siblings.len() {
            return;
        }
        let next = self.siblings[j as usize].clone();
        self.leave(After::Open(next), cx);
    }

    /// A picture being edited: its editor, made as the first step is.
    fn ensure_editor(&mut self, cx: &mut Cx<Self>) {
        if self.edit.is_some() {
            return;
        }
        let Content::Other(prev) = &self.content else { return };
        let Some(Body::Image { full, .. }) = prev.read(cx).body() else { return };
        // (Its edits are made on the picture shown, the file it was read
        // from as it was then: another put at its name since is never
        // edited, or saved over.)
        let shown = prev.read(cx).shown_file();
        let editor = Editor::of_shown(self.path.clone(), (full[0] as u32, full[1] as u32), shown, self.picture_messages(cx));
        self.edit = Some(ImageEdit { editor, crop: None });
        self.read_as = shown;
    }

    fn picture_messages(&self, cx: &mut Cx<Self>) -> impl Fn(EditEvent) + Send + use<> {
        let (to, load) = (cx.messenger(), self.load_id);
        move |mut event| {
            if let EditEvent::SaveFailed { to, why: SaveWhy::Io(at, error), reason, .. } = &mut event {
                *reason = olo_kit::widgets::FailureWords::file_error(to, at, error);
            }
            to.send(DocMsg::Edit(load, event));
        }
    }

    fn picture(&self, cx: &WindowCx) -> bool {
        matches!(&self.content, Content::Other(prev) if prev.read(cx).is_image()) && edit::editable(&self.path)
    }

    fn menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let mut menus = self.all_menus(cx);
        if self.shared.view_only {
            menus.iter_mut().for_each(|menu| menu.dim(&refused_in_a_look));
        }
        menus
    }

    fn all_menus(&self, cx: &WindowCx) -> Vec<Menu> {
        let view_only = self.shared.view_only;
        let pdf = match &self.content {
            Content::Pdf(v) => Some(v.read(cx)),
            _ => None,
        };
        let editable = pdf.is_some_and(|v| v.editable && v.loaded());
        let pos = self.siblings.iter().position(|p| *p == self.path);
        let picture = self.picture(cx);
        let editor = self.edit.as_ref().map(|e| &e.editor);
        // (Its settings: which app opens which files, and AirPlay's
        // receivers, which play its films.)
        let mut file = Menu::new("File").app_items(Some("viewer")).item("Open…", "open").key("o").separator();
        if let Some(v) = pdf {
            file = file
                .item("Save", "save")
                .key("s")
                .enabled(editable && v.dirty() && !v.saving)
                .item("Save As…", "save-as")
                .shift_key("s")
                .enabled(editable || (view_only && v.loaded()))
                .item("Export Flattened PDF…", "export")
                .enabled(editable)
                .separator();
        } else if picture {
            let dirty = editor.is_some_and(|e| e.dirty() && !e.saving);
            file = file.item("Save", "save").key("s").enabled(dirty).item("Save As…", "save-as").shift_key("s").item("Revert to Saved", "revert").enabled(dirty).separator();
        }
        if self.path_presents() && self.presents(cx) {
            let export = Menu::new("Export").item("Slides as PDF…", "export-slides").item("Slides and Notes as PDF…", "export-slides-notes");
            file = file.submenu(export).separator();
        }
        file = file.item(olo_kit::tracker::LABEL, olo_kit::tracker::COMMAND);
        // A film, on a television (Ben, 2026-11-12: "integrated airplay
        // from relevant app menus"): the receiver fetches and plays the
        // file itself (`olo-airplay play`).
        if matches!(&self.content, Content::Other(prev) if prev.read(cx).is_video()) {
            file = file.submenu(Menu::airplay("Play On", &olo_kit::airplay::paired(), ""));
        }
        file = file.close_quit();
        let mut menus = vec![file];
        // A video: Trim… (and while trimming, Cancel and Trim there too).
        if let Content::Other(prev) = &self.content
            && prev.read(cx).is_video()
        {
            let selection = prev.read(cx).trimming();
            let ready = !self.opening_video && self.trimming.is_none();
            let can_trim = ready && !self.shared.activity().upgrading;
            let menu = match &self.video_edit {
                // Editing: its steps, undone and done again, and its tools.
                Some(e) => {
                    let busy = e.exporting.is_some();
                    let mut edit = olo_kit::undo::edit_items_as(Menu::new("Edit"), e.undo_name().filter(|_| !busy), e.redo_name().filter(|_| !busy), ("edit-undo", "edit-redo"));
                    for item in &mut edit.items {
                        if let olo_kit::MenuItem::Action(a) = item {
                            a.keyed_as = match a.command.as_str() {
                                "edit-undo" => Some("undo"),
                                "edit-redo" => Some("redo"),
                                _ => continue,
                            };
                        }
                    }
                    edit.separator()
                        .item("Cut", "edit-cut")
                        .keyed_as("cut")
                        .enabled(!busy && (e.selection.is_some() || e.mark.is_some()))
                        .item("Add Mark", "edit-add-mark")
                        .keyed_as("crop")
                        .enabled(!busy)
                        .item("Delete Mark", "edit-delete-mark")
                        .enabled(!busy && e.mark.is_some())
                        .separator()
                        .item(if e.cropping.is_some() { "Done Cropping" } else { "Crop…" }, "edit-crop")
                        .enabled(!busy)
                        .item("Reset Crop", "edit-crop-reset")
                        .enabled(!busy && e.now.crop.is_some())
                        .item(if e.now.mute { "Unmute" } else { "Mute" }, "edit-mute")
                        .enabled(!busy)
                        .separator()
                        .item("Export…", "edit-export")
                        .keyed_as("export")
                        .enabled(!busy)
                        .item("Done Editing", "edit-done")
                        .keyed_as("toggle-video-edit")
                }
                None => Menu::new("Edit")
                    .item("Edit Video…", "edit-video")
                    .keyed_as("toggle-video-edit")
                    .enabled(ready && selection.is_none())
                    .separator()
                    .item("Trim…", "trim")
                    .key("t")
                    .enabled(can_trim && selection.is_none())
                    .item("Trim to Selection", "trim-save")
                    .enabled(can_trim && selection.is_some_and(Self::can_save_trim))
                    .item("Cancel Trimming", "trim-cancel")
                    .enabled(selection.is_some() || self.trimming.is_some()),
            };
            menus.push(menu);
        }
        if let Content::Other(prev) = &self.content
            && prev.read(cx).has_text()
        {
            let prev = prev.read(cx);
            menus.push(Menu::new("Edit").item("Copy", "copy").key("c").enabled(prev.has_text_selection(cx)).item("Select All", "select-all").key("a").separator().find_items(prev.finding(cx)));
        }
        if picture {
            let mut edit = olo_kit::undo::edit_items_named(Menu::new("Edit"), editor.and_then(|e| e.undo_name()), editor.and_then(|e| e.redo_name()));
            if let Content::Other(prev) = &self.content {
                let prev = prev.read(cx);
                let label = if prev.has_text_selection(cx) { "Copy" } else { "Copy Picture" };
                edit = edit.separator().item(label, "copy").key("c");
                if prev.has_picture_text(cx) {
                    edit = edit.item("Select All", "select-all").key("a");
                }
            }
            menus.push(edit);
        }
        if let Some(v) = pdf {
            menus.push(
                olo_kit::undo::edit_items_named(Menu::new("Edit"), v.undo_name(), v.redo_name())
                    .separator()
                    .item("Copy", "copy")
                    .key("c")
                    .enabled(v.has_text_selection())
                    .item("Select All", "select-all")
                    .key("a")
                    .item("Delete", "delete")
                    .enabled(v.has_selection())
                    .separator()
                    .find_items(v.finding()),
            );
            menus.push(
                Menu::new("View")
                    .item("Zoom In", "zoom-in")
                    .key("=")
                    .item("Zoom Out", "zoom-out")
                    .key("-")
                    .item("Actual Size", "zoom-100")
                    .key("0")
                    .separator()
                    .item("Fit Width", "fit-width")
                    .checked(v.fit == Some(Fit::Width) && !v.show)
                    .item("Fit Page", "zoom-fit")
                    .checked(v.fit == Some(Fit::Page))
                    .separator()
                    .item(if self.wants_full_screen(cx) { "Exit Full Screen" } else { "Enter Full Screen" }, "fullscreen")
                    .item("Presentation", "presentation")
                    .checked(self.presenting)
            );
            if let Some(view) = menus.pop() {
                menus.push(self.present_items(view.separator(), cx));
            }
        }
        // A Markdown document or a presentation: the ways to show it.
        if let Content::Other(prev) = &self.content
            && self.presents(cx)
        {
            let mut view = Menu::new("View");
            if prev.read(cx).pages_shown().is_some() {
                view = view.item(if self.wants_full_screen(cx) { "Exit Full Screen" } else { "Enter Full Screen" }, "fullscreen").item("Presentation", "presentation").checked(self.presenting).separator();
            }
            menus.push(self.present_items(view, cx));
        }
        let full_screen = if self.wants_full_screen(cx) { "Exit Full Screen" } else { "Enter Full Screen" };
        // A picture that can't be shown keeps a picture's menus, what can't
        // be done greyed out (its menu bar dropped to File and Go, as if
        // it were another kind of file: Opus's look, 2026-11-28).
        if let Content::Other(prev) = &self.content
            && prev.read(cx).failed_picture()
        {
            menus
                .push(olo_kit::undo::edit_items_named(Menu::new("Edit"), None, None).separator().item("Copy", "copy").key("c").enabled(false).item("Select All", "select-all").key("a").enabled(false));
            menus.push(
                Menu::new("View")
                    .item("Zoom In", "zoom-in")
                    .key("=")
                    .enabled(false)
                    .item("Zoom Out", "zoom-out")
                    .key("-")
                    .enabled(false)
                    .item("Actual Size", "zoom-100")
                    .key("0")
                    .enabled(false)
                    .item("Zoom to Fit", "zoom-fit")
                    .key("9")
                    .enabled(false)
                    .separator()
                    .item(full_screen, "fullscreen")
                    .item("Presentation", "presentation")
                    .enabled(false),
            );
            menus.push(
                Menu::new("Image")
                    .item("Rotate Left", "rotate-left")
                    .key("l")
                    .enabled(false)
                    .item("Rotate Right", "rotate-right")
                    .key("r")
                    .enabled(false)
                    .item("Flip Horizontal", "flip-h")
                    .enabled(false)
                    .item("Flip Vertical", "flip-v")
                    .enabled(false)
                    .separator()
                    .item("Crop…", "crop")
                    .key("k")
                    .enabled(false)
                    .item("Adjust Size…", "resize")
                    .enabled(false),
            );
        }
        if let Content::Other(prev) = &self.content
            && prev.read(cx).is_image()
        {
            let image = prev.read(cx).image_view().read(cx);
            menus.push(
                Menu::new("View")
                    .item("Zoom In", "zoom-in")
                    .key("=")
                    .item("Zoom Out", "zoom-out")
                    .key("-")
                    .item("Actual Size", "zoom-100")
                    .key("0")
                    .checked(!image.fitted() && (image.scale() - 1.0).abs() < 1e-3)
                    .item("Zoom to Fit", "zoom-fit")
                    .key("9")
                    .checked(image.fitted())
                    .separator()
                    .item(full_screen, "fullscreen")
                    .item("Presentation", "presentation")
                    .checked(self.presenting),
            );
        }
        // A video: at most its own size, as big as fits or filling the
        // window, its proportions kept; full screen the same ways (Actual
        // Size there is as big as fits).
        if let Content::Other(prev) = &self.content
            && prev.read(cx).is_video()
        {
            let zoom = prev.read(cx).video_zoom();
            // The current decoder and the default for subsequent videos.
            let (with, now, gpus) = (prev.read(cx).decode_with(), prev.read(cx).decoding(), prev.read(cx).decoders());
            use olo_preview::video::Device;
            let defaults = self.shared.video.lock().unwrap().clone();
            let with = if with == Device::Default { Device::parse(&defaults.decoder).unwrap_or(Device::Automatic) } else { with };
            let decode = Menu::new("Decode With")
                .note(olo_kit::tr!("Decoding on {}", now.unwrap_or("…")))
                .separator()
                .item("Automatic", "decode-auto")
                .checked(with == Device::Automatic)
                .item("NVIDIA GPU (NVDEC)", "decode-nvidia")
                .checked(with == Device::Nvidia)
                .enabled(gpus.nvidia)
                .item(if gpus.vaapi_is_intel { "Intel GPU (VA-API)" } else { "Integrated GPU (VA-API)" }, "decode-intel")
                .checked(with == Device::Intel)
                .enabled(gpus.intel)
                .item("Processor", "decode-cpu")
                .checked(with == Device::Processor)
                .separator()
                .item("Allow NVIDIA Fallback on Battery", "video-nvidia-battery")
                .checked(defaults.nvidia_on_battery)
                .enabled(gpus.nvidia && with == Device::Automatic);
            menus.push(
                Menu::new("View")
                    .item("Actual Size", "video-actual")
                    .keyed_as("zoom-100")
                    .checked(zoom == VideoZoom::Actual)
                    .item("Zoom to Fit", "video-fit")
                    .keyed_as("zoom-fit")
                    .checked(zoom == VideoZoom::Fit)
                    .item("Zoom to Fill", "video-fill")
                    .shift_key("9")
                    .checked(zoom == VideoZoom::Fill)
                    .separator()
                    .submenu(speed_menu(prev.read(cx).playback_rate().unwrap_or(1.0)))
                    .submenu(decode)
                    .separator()
                    .item(full_screen, "fullscreen")
                    .item("Presentation", "presentation")
                    .checked(self.presenting),
            );
        }
        // A sound: its speed.
        if let Content::Other(prev) = &self.content
            && !prev.read(cx).is_video()
            && let Some(rate) = prev.read(cx).playback_rate()
        {
            menus.push(Menu::new("View").submenu(speed_menu(rate)));
        }
        if picture {
            let crop = self.edit.as_ref().and_then(|e| e.crop.as_ref());
            menus.push(
                Menu::new("Image")
                    .item("Rotate Left", "rotate-left")
                    .key("l")
                    .item("Rotate Right", "rotate-right")
                    .key("r")
                    .item("Flip Horizontal", "flip-h")
                    .item("Flip Vertical", "flip-v")
                    .separator()
                    .item(if crop.is_some() { "Crop to Selection" } else { "Crop…" }, "crop")
                    .key("k")
                    .enabled(crop.is_none_or(|c| c.sel.is_some()))
                    .item("Adjust Size…", "resize"),
            );
        }
        let mut go = Menu::new("Go")
            .item("Previous File", "prev-file")
            .key("[")
            .enabled(view_only || pos.is_some_and(|i| i > 0))
            .item("Next File", "next-file")
            .key("]")
            .enabled(view_only || pos.is_some_and(|i| i + 1 < self.siblings.len()));
        // A video's chapters (an Olo recording's marks).
        if let Content::Other(prev) = &self.content {
            let prev = prev.read(cx);
            let chapters = prev.chapters();
            if !chapters.is_empty() {
                let now = prev.position().unwrap_or(0.0);
                go = go
                    .separator()
                    .item("Previous Chapter", "prev-chapter")
                    .enabled(chapters.iter().any(|(at, _)| *at < now - 1.0))
                    .item("Next Chapter", "next-chapter")
                    .enabled(chapters.iter().any(|(at, _)| *at > now + 0.05))
                    .separator();
                for (k, (at, title)) in chapters.iter().enumerate() {
                    let name = if title.is_empty() { format!("Chapter {}", k + 1) } else { title.clone() };
                    go = go.item(format!("{name}  ({})", olo_preview::media::format_duration(*at)), format!("chapter-{k}"));
                }
            }
        }
        if let Some(v) = pdf {
            let n = v.geoms.len();
            go = go
                .separator()
                .item("Previous Page", "prev-page")
                .enabled(v.current_page > 0)
                .item("Next Page", "next-page")
                .enabled(v.current_page + 1 < n)
                .item("First Page", "first-page")
                .item("Last Page", "last-page");
        } else if let Content::Other(p) = &self.content
            && p.read(cx).pages_shown().is_some_and(|(n, _)| n > 1)
        {
            // A presentation's slides: its pages, one under another.
            go = go.separator().item("Previous Page", "prev-page").item("Next Page", "next-page").item("First Page", "first-page").item("Last Page", "last-page");
        }
        if let Some(talk) = &self.talk {
            go = present::go_items(go.separator(), &talk.show.borrow());
        }
        menus.push(go);
        if let Some(v) = pdf
            && editable
        {
            let mut ink = Menu::new("Ink Color");
            for (k, (name, rgb)) in pdfview::INKS.iter().enumerate() {
                ink = ink.item(*name, format!("ink:{k}")).checked(v.ink == *rgb);
            }
            let sign = self.shared.sign_menu("Sign");
            menus.push(
                Menu::new("Tools")
                    .item("Select", "tool-select")
                    .key("1")
                    .checked(v.tool == Tool::Select)
                    .item("Add Text", "tool-text")
                    .key("2")
                    .checked(v.tool == Tool::Text)
                    .item("Draw", "tool-draw")
                    .key("3")
                    .checked(v.tool == Tool::Draw)
                    .separator()
                    .submenu(ink)
                    .separator()
                    .submenu(sign),
            );
        }
        menus
    }

    fn wants_full_screen(&self, cx: &WindowCx) -> bool {
        self.full_screen_request.as_ref().map_or_else(|| cx.is_fullscreen(), |r| r.wanted)
    }

    fn request_full_screen(&mut self, wanted: bool, cx: &mut Cx<Self>) {
        if let Some(request) = &mut self.full_screen_request {
            request.wanted = wanted;
            return;
        }
        // A compositor can decline a request without changing the
        // window. In that case the next key starts from the actual state.
        let timeout = cx.after_do(std::time::Duration::from_secs(3), |d, cx| {
            d.full_screen_request = None;
            if cx.is_fullscreen() {
                d.presenting = false;
            } else {
                d.size_for_presentation(cx);
            }
            cx.invalidate();
        });
        self.full_screen_request = Some(FullScreenRequest { sent: wanted, wanted, timeout });
        cx.toggle_fullscreen();
    }

    fn full_screen_state(&mut self, full: bool, cx: &mut Cx<Self>) {
        let was_full = std::mem::replace(&mut self.fullscreen, full);
        if let Some(request) = self.full_screen_request.take_if(|r| r.sent == full) {
            cx.cancel(request.timeout);
            if request.wanted != full {
                self.request_full_screen(request.wanted, cx);
                return;
            }
        }
        // The return size survives Next File. Each new PDF still needs
        // one fit when the window is free, even after an upgrade.
        let needs_size = if self.presenting { !self.sized || self.before_presenting.is_none() } else { self.before_presenting.is_some() };
        if !full && self.full_screen_request.is_none() && (was_full || needs_size) {
            self.size_for_presentation(cx);
        }
    }

    /// Fit one PDF page for Presentation. Keep the ordinary window
    /// size through a switch to Full Screen and restore it on return.
    fn size_for_presentation(&mut self, cx: &mut Cx<Self>) {
        let Content::Pdf(v) = &self.content else { return };
        let state = cx.held_state();
        if state.held() || state.resizing {
            return;
        }
        if self.presenting {
            let v = v.read(cx);
            if let Some(g) = v.geoms.get(v.current_page) {
                let had = self.before_presenting.unwrap_or_else(|| cx.whole_point_window_size());
                let (pw, ph) = g.size;
                let k = (f32::from(had.width) / pw.max(1.0)).min(f32::from(had.height) / ph.max(1.0));
                self.before_presenting = Some(had);
                self.sized = true;
                cx.resize_window(size(px((pw * k).round()), px((ph * k).round())));
            }
        } else if let Some(had) = self.before_presenting.take() {
            // Escape can arrive before the new PDF opens.
            self.sized = true;
            cx.resize_window(had);
        }
    }

    fn run(&mut self, command: &str, cx: &mut Cx<Self>) {
        if self.shared.view_only && refused_in_a_look(command) {
            return;
        }
        if olo_kit::airplay::play_from_menu(command, &self.path.to_string_lossy()) {
            return;
        }
        match command {
            "open" => return self.ask_panel(Purpose::Open, cx),
            "save" => return self.save(After::Nothing, cx),
            "save-as" => return self.ask_panel(Purpose::SaveAs, cx),
            "export" => return self.ask_panel(Purpose::Export, cx),
            "close" => return self.leave(After::Close, cx),
            "quit" => return to_hub(ToHub::Quit),
            "prev-file" => return self.step(-1, cx),
            "next-file" => return self.step(1, cx),
            "new-signature" => return self.new_signature(cx),
            c if c == olo_kit::tracker::COMMAND => {
                if let Err(e) = olo_kit::tracker::open(&self.path) {
                    tracing::warn!("couldn't show {} in Tracker: {e}", self.path.display());
                }
                return;
            }
            _ => {}
        }
        // A presentation's pages (the preview's own, scrolled to).
        if let ("prev-page" | "next-page" | "first-page" | "last-page", Content::Other(p)) = (command, &self.content) {
            p.update(cx, |p, cx| {
                if let Some((n, at)) = p.pages_shown() {
                    let to = match command {
                        "prev-page" => at.saturating_sub(1),
                        "next-page" => (at + 1).min(n.saturating_sub(1)),
                        "first-page" => 0,
                        _ => n.saturating_sub(1),
                    };
                    p.go_to_page(to, cx);
                }
            });
            return;
        }
        if let Some(k) = command.strip_prefix("unsign:").and_then(|k| k.parse::<usize>().ok()) {
            {
                let mut signatures = self.shared.signatures();
                if k < signatures.len() {
                    signatures.remove(k);
                    signature::store(&signatures);
                }
            }
            return to_hub(ToHub::Signatures);
        }
        if self.talk_command(command, cx) {
            return;
        }
        if let "export-slides" | "export-slides-notes" = command {
            return self.ask_panel(Purpose::Slides { notes: command == "export-slides-notes" }, cx);
        }
        if matches!(command, "trim" | "trim-cancel" | "trim-save") {
            return self.trim_command(command, cx);
        }
        if command.starts_with("edit-") {
            return self.video_edit_command(command, cx);
        }
        // View ▸ Playback Speed: a speed, or the next one up or down.
        if command.starts_with("speed-")
            && let Content::Other(prev) = &self.content
        {
            prev.update(cx, |p, cx| match command {
                "speed-faster" => {
                    p.step_playback_rate(1, cx);
                }
                "speed-slower" => {
                    p.step_playback_rate(-1, cx);
                }
                c => {
                    if let Some(rate) = olo_preview::kit::speed_command(c) {
                        p.set_playback_rate(rate, cx);
                    }
                }
            });
            cx.invalidate();
            return;
        }
        if command == "video-nvidia-battery" {
            let mut options = self.shared.video.lock().unwrap();
            options.nvidia_on_battery = !options.nvidia_on_battery;
            let _ = self.shared.save_video.send(options.clone());
            cx.invalidate();
            return;
        }
        // View ▸ Decode With: the video decoded there from now on.
        if let Some(d) = command.strip_prefix("decode-")
            && let Content::Other(prev) = &self.content
        {
            let device = match d {
                "default" => olo_preview::video::Device::Default,
                d => olo_preview::video::Device::parse(d).unwrap_or_default(),
            };
            if device != olo_preview::video::Device::Default {
                let mut options = self.shared.video.lock().unwrap();
                options.decoder = device.id().into();
                let _ = self.shared.save_video.send(options.clone());
            }
            prev.update(cx, |p, cx| p.set_decode_with(device, cx));
            cx.invalidate();
            return;
        }
        // A chapter of the video: where it starts, the one after the
        // position, or before it (within a second of a chapter's start:
        // the one before that, as players do).
        if (command.starts_with("chapter-") || command == "next-chapter" || command == "prev-chapter")
            && let Content::Other(prev) = &self.content
        {
            prev.update(cx, |p, cx| {
                let (chapters, now) = (p.chapters(), p.position().unwrap_or(0.0));
                let to = match command {
                    "next-chapter" => chapters.iter().map(|c| c.0).find(|&at| at > now + 0.05),
                    "prev-chapter" => chapters.iter().map(|c| c.0).rev().find(|&at| at < now - 1.0),
                    _ => command.strip_prefix("chapter-").and_then(|k| k.parse::<usize>().ok()).and_then(|k| chapters.get(k)).map(|c| c.0),
                };
                if let Some(at) = to {
                    p.seek_to(at, cx);
                }
            });
            return;
        }
        if matches!(command, "rotate-left" | "rotate-right" | "flip-h" | "flip-v" | "crop" | "crop-cancel" | "resize" | "revert") || (self.edit.is_some() && matches!(command, "undo" | "redo")) {
            return self.picture_command(command, cx);
        }
        if command == "copy" {
            if self.picture(cx)
                && let Content::Other(prev) = &self.content
                && !prev.read(cx).has_text_selection(cx)
            {
                self.ensure_editor(cx);
                if let Some(edit) = &self.edit {
                    let window = self.id;
                    let clipboard_at_start = olo_kit::clipboard::copies();
                    self.copying = Some(self.shared.copies.copy(&edit.editor, move |id, result| {
                        let result = result.map(|r| r.map(|png| olo_kit::ClipboardItem::new_data("image/png", png)));
                        to_hub(ToHub::Copied { window, id, clipboard_at_start, result });
                    }));
                    self.check_watch(cx);
                    to_hub(ToHub::CopyChanged);
                    cx.invalidate();
                }
                return;
            }
            self.shared.copies.supersede();
            to_hub(ToHub::CopyChanged);
        }
        // A text or a formatted document: its text copied, all of it
        // selected, found.
        if let Content::Other(prev) = &self.content
            && ((prev.read(cx).has_text() && matches!(command, "copy" | "select-all" | "find" | "find-again" | "find-previous"))
                || (prev.read(cx).has_picture_text(cx) && matches!(command, "copy" | "select-all")))
        {
            prev.update(cx, |p, cx| match command {
                "copy" => p.copy(cx),
                "select-all" => p.select_all(cx),
                "find" => p.open_find(cx),
                "find-again" => p.find_step(false, cx),
                _ => p.find_step(true, cx),
            });
            // (Its menu says what's found, and whether there's a selection.)
            cx.invalidate();
            return;
        }
        if command == "fullscreen" {
            // (Full screen is its own way of showing: Presentation, the
            // windowed one, ends as it begins.)
            self.presenting = false;
            self.request_full_screen(!self.wants_full_screen(cx), cx);
            cx.invalidate();
            return;
        }
        if command == "presentation" {
            self.presenting = !self.presenting;
            if self.full_screen_request.is_some() || cx.is_fullscreen() {
                // The window still has the screen's size. Fit the page
                // once app_server gives the window its own size back.
                self.request_full_screen(false, cx);
            } else {
                self.size_for_presentation(cx);
            }
            cx.invalidate();
            return;
        }
        if let Content::Other(prev) = &self.content
            && let Some(zoom) = match command {
                "video-actual" => Some(VideoZoom::Actual),
                "video-fit" => Some(VideoZoom::Fit),
                "video-fill" => Some(VideoZoom::Fill),
                _ => None,
            }
        {
            prev.update(cx, |p, cx| p.set_video_zoom(zoom, cx));
            cx.invalidate();
            return;
        }
        if let Content::Other(prev) = &self.content {
            prev.update(cx, |p, cx| {
                p.image_view().update(cx, |v, cx| match command {
                    "zoom-in" => v.zoom(Some(true), cx),
                    "zoom-out" => v.zoom(Some(false), cx),
                    "zoom-100" => v.set_scale(1.0, cx),
                    "zoom-fit" => v.zoom(None, cx),
                    _ => {}
                })
            });
            cx.invalidate();
            return;
        }
        let sig = command.strip_prefix("sign:").and_then(|k| k.parse::<usize>().ok()).and_then(|k| self.shared.signatures().get(k).cloned());
        let Content::Pdf(v) = &self.content else { return };
        v.update(cx, |v, cx| match command {
            "undo" => v.undo(cx),
            "redo" => v.redo(cx),
            "delete" => v.delete_selection(cx),
            "copy" => v.copy(cx),
            "select-all" => v.select_all(cx),
            "find" => v.open_find(cx),
            "find-again" => v.find_step(false, cx),
            "find-previous" => v.find_step(true, cx),
            "zoom-in" => v.zoom_step(true, cx),
            "zoom-out" => v.zoom_step(false, cx),
            "zoom-100" => v.set_zoom(1.0, None, cx),
            "fit-width" => v.set_fit(Fit::Width, cx),
            "fit-page" | "zoom-fit" => v.set_fit(Fit::Page, cx),
            "prev-page" => v.go_to_page(v.current_page.saturating_sub(1), cx),
            "next-page" => v.go_to_page(v.current_page + 1, cx),
            "first-page" => v.go_to_page(0, cx),
            "last-page" => v.go_to_page(v.geoms.len().saturating_sub(1), cx),
            "tool-select" => v.set_tool(Tool::Select, cx),
            "tool-text" => v.set_tool(Tool::Text, cx),
            "tool-draw" => v.set_tool(Tool::Draw, cx),
            c if c.starts_with("ink:") => {
                if let Some((_, rgb)) = c[4..].parse::<usize>().ok().and_then(|k| pdfview::INKS.get(k)) {
                    v.ink = *rgb;
                    cx.invalidate();
                }
            }
            _ => {
                if let Some(s) = sig {
                    v.place_signature(s.strokes, s.aspect, cx);
                }
            }
        });
        self.update_title(cx);
        cx.invalidate();
    }

    /// New Signature…: the pad, a window of this one's; what's signed is
    /// kept, and placed on this document.
    fn new_signature(&mut self, cx: &mut Cx<Self>) {
        if self.pad.is_some_and(|pad| pad.with(cx, |cx| cx.activate_window()).is_some()) {
            return;
        }
        let (doc, load) = (cx.view_ref(), self.load_id);
        let pad_done = move |sig: Option<Signature>, cx: &mut WindowCx| {
            let Some(sig) = sig else { return };
            doc.update(cx, move |d, cx| {
                if d.load_id != load {
                    return;
                }
                {
                    let mut signatures = d.shared.signatures();
                    signatures.push(sig.clone());
                    signature::store(&signatures);
                }
                to_hub(ToHub::Signatures);
                if let Content::Pdf(v) = &d.content {
                    v.update(cx, |v, cx| v.place_signature(sig.strokes, sig.aspect, cx));
                }
                cx.activate_window();
                cx.invalidate();
            });
        };
        let (w, h) = signature::PAD_SIZE;
        self.pad = olo_kit::open_window_here(cx, WindowOptions::new("New Signature", w, h).min_size(360.0, 200.0).child(), move |_| Pad::new(pad_done));
    }

    /// Editing a picture (an Image menu or Edit menu command).
    fn picture_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        if !self.picture(cx) {
            return;
        }
        self.ensure_editor(cx);
        let Content::Other(prev) = &self.content else { return };
        let image = prev.read(cx).image_view().downgrade();
        let Some(e) = self.edit.as_mut() else { return };
        match command {
            "rotate-left" => e.editor.push(Op::RotateLeft),
            "rotate-right" => e.editor.push(Op::RotateRight),
            "flip-h" => e.editor.push(Op::FlipHorizontal),
            "flip-v" => e.editor.push(Op::FlipVertical),
            "undo" => e.editor.undo(),
            "redo" => e.editor.redo(),
            "revert" => e.editor.revert(),
            "crop" => match e.crop.take() {
                Some(crop) => {
                    if let Some(op) = crop.op() {
                        e.editor.push(op);
                    }
                    image.update(cx, |v, _| v.set_still(false));
                }
                None => {
                    e.crop = Some(CropFrame::default());
                    image.update(cx, |v, cx| {
                        v.set_still(true);
                        v.zoom(None, cx);
                    });
                }
            },
            "crop-cancel" => {
                e.crop = None;
                image.update(cx, |v, _| v.set_still(false));
            }
            "resize" => {
                if self.resize.is_some_and(|window| window.with(cx, |cx| cx.activate_window()).is_some()) {
                    return;
                }
                let (size, doc, load) = (e.editor.size(), cx.view_ref(), self.load_id);
                self.resize = olo_kit::open_window_here(cx, WindowOptions::new("Adjust Size", 300.0, 168.0).min_size(300.0, 168.0).child(), move |cx| Resize::new(doc, load, size, cx));
                return;
            }
            _ => {}
        }
        // Rotating or flipping mid-crop would leave the frame on the old picture.
        if command != "crop" && command != "crop-cancel" && e.crop.take().is_some() {
            image.update(cx, |v, _| v.set_still(false));
        }
        self.update_title(cx);
        cx.invalidate();
    }

    /// Following a panel (`--follow`): the arrows step through the
    /// panel's list (it moves its selection, and says what to show), as
    /// Quick Look's do.
    fn follow_keys(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        let key = e.keystroke.key.as_str();
        if !self.shared.follow || e.keystroke.modifiers.modified() || !matches!(key, "up" | "down" | "left" | "right") {
            return;
        }
        // (← and → move a video's or a sound's time: `keys`.)
        if matches!(key, "left" | "right") && matches!(&self.content, Content::Other(p) if p.read(cx).has_media_time()) {
            return;
        }
        // (A field has the keyboard, Find's or a table's search: the
        // arrows are its own, or nothing: `keys`.)
        let field = match &self.content {
            Content::Other(p) => p.read(cx).field_focused(cx),
            Content::Pdf(v) => v.read(cx).field_focused(cx),
            _ => false,
        };
        if field {
            return;
        }
        ask_for_step(if matches!(key, "up" | "left") { -1 } else { 1 });
        cx.stop_propagation();
    }

    // Before movie menus followed the keyboard profile, Windows also
    // used Ctrl+Shift+Z for Redo. Keep it until the person changes Redo
    // or assigns that shortcut, even as the first of two presses.
    fn previous_video_redo(e: &KeyDownEvent) -> bool {
        use olo_kit::keys::{Shortcut, evdev, pressed, profile};
        use olo_protocol::{Chord, CommandKey, Keys, Platform};

        let z = evdev("z");
        if !pressed(&Shortcut::command(z).shifted(), &e.keystroke) {
            return false;
        }
        let p = profile();
        if p.platform != Platform::Windows || p.command_key != CommandKey::Control || p.shortcuts.contains_key("app.redo") {
            return false;
        }
        let layout = olo_protocol::letters::current();
        let Some(old) = layout.press(Chord { ctrl: true, shift: true, ..Chord::new(z) }) else { return false };
        !p.shortcuts.iter().any(|(id, keys)| {
            keys.iter().filter_map(|s| s.parse::<Keys>().ok()).any(|k| layout.press(k.first) == Some(old))
                && olo_protocol::app_keys::by_id(id).and_then(|entry| entry.app).is_none_or(|app| app == APP_ID)
        })
    }

    fn keys(&mut self, e: &KeyDownEvent, cx: &mut Cx<Self>) {
        // A clicker's start button sends F5 whatever the keyboard.
        if !self.shared.look && self.presents(cx) && olo_kit::keys::presses_another("present", &e.keystroke) {
            if !e.is_held {
                self.run("present", cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.video_edit.is_some() && e.keystroke.modifiers.control && e.keystroke.modifiers.shift && Self::previous_video_redo(e) && self.command("redo", cx) {
            cx.stop_propagation();
            return;
        }
        let key = e.keystroke.key.as_str();
        let plain = !e.keystroke.modifiers.modified();
        // A video or a sound: `>` a speed faster, `<` slower.
        if let Some(by) = olo_preview::kit::speed_key(&e.keystroke)
            && let Content::Other(prev) = &self.content
            && prev.read(cx).playback_rate().is_some()
        {
            prev.update(cx, |p, cx| p.step_playback_rate(by, cx));
            cx.invalidate();
            cx.stop_propagation();
            return;
        }
        // Editing a video: Delete cuts what's chosen; while cropping,
        // Return takes the frame and Escape puts it away.
        if let Some(e) = self.video_edit.as_mut()
            && plain
        {
            let handled = match key {
                "backspace" | "delete" if e.selection.is_some() || e.mark.is_some() => {
                    self.video_edit_command("edit-cut", cx);
                    true
                }
                "enter" if e.cropping.is_some() => {
                    self.video_edit_command("edit-crop", cx);
                    true
                }
                "escape" if e.cropping.is_some() => {
                    e.cropping = None;
                    cx.invalidate();
                    true
                }
                "space" if self.shared.look && e.cropping.is_some() => true,
                _ => false,
            };
            if handled {
                cx.stop_propagation();
                return;
            }
        }
        let cropping = self.edit.as_ref().is_some_and(|e| e.crop.is_some());
        if cropping && plain {
            let has_sel = self.edit.as_ref().and_then(|e| e.crop.as_ref()).is_some_and(|c| c.sel.is_some());
            match key {
                "escape" => self.picture_command("crop-cancel", cx),
                "enter" if has_sel => self.picture_command("crop", cx),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        // Space and Escape close a look after any unsaved edits are resolved.
        if self.shared.look && plain && matches!(key, "space" | "escape") {
            self.leave(After::Close, cx);
            cx.stop_propagation();
            return;
        }
        // A picture, a video, a PDF or a presentation: F full screen and
        // back, P Presentation and back, Escape back from either.
        if plain && matches!(&self.content, Content::Pdf(_))
            || plain && matches!(&self.content, Content::Other(p) if p.read(cx).is_image() || p.read(cx).is_video() || p.read(cx).pages_shown().is_some())
        {
            let full = self.wants_full_screen(cx);
            // (P plays and pauses a video.)
            let p_free = !matches!(&self.content, Content::Other(p) if p.read(cx).is_video());
            let command = match key {
                "f" => Some("fullscreen"),
                "escape" if full => Some("fullscreen"),
                "p" if p_free => Some("presentation"),
                "escape" if self.presenting => Some("presentation"),
                _ => None,
            };
            if let Some(command) = command {
                if !e.is_held || key == "escape" {
                    self.run(command, cx);
                }
                cx.stop_propagation();
                return;
            }
        }
        // Holding a menu shortcut should not switch modes on each repeat.
        // Look up the command so a reassigned key behaves the same way.
        if e.is_held
            && (!plain || olo_protocol::shortcuts::assignable_alone(cx.physical_keycode().unwrap_or_else(|| olo_kit::keys::evdev(key))))
            && matches!(olo_kit::menu::shortcut_command(cx, &e.keystroke).as_deref(), Some("fullscreen" | "presentation"))
        {
            cx.stop_propagation();
            return;
        }
        // A document shown a page at a time (full screen, Presentation):
        // every key a slide show takes turns its pages.
        let paged = match &self.content {
            Content::Pdf(v) => v.read(cx).show,
            Content::Other(p) => p.read(cx).one_page(),
            _ => false,
        };
        if paged && !(e.keystroke.modifiers.control || e.keystroke.modifiers.alt || e.keystroke.modifiers.platform) {
            let back = e.keystroke.modifiers.shift;
            match key {
                "space" | "enter" if back => self.run("prev-page", cx),
                "right" | "down" | "pagedown" | "space" | "enter" => self.run("next-page", cx),
                "left" | "up" | "pageup" | "backspace" => self.run("prev-page", cx),
                "home" => self.run("first-page", cx),
                "end" => self.run("last-page", cx),
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        match &self.content {
            // An arrow scrolls what's shown where it's larger than the
            // window that way (a picture zoomed in pans), and else opens
            // the file before or after: by its size, never by where it's
            // scrolled, so a key held at its end stays in it. A field in
            // it keeps ← → Home and End, and ↑ and ↓ do nothing there.
            Content::Other(prev) if plain && prev.read(cx).field_focused(cx) => match key {
                "up" | "down" => cx.stop_propagation(),
                "pageup" | "pagedown" => {
                    let forward = key == "pagedown";
                    prev.update(cx, move |p, cx| p.scroll_page(forward, cx));
                    cx.stop_propagation();
                }
                _ => {}
            },
            Content::Failed(_) if plain && matches!(key, "up" | "down" | "left" | "right") => {
                self.step(if matches!(key, "left" | "up") { -1 } else { 1 }, cx);
                cx.stop_propagation();
            }
            Content::Other(prev) if plain && matches!(key, "up" | "down" | "left" | "right" | "space" | "p") => {
                // A video or a sound: ← and → move its time by 10 s, ↑ and ↓
                // go to the next file.
                let media = prev.read(cx).has_media_time();
                let (wide, tall) = prev.read(cx).overflow(cx);
                let forward = matches!(key, "down" | "right");
                match key {
                    "left" if media => {
                        prev.update(cx, |p, cx| p.skip(-PreviewView::SKIP_SECS, cx));
                    }
                    "right" if media => {
                        prev.update(cx, |p, cx| p.skip(PreviewView::SKIP_SECS, cx));
                    }
                    "up" | "down" if tall => prev.update(cx, move |p, cx| p.scroll_step(false, forward, cx)),
                    "left" | "right" if wide => prev.update(cx, move |p, cx| p.scroll_step(true, forward, cx)),
                    "left" | "up" => self.step(-1, cx),
                    "right" | "down" => self.step(1, cx),
                    "space" | "p" if media => {
                        prev.update(cx, |p, cx| p.toggle_playback(cx));
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }
            // A PDF in a window: the arrows as for any document. A form's
            // field, or Find's, keeps ← → Home and End.
            Content::Pdf(v) if plain && matches!(key, "up" | "down" | "left" | "right") => {
                let forward = matches!(key, "down" | "right");
                let (field, (wide, tall)) = {
                    let v = v.read(cx);
                    (v.field_focused(cx), v.overflow())
                };
                match key {
                    "left" | "right" if field => return,
                    "up" | "down" if field => {}
                    "up" | "down" if tall => v.update(cx, move |v, cx| v.scroll_step(false, forward, cx)),
                    "left" | "right" if wide => v.update(cx, move |v, cx| v.scroll_step(true, forward, cx)),
                    "left" | "up" => self.step(-1, cx),
                    _ => self.step(1, cx),
                }
                cx.stop_propagation();
            }
            Content::Pdf(v) if plain && matches!(key, "home" | "end") && v.read(cx).field_focused(cx) => {}
            Content::Pdf(_) if plain => {
                match key {
                    "pageup" => self.run("prev-page", cx),
                    "pagedown" => self.run("next-page", cx),
                    "home" => self.run("first-page", cx),
                    "end" => self.run("last-page", cx),
                    "delete" | "backspace" => self.run("delete", cx),
                    _ => return,
                }
                cx.stop_propagation();
            }
            // A presentation: its pages by the same keys.
            Content::Other(p) if plain && p.read(cx).pages_shown().is_some() => {
                match key {
                    "pageup" => self.run("prev-page", cx),
                    "pagedown" => self.run("next-page", cx),
                    "home" => self.run("first-page", cx),
                    "end" => self.run("last-page", cx),
                    _ => return,
                }
                cx.stop_propagation();
            }
            // Anything else taller than the window: a page, the top, the
            // end. Nothing where it all shows.
            Content::Other(p) if plain && matches!(key, "pageup" | "pagedown" | "home" | "end") && p.read(cx).overflow(cx).1 => {
                let forward = matches!(key, "pagedown" | "end");
                if matches!(key, "pageup" | "pagedown") {
                    p.update(cx, move |p, cx| p.scroll_page(forward, cx));
                } else {
                    p.update(cx, move |p, cx| p.scroll_end(forward, cx));
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    /// The PDF toolbar: tools, Sign, zoom and where you are.
    fn toolbar(&self, v: &Child<PdfView>, cx: &Cx<Self>) -> Element {
        let pv = v.read(cx);
        let editable = pv.edits() && pv.loaded();
        let cmd = |c: &'static str| cx.listener(move |d: &mut Doc, _: &ClickEvent, cx| d.run(c, cx));
        let page = pv.loaded().then(|| olo_kit::tr!("Page {} of {}", pv.current_page + 1, pv.geoms.len()));
        let width = |text: olo_kit::SharedString| f32::from(style::text_width(text, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))).ceil();
        let page_w = page.as_ref().map_or(0.0, |s| width(s.clone().into()));
        let mut left = div().flex().flex_shrink_0().items_center().gap(px(m::TIGHT));
        let folded = f32::from(cx.viewport_size().width) < tools_fold(page_w);
        if folded {
            let choices = PDF_TOOLS.iter().map(|(label, _, _)| (*label).into()).collect();
            let current = PDF_TOOLS.iter().position(|(_, tool, _)| *tool == pv.tool).unwrap();
            left = left.child(MenuField::new("pdf-tool", choices, current).name("Tool").enabled(editable).on_change(cx.listener(|d: &mut Doc, i: &usize, cx| d.run(PDF_TOOLS[*i].2, cx))));
        } else {
            // (Which tool: one of three, the kit's segmented control.)
            let current = PDF_TOOLS.iter().position(|(_, tool, _)| *tool == pv.tool).unwrap_or(0);
            left = left.child(
                SegmentedControl::new("pdf-tool", PDF_TOOLS.iter().map(|(label, _, _)| *label), current)
                    .enabled(editable)
                    .on_choose(cx.listener(|d: &mut Doc, i: &usize, cx| d.run(PDF_TOOLS[*i].2, cx))),
            );
        }
        // Sign…: its menu under the button.
        left = left.child(div().w(px(m::SPACING))).child(Button::new("Sign…").min_width(SIGN_WIDTH).enabled(editable).on_click(cx.listener(|d: &mut Doc, _: &ClickEvent, cx| {
            let (sign, at, me) = (d.shared.sign_menu(""), cx.listener_bounds(), cx.view_ref());
            olo_kit::menu::popup(cx, sign, at, Corner::BottomLeft, move |cmd, cx| {
                let cmd = cmd.to_owned();
                me.update(cx, move |d, cx| d.run(&cmd, cx));
            });
        })));
        let read_only = (pv.loaded() && !pv.editable).then(|| olo_kit::words::tr("Read only"));
        let read_only_w = read_only.map_or(0.0, |s| width(s.into()));
        // The page and zoom as the pages have them (they tell when
        // either changes: `pdfview::Changed`).
        let pct = format!("{}%", (pv.zoom * 100.0).round());
        let info = canvas(move |g, b| {
            let p = theme::palette();
            let dim = style::disabled_text(&p);
            let Some(page) = &page else { return };
            let (show_page, show_note) = pdf_info_fits(b.size.width.into(), page_w, read_only_w);
            if show_page {
                let at = style::label(g, b.right(), b.center().y, Align::Right, page.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), dim);
                agent::record(g, agent::Node::label(page.clone(), at));
                let x = at.left() - px(2.0 * m::SPACING);
                if let Some(note) = read_only.filter(|_| show_note) {
                    let at = style::label(g, x, b.center().y, Align::Right, note, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), dim);
                    agent::record(g, agent::Node::label(note, at));
                }
            }
        })
        .flex_1()
        .h(px(m::CONTROL_HEIGHT));
        let zoom_label = canvas(move |g, b| {
            let p = theme::palette();
            let at = style::label(g, b.center().x, b.center().y, Align::Center, pct.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::c(p.panel_text));
            agent::record(g, agent::Node::label(pct.clone(), at));
        })
        .w(px(ZOOM_LABEL_WIDTH))
        .h(px(m::CONTROL_HEIGHT));
        let right = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(m::TIGHT))
            .child(Button::new("−").min_width(ZOOM_BUTTON_WIDTH).on_click(cmd("zoom-out")))
            .child(zoom_label)
            .child(Button::new("+").min_width(ZOOM_BUTTON_WIDTH).on_click(cmd("zoom-in")));
        let ground = canvas(|g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline_above(g, b.left(), b.right(), b.bottom(), style::shade(&p, p.panel_background, 1.3));
        })
        .absolute()
        .inset_0();
        // The menu field's text starts under File's. Its edge and its
        // text are snapped separately, also at 1.25× and 1.75×.
        let s = cx.scale_factor();
        let inset = if folded { ((m::WINDOW_INSET * s).round() - (m::TEXT_INSET * s).round()) / s } else { m::SPACING };
        div()
            .relative()
            .h(px(m::TOOLBAR_HEIGHT))
            .w_full()
            .pl(px(inset))
            .pr(px(m::SPACING))
            .flex()
            .items_center()
            .gap(px(m::SPACING))
            .child(ground)
            .child(left)
            .child(info)
            .child(right)
            .into_any_element()
    }

    /// Stop the old document's worker when the window closes or changes files.
    fn retire_trim(&mut self) {
        if let Some(cancel) = self.trimming.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn can_save_trim((from, to): (f64, f64)) -> bool {
        // A handle can land at 0.4 on a clip ending at 0.5. Subtracting
        // those times rounds the permitted tenth of a second down.
        to > from && to - from + f64::EPSILON * to >= 0.1
    }

    /// Trim… puts handles on the timeline. A worker copies the selected
    /// stretch without encoding it again and returns the name it saved.
    fn trim_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        if let Some(cancel) = &self.trimming {
            if command == "trim-cancel" {
                cancel.store(true, Ordering::Relaxed);
            }
            return;
        }
        if self.opening_video || self.video_edit.is_some() {
            return;
        }
        let Content::Other(prev) = &self.content else { return };
        match command {
            "trim" if self.shared.activity().upgrading => return,
            "trim" => prev.update(cx, |p, cx| p.set_trimming(true, cx)),
            "trim-cancel" => prev.update(cx, |p, cx| p.set_trimming(false, cx)),
            _ => {
                let Some((from, to)) = prev.read(cx).trimming().filter(|&range| Self::can_save_trim(range)) else { return };
                // Reserve the worker before changing the handles. An
                // upgrade must either wait for it or prevent it starting.
                let saving = {
                    let mut activity = self.shared.activity();
                    if activity.upgrading {
                        return;
                    }
                    activity.flag(true)
                };
                prev.update(cx, |p, cx| {
                    // Keep the player for Cancel Trimming and for a retry if the save fails.
                    if p.playing_video() {
                        p.toggle_playback(cx);
                    }
                    p.set_trimming(false, cx);
                });
                let cancel = Arc::new(AtomicBool::new(false));
                self.trimming = Some(cancel.clone());
                let (src, source, done, load) = (self.path.clone(), self.shown_file(cx), cx.messenger(), self.load_id);
                // If the last window closes, let the worker remove its draft before Viewer exits.
                let hold = olo_kit::expect_window();
                std::thread::spawn(move || {
                    let result = video_edit::trim_new(&src, source, from, to, &cancel);
                    done.send(DocMsg::Trimmed(load, result));
                    drop(saving);
                    olo_kit::upgrade_may_be_free();
                    drop(hold);
                });
            }
        }
        cx.invalidate();
    }

    /// While trimming: Cancel and Trim, floating over the bottom of the
    /// picture, above the timeline.
    fn trim_bar(&self, prev: &Child<PreviewView>, cx: &Cx<Self>) -> Option<Element> {
        let (from, to) = prev.read(cx).trimming()?;
        let bw = m::BUTTON_MIN_WIDTH;
        let kept = olo_kit::tr!("{} kept", olo_preview::media::format_duration(to - from));
        let p = theme::palette();
        Some(
            div()
                .absolute()
                .bottom(px(olo_preview::kit::UNDER_VIDEO + m::SPACING))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(m::SPACING))
                        .p(px(6.0))
                        .rounded(px(6.0))
                        .bg(style::c(p.scrim))
                        .child(olo_kit::widgets::StringView::new(kept).color(style::c(p.desktop_text)))
                        .child(Button::new("Cancel").min_width(bw).on_click(cx.listener(|d: &mut Doc, _: &ClickEvent, cx| d.trim_command("trim-cancel", cx))))
                        .child(
                            Button::new("Trim")
                                .default(true)
                                .min_width(bw)
                                .enabled(Self::can_save_trim((from, to)) && !self.shared.activity().upgrading)
                                .on_click(cx.listener(|d: &mut Doc, _: &ClickEvent, cx| d.trim_command("trim-save", cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The picture's crop frame, over the preview, and its Crop and
    /// Cancel buttons.
    fn crop_overlay(&self, prev: &Child<PreviewView>, cx: &Cx<Self>) -> Option<Element> {
        let e = self.edit.as_ref()?;
        let crop = e.crop.clone()?;
        let full = e.editor.size();
        let (shown, view) = prev.read(cx).image_view().read(cx).picture_bounds()?;
        let frame = crop.clone();
        let paint = canvas(move |g, b| {
            frame.note_cursors(g, b, shown, full);
            frame.paint(g, view, shown, full);
        })
        .absolute()
        .inset_0();
        let pointer = div()
            .id("crop")
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |d: &mut Doc, e: &MouseDownEvent, cx| {
                    if let Some(c) = d.edit.as_mut().and_then(|e| e.crop.as_mut()) {
                        c.press(e.position, shown, full);
                        d.crop_press = Some(false);
                        cx.invalidate();
                    }
                    cx.stop_propagation();
                }),
            )
            // (A drag's alone: the pointer's shapes are the drawing's
            // cursor areas, `CropFrame::note_cursors`.)
            .moves_matter_while_pressed()
            .on_mouse_move(cx.listener(move |d: &mut Doc, e: &MouseMoveEvent, cx| {
                let Some(c) = d.edit.as_mut().and_then(|e| e.crop.as_mut()) else { return };
                if e.pressed_button == Some(MouseButton::Left) && d.crop_press.is_some() {
                    d.crop_press = Some(true);
                    if c.drag_to(e.position, shown, full) {
                        cx.invalidate();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|d: &mut Doc, _: &MouseUpEvent, cx| {
                    let moved = d.crop_press.take().unwrap_or(false);
                    if let Some(c) = d.edit.as_mut().and_then(|e| e.crop.as_mut()) {
                        c.release(moved);
                        cx.invalidate();
                    }
                }),
            );
        // The crop frame treats a click outside the selection as a request
        // to clear it. Keep presses on the buttons out of that handler.
        let has_sel = crop.sel.is_some();
        let bw = m::BUTTON_MIN_WIDTH;
        let buttons = div().absolute().bottom(px(m::SPACING)).left_0().right_0().flex().justify_center().child(
            div()
                .occlude()
                .flex()
                .gap(px(m::SPACING))
                .p(px(6.0))
                .rounded(px(6.0))
                .bg(style::c(theme::palette().scrim))
                .child(Button::new("Cancel").min_width(bw).on_click(cx.listener(|d: &mut Doc, _: &ClickEvent, cx| d.picture_command("crop-cancel", cx))))
                .child(Button::new("Crop").default(true).min_width(bw).enabled(has_sel).on_click(cx.listener(|d: &mut Doc, _: &ClickEvent, cx| d.picture_command("crop", cx)))),
        );
        // Over the preview, not after it.
        Some(div().absolute().inset_0().child(paint).child(pointer).child(buttons).into_any_element())
    }
}

impl View for Doc {
    type Message = DocMsg;

    fn message(&mut self, message: DocMsg, cx: &mut Cx<Self>) {
        match message {
            DocMsg::Pdf(load, _, ev) if load == self.load_id => self.pdf_event(ev, cx),
            // A file shown before couldn't be written as asked (Save As,
            // Export Flattened PDF, another file shown meanwhile): said of
            // it, and nothing of it reaches the file shown now. The rest
            // of what its worker sends is for a view that's gone.
            DocMsg::Pdf(_, name, Event::SaveFailed { reason, .. }) => self.error(save_alert(&name, &reason), cx),
            DocMsg::Pdf(..) => {}
            DocMsg::Stat(load, _) if load != self.load_id => {}
            DocMsg::Stat(_, found) => {
                self.found(found.as_ref().map(|(meta, _)| meta), cx);
                self.stat(found.map(|(_, item)| item), cx);
            }
            DocMsg::Siblings(path, list) => {
                if self.path == path {
                    self.siblings = list;
                    // (Go ▸ Previous and Next File follow.)
                    cx.invalidate();
                }
            }
            DocMsg::Edit(load, ev) if load == self.load_id => self.edit_event(ev, cx),
            DocMsg::Edit(_, EditEvent::SaveFailed { from, reason, .. }) => self.error(save_alert(&file_name(&from), &reason), cx),
            DocMsg::Edit(..) => {}
            DocMsg::CopyChanged => {
                if let Some(id) = self.copying
                    && !self.shared.copies.current(id)
                {
                    self.message(DocMsg::CopyFinished(id, None), cx);
                }
            }
            DocMsg::CopyFinished(id, error) => {
                if self.copying == Some(id) {
                    self.copying = None;
                    cx.invalidate();
                    self.act_idle(cx);
                    let close = std::mem::take(&mut self.close_after_copy);
                    if let Some(e) = error {
                        let message = match e {
                            edit::CopyError::WorkerGone => olo_kit::tr!("This picture wasn’t copied. Close this window and open the picture again.").to_owned(),
                            edit::CopyError::Picture(why) => olo_kit::tr!("This picture can’t be copied: {}.", why),
                        };
                        let doc = cx.view_ref();
                        let load = self.load_id;
                        let alert = open_alert(cx, "Viewer", "warning", &message, &["OK"], move |_, cx| {
                            if close {
                                doc.update(cx, move |d, cx| {
                                    if d.load_id == load {
                                        d.leave(After::Close, cx);
                                    }
                                });
                            }
                        });
                        if alert.is_some() {
                            return;
                        }
                    }
                    if close {
                        self.leave(After::Close, cx);
                    }
                }
            }
            DocMsg::OnDisk(paths) => self.on_disk_changed(&paths, cx),
            DocMsg::Now(load, known, now) if load == self.load_id => self.is_now(known, now, cx),
            DocMsg::Now(..) => {}
            DocMsg::LookAt(path) => self.leave(After::Open(path), cx),
            DocMsg::LookOver => self.leave(After::Close, cx),
            DocMsg::Written(load, to, result) => {
                let written = result.map_err(|why| self.error(save_alert(&file_name(&to), &why), cx));
                match written {
                    _ if load != self.load_id => {}
                    Ok(file) => self.save_finished(AS_IT_IS, to, false, Some(file), cx),
                    Err(()) => self.save_failed(AS_IT_IS, cx),
                }
            }
            DocMsg::Trimmed(load, result) if load == self.load_id => {
                self.trimming = None;
                match result {
                    // The trimmed copy shown in this window.
                    Ok(path) => self.leave(After::Open(path), cx),
                    Err(e) if e == "cancelled" => {}
                    Err(e) => self.error(olo_kit::tr!("The video couldn’t be trimmed.\n\n{}", e), cx),
                }
                self.settled(cx);
                cx.invalidate();
            }
            DocMsg::Trimmed(..) => {}
            m @ DocMsg::Exported(id, ..) => {
                let ok = matches!(m, DocMsg::Exported(_, Ok(_), _));
                self.video_edit_message(m, cx);
                self.act_export_ended(id, cx);
                self.act_export_done(id, ok);
            }
            m @ (DocMsg::EditPicture(..) | DocMsg::EditPicturesFailed(..) | DocMsg::EditPeaks(..) | DocMsg::ExportProgress(..)) => self.video_edit_message(m, cx),
            DocMsg::RowExported(id, end, edits) => {
                let ok = !matches!(end, save_all::RowEnd::Failed(_));
                self.row_exported(id, end, edits, cx);
                self.act_export_ended(id, cx);
                self.act_export_done(id, ok);
            }
            DocMsg::Act(word) => self.act_message(word, cx),
            DocMsg::ActOver => self.act_over(),
            DocMsg::PanelCancelled(load, After::Act(turn)) if load == self.load_id => self.act_one(turn, olo_kit::save_all::OneWord::Ended),
            DocMsg::PanelCancelled(..) => {}
            DocMsg::Chosen(load, purpose, path, after) if load == self.load_id || purpose == Purpose::Open => self.chosen(purpose, path, after, cx),
            DocMsg::Chosen(..) => {}
            DocMsg::VideoOpened(load, opened) => self.video_opened(load, opened, cx),
            DocMsg::EditVideo(request) => {
                if matches!(&self.content, Content::Other(prev) if prev.read(cx).is_video()) {
                    self.edit_video_for(request, cx);
                } else {
                    self.pending_edit = Some(request);
                }
            }
            DocMsg::Signatures => cx.invalidate(),
            DocMsg::DragReady(press, drag) => {
                if press.upgrade().is_some() {
                    self.dragging = None;
                    if let Some(drag) = drag {
                        olo_kit::dnd::start(cx, drag, |_| DocMsg::Dragged);
                    }
                    cx.invalidate();
                }
            }
            DocMsg::Present(start) => self.present(start, cx),
            DocMsg::Talk(id, word) => self.talk_word(id, word, cx),
            DocMsg::SlidesWritten(written) => self.slides_written(written, cx),
            DocMsg::Dragged => {}
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        // For a two-step shortcut app_server sends the profile command.
        // Use the enabled item in the current video menu, as a single key does.
        if matches!(command, "zoom-100" | "zoom-fit" | "toggle-video-edit" | "undo" | "redo" | "cut" | "crop" | "export") && matches!(&self.content, Content::Other(p) if p.read(cx).is_video()) {
            let target = self.menus(cx).into_iter().flat_map(|menu| menu.items).find_map(|item| match item {
                olo_kit::MenuItem::Action(a) if a.enabled && a.keyed_as == Some(command) => Some(a.command),
                _ => None,
            });
            let Some(target) = target else { return false };
            self.run(&target, cx);
            return true;
        }
        self.run(command, cx);
        true
    }

    /// The window's close: asks about unsaved changes first.
    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.copying.is_some() || self.writes_pending() || self.save_question.is_some() || self.video_edit.is_some() || self.dirty(cx) {
            self.leave(After::Close, cx);
            return false;
        }
        true
    }

    fn displays_changed(&mut self, cx: &mut Cx<Self>) {
        self.talk_displays_changed(cx);
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.dragging = None;
        self.end_talk(cx);
        self.retire_trim();
        self.retire_video_editor(cx);
        self.close_panels(cx);
        self.busy_said.store(false, Ordering::Relaxed);
        to_hub(ToHub::Closed(self.id));
    }

    /// The file it shows and how fast it plays, kept for an upgrade (a
    /// look isn't kept).
    fn save_state(&mut self, cx: &mut Cx<Self>) -> Option<String> {
        if self.shared.look {
            return None;
        }
        let speed = match &self.content {
            Content::Other(p) => p.read(cx).chosen_rate(),
            _ => self.speed,
        };
        // A clean video reopens in the player, without the timeline.
        let keep = if self.video_edit.is_some() || self.timeline_size.is_some() {
            self.video_player_size(cx)
        } else {
            (!self.presenting && !cx.is_fullscreen()).then(|| self.before_presenting.unwrap_or_else(|| cx.whole_point_window_size()))
        };
        let shown = Shown {
            recording: self.recording.map(|id| SavedRecording { id, edit: self.pending_edit.is_some() || self.opening_video }),
            page: match &self.content {
                Content::Pdf(v) => v.read(cx).current_page,
                Content::Other(p) => p.read(cx).pages_shown().map_or(0, |(_, at)| at),
                _ => 0,
            },
            presenting: self.presenting,
            before: self.before_presenting.map(|s| (f32::from(s.width), f32::from(s.height))),
            size: keep.map(|s| (f32::from(s.width), f32::from(s.height))),
            talk: self.talk_saved(),
        };
        serde_json::to_string(&SavedDoc { file: self.path.clone(), speed, shown }).ok()
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        // The document has the keyboard (else the window's frame takes
        // it, and the arrows and Space never reach it).
        self.focus.focus_if_none(cx);
        self.check_watch(cx);
        self.full_screen_state(cx.is_fullscreen(), cx);
        self.follow_timeline_size(cx);
        // A PDF full screen or in Presentation is a page at a time.
        let show = self.fullscreen || self.presenting;
        if let Content::Pdf(v) = &self.content
            && v.read(cx).show != show
        {
            v.update(cx, |v, cx| v.set_show(show, cx));
        }
        // (An edit undone leaves nothing unsaved either.)
        self.settled(cx);
        // A presentation's slides are one at a time then too.
        if let Content::Other(p) = &self.content
            && p.read(cx).pages_shown().is_some()
        {
            p.update(cx, |p, cx| p.show_one_page(show, cx));
        }
        // A playing video keeps the screen awake, and so does a document
        // shown a page at a time: the room looks at it, and nobody types.
        let paged = show && (matches!(self.content, Content::Pdf(_)) || matches!(&self.content, Content::Other(p) if p.read(cx).pages_shown().is_some()));
        let awake = paged || matches!(&self.content, Content::Other(p) if p.read(cx).playing_video());
        if awake != self.awake {
            self.awake = awake;
            cx.set_keep_awake(awake);
        }
        if matches!(self.content, Content::Pdf(_)) {
            self.update_title(cx);
        }
        let bar = MenuBar::of(self, cx, |v, cx| v.menus(cx));
        let p = theme::palette();
        let editing = self.video_edit_area(cx);
        let body: Element = match &self.content {
            Content::Loading => div().size_full().bg(style::c(p.panel_background)).into_any_element(),
            Content::Failed(e) => {
                let e = e.clone();
                canvas(move |g, b| {
                    let p = theme::palette();
                    g.paint_quad(olo_kit::fill(b, style::c(p.panel_background)));
                    let at = style::label_fit(
                        g,
                        b.center().x,
                        b.center().y,
                        Align::Center,
                        e.clone(),
                        style::PLAIN_SIZE,
                        style::ui_font(FontWeight::NORMAL),
                        style::failure_ink(&p, p.panel_background),
                        b.size.width - px(2.0 * m::WINDOW_INSET),
                    );
                    agent::record(g, agent::Node::label(e.clone(), at));
                })
                .size_full()
                .into_any_element()
            }
            Content::Other(prev) => {
                let mut area = div().relative().size_full();
                area = match editing {
                    Some((timeline, bar, crop)) => {
                        let mut video = div().relative().flex_1().min_w_0().min_h_0().child(prev);
                        if let Some(crop) = crop {
                            video = video.child(crop);
                        }
                        // In a short tile the timeline and two rows of controls
                        // would take the picture's place. Put them beside it.
                        let fixed = olo_kit::menu::BAR_HEIGHT + olo_preview::kit::UNDER_VIDEO + video_edit::TIMELINE_H + 2.0 * video_edit::BAR_H;
                        if !show && cx.viewport_size().height < px(fixed) {
                            let panel = div().flex_1().min_w_0().flex().flex_col().child(timeline).child(bar);
                            area.flex().gap(px(m::SPACING)).bg(style::c(p.panel_background)).child(video).child(panel)
                        } else {
                            area.flex().flex_col().child(video).child(timeline).child(bar)
                        }
                    }
                    // Quick Look has its own footer. Viewer needs the same
                    // search limit next to the rows it can actually show.
                    None if matches!(prev.read(cx).body(), Some(Body::Table { limited: true, .. })) => {
                        let notice = olo_kit::widgets::StringView::new(prev.read(cx).note()).wrap(true).small(true);
                        area.flex()
                            .flex_col()
                            .child(div().flex_1().min_h_0().child(prev))
                            .child(div().flex_shrink_0().bg(style::c(p.panel_background)).px(px(m::WINDOW_INSET)).py(px(m::TIGHT)).child(notice))
                    }
                    None => {
                        let mut area = area.child(prev);
                        if let Some(overlay) = self.crop_overlay(prev, cx) {
                            area = area.child(overlay);
                        }
                        area
                    }
                };
                if let Some(bar) = self.trim_bar(prev, cx) {
                    area = area.child(bar);
                }
                if self.copying.is_some() || self.dragging.is_some() || self.edit.as_ref().is_some_and(|e| e.editor.busy || e.editor.saving) {
                    let spin = canvas(|g, b| {
                        let p = theme::palette();
                        style::spinner(g, point(b.right() - px(20.0), b.top() + px(20.0)), 9.0, style::disabled_text(&p));
                    })
                    .absolute()
                    .inset_0();
                    area = area.child(spin);
                }
                area.into_any_element()
            }
            Content::Pdf(v) => {
                // (Its tool bar isn't part of a page shown by itself.)
                let toolbar = (!show).then(|| self.toolbar(v, cx));
                let pages: Element = if v.read(cx).loaded() { v.element() } else { div().size_full().bg(style::c(p.panel_background)).into_any_element() };
                div().size_full().flex().flex_col().children(toolbar).child(div().flex_1().min_h_0().child(pages)).into_any_element()
            }
        };
        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|d: &mut Doc, e: &KeyDownEvent, cx| d.keys(e, cx)))
            .on_window_mouse_up(cx.listener(|d: &mut Doc, event: &MouseUpEvent, cx| {
                if event.button == MouseButton::Left && d.dragging.take().is_some() {
                    cx.invalidate();
                }
            }))
            // A look following its panel: its arrows are the panel's, before
            // what it shows (a text, a PDF) takes them to scroll.
            .capture_key_down(cx.listener(|d: &mut Doc, e: &KeyDownEvent, cx| d.follow_keys(e, cx)));
        let root = if self.shared.view_only {
            root
        } else {
            root.on_drop(|paths: &ExternalPaths, _| {
                for p in paths.paths() {
                    to_hub(ToHub::Open(p.to_path_buf()));
                }
            })
        };
        root
            // (Full screen and in Presentation, the bar's still there for
            // its keys, but none of it shows.)
            .child(if show { div().h(px(0.0)).overflow_hidden().child(bar) } else { div().child(bar) })
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

/// Adjust Size for a picture: width and height as typed, kept in
/// proportion if asked.
struct Resize {
    doc: ViewRef<Doc>,
    load: u64,
    size: (u32, u32),
    w: Child<TextField>,
    h: Child<TextField>,
    keep: bool,
}

impl Resize {
    fn new(doc: ViewRef<Doc>, load: u64, size: (u32, u32), cx: &mut Cx<Self>) -> Resize {
        let w = text_field(cx, |f| f.name("Width"));
        let h = text_field(cx, |f| f.name("Height"));
        w.update(cx, |f, cx| f.set_text(size.0.to_string(), cx));
        h.update(cx, |f, cx| f.set_text(size.1.to_string(), cx));
        w.focus(cx);
        // Keep the other side in proportion as one is typed.
        cx.subscribe(&w, |r: &mut Resize, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Typed(_))
                && r.keep
                && let Ok(v) = r.w.read(cx).text().trim().parse::<u32>()
            {
                let ratio = r.size.1 as f64 / r.size.0.max(1) as f64;
                let h = ((v as f64 * ratio).round() as u32).max(1).to_string();
                r.h.update(cx, |f, cx| f.set_text(h, cx));
            }
            cx.invalidate();
        });
        cx.subscribe(&h, |r: &mut Resize, e: &TextFieldEvent, cx| {
            if matches!(e, TextFieldEvent::Typed(_))
                && r.keep
                && let Ok(v) = r.h.read(cx).text().trim().parse::<u32>()
            {
                let ratio = r.size.1 as f64 / r.size.0.max(1) as f64;
                let w = ((v as f64 / ratio).round() as u32).max(1).to_string();
                r.w.update(cx, |f, cx| f.set_text(w, cx));
            }
            cx.invalidate();
        });
        Resize { doc, load, size, w, h, keep: true }
    }

    fn values(&self, cx: &WindowCx) -> Option<(u32, u32)> {
        match (self.w.read(cx).text().trim().parse::<u32>(), self.h.read(cx).text().trim().parse::<u32>()) {
            (Ok(a), Ok(b)) if (1..=65_535).contains(&a) && (1..=65_535).contains(&b) => Some((a, b)),
            _ => None,
        }
    }

    fn done(&mut self, apply: bool, cx: &mut Cx<Self>) {
        if apply && let Some((w, h)) = self.values(cx) {
            let load = self.load;
            self.doc.update(cx, move |d, cx| {
                if d.load_id == load
                    && let Some(e) = &mut d.edit
                {
                    e.editor.push(Op::Resize { w, h });
                    d.update_title(cx);
                    cx.invalidate();
                }
            });
        }
        cx.close_window();
    }
}

impl View for Resize {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let ok = self.values(cx).is_some();
        let now = format!("Now {} × {} pixels.", self.size.0, self.size.1);
        let field = |label: &'static str, f: &Child<TextField>| {
            div().flex().items_center().h(px(m::CONTROL_HEIGHT)).child(div().w(px(60.0)).child(label)).child(div().w(px(110.0)).child(TextControl::new(cx, f)))
        };
        div()
            .size_full()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .on_key_down(cx.listener(|r: &mut Resize, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    r.done(false, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().text_color(style::disabled_text(&theme::palette())).child(now))
            .child(field("Width:", &self.w))
            .child(field("Height:", &self.h))
            .child(CheckBox::new("Keep proportions", self.keep).on_toggle(cx.listener(|r: &mut Resize, on: &bool, cx| {
                r.keep = *on;
                cx.invalidate();
            })))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(m::SPACING))
                    .child(Button::new("Cancel").on_click(cx.listener(|r: &mut Resize, _: &ClickEvent, cx| r.done(false, cx))))
                    .child(Button::new("Resize").default(true).enabled(ok).on_click(cx.listener(|r: &mut Resize, _: &ClickEvent, cx| r.done(true, cx)))),
            )
            .into_any_element()
    }
}

/// Dragging the document out (from a picture that fits the window): the
/// file, and for a common picture format its bytes too, for programs that
/// take an image rather than a file.
fn file_drag(path: &Path, shown: Option<files::Identity>, press: &Weak<()>) -> Option<olo_kit::OutgoingDrag> {
    use std::io::Read;

    const MAX_IMAGE: u64 = 16 << 20;
    #[cfg(test)]
    key_tests::answers(path);
    if press.strong_count() == 0 {
        return None;
    }
    let mut drag = olo_kit::dnd::files(&[path.to_path_buf()], true, false);
    let mime = olo_xdg::mime::for_path(path);
    if matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp") {
        let entry = files::entry::Entry::open_to_read(path).ok()??;
        let file = entry.read_file().ok()?;
        let source = files::Identity::of(&file.metadata().ok()?);
        if shown.is_some_and(|shown| source != shown) || press.strong_count() == 0 {
            return None;
        }
        let mut bytes = Vec::new();
        let read = source.size <= MAX_IMAGE && (&file).take(MAX_IMAGE + 1).read_to_end(&mut bytes).is_ok();
        if press.strong_count() == 0 || files::Identity::of(&std::fs::metadata(path).ok()?) != source {
            return None;
        }
        if read && bytes.len() as u64 <= MAX_IMAGE {
            // A folder takes the file, an editor the picture.
            drag.types.push((mime, Arc::from(bytes)));
        }
    }
    Some(drag)
}

/// View ▸ Playback Speed: slower and faster (`<` and `>`), then each
/// speed, the one playing checked.
fn speed_menu(rate: f64) -> Menu {
    let speeds = PreviewView::SPEEDS;
    let menu = Menu::new("Playback Speed")
        .item("Slower", "speed-slower")
        .keys("<")
        .enabled(rate > speeds[0] + 1e-6)
        .item("Faster", "speed-faster")
        .keys(">")
        .enabled(rate < speeds[speeds.len() - 1] - 1e-6)
        .separator();
    olo_preview::kit::speed_items(menu, rate)
}

/// Asks the panel a look follows for the file before (-1) or after (1): a
/// line on stdout, which it reads.
fn ask_for_step(by: isize) {
    tell_panel(format!("step {by}"));
}

enum PanelWrite {
    Line(String),
    Flushed(mpsc::Sender<()>),
}

static PANEL_WRITER: OnceLock<mpsc::Sender<PanelWrite>> = OnceLock::new();

/// One writer keeps the panel's steps in order even when its pipe fills.
fn tell_panel(line: String) {
    use std::io::Write as _;
    let send = PANEL_WRITER.get_or_init(|| {
        let (send, lines) = mpsc::channel();
        if let Err(error) = std::thread::Builder::new().name("viewer-panel".to_owned()).spawn(move || {
            for line in lines {
                let line = match line {
                    PanelWrite::Line(line) => line,
                    PanelWrite::Flushed(done) => {
                        let _ = done.send(());
                        continue;
                    }
                };
                let mut out = std::io::stdout().lock();
                if let Err(error) = writeln!(out, "{line}").and_then(|_| out.flush()) {
                    tracing::warn!("Viewer lost its file panel: {error}");
                    break;
                }
            }
        }) {
            tracing::warn!("Viewer couldn’t start its file panel writer: {error}");
        }
        send
    });
    let _ = send.send(PanelWrite::Line(line));
}

/// Only after the window closes. Give the reader the last step, but
/// let Viewer quit even if the panel has stopped reading its pipe.
fn finish_panel(within: std::time::Duration) -> bool {
    let Some(writer) = PANEL_WRITER.get() else { return true };
    let (done, received) = mpsc::channel();
    writer.send(PanelWrite::Flushed(done)).is_ok() && received.recv_timeout(within).is_ok()
}

fn main() {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    // (Before any other thread: the few that read the text in pictures.)
    olo_preview::kit::at_start();
    let Ok(args) = std::env::args_os().skip(1).map(std::ffi::OsString::into_string).collect::<Result<Vec<_>, _>>() else {
        eprintln!("olo-viewer: the file name is not UTF-8");
        std::process::exit(2);
    };
    // (A look is its own process, which the panel that asked for it can
    // put away.)
    let look = args.iter().any(|a| a == "--look");
    let follow = look && args.iter().any(|a| a == "--follow");
    let view_only = look && args.iter().any(|a| a == "--view-only");
    let over = args.iter().find_map(|a| a.strip_prefix("--over=")).map(str::to_owned);
    // `--slides FILE [--slide-level N]`: what a talk from it would show, as
    // JSON, and no window.
    if let [flag, file, rest @ ..] = &args[..]
        && flag == "--slides"
    {
        let level = if let [flag, n] = rest
            && flag == "--slide-level"
        {
            present::level(n)
        } else {
            None
        };
        olo_kit::set_standalone_text();
        match present::json(Path::new(file), level) {
            Ok(slides) => println!("{slides:#}"),
            Err(why) => {
                eprintln!("olo-viewer: {file}: {why}");
                std::process::exit(1);
            }
        }
        return;
    }
    if !look && instance::forward(APP_ID, &args) {
        return;
    }
    olo_preview::audio::set_identity("Viewer", "olo-viewer");
    olo_kit::run(APP_ID, move |app| {
        if !look {
            instance::listen(APP_ID, olo_kit::proxy());
        }
        let video = Arc::new(Mutex::new(olo_protocol::VideoSettings::default()));
        let current = video.clone();
        let (save_video, updates) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Some(s) = olo_kit::settings::current() {
                *current.lock().unwrap() = s.video;
            }
            while let Ok(mut options) = updates.recv() {
                while let Ok(new) = updates.try_recv() {
                    options = new;
                }
                if let Ok(mut client) = olo_protocol::Client::connect() {
                    let _ = client.request(&olo_protocol::Request::SetVideoOptions { options });
                }
            }
        });
        let shared = Arc::new(Shared { look, follow, view_only, video, save_video, copies: Arc::default(), signatures: Mutex::new(signature::load()), busy: Mutex::default() });
        let mut hub = Hub { docs: Vec::new(), shared: shared.clone(), over, watch: None, next: 0, save_all: Default::default() };
        hub.serve(app);
        // What the panel says to show, a line at a time, on a thread.
        if follow {
            let read = std::thread::Builder::new().name("look follows".into()).spawn(move || {
                use std::io::BufRead as _;
                for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                    let path = PathBuf::from(line.trim_end());
                    if path.is_file() {
                        to_hub(ToHub::LookAt(path));
                    }
                }
                to_hub(ToHub::LookOver);
            });
            if let Err(e) = read {
                tracing::warn!("a look can't follow its panel: {e}");
            }
        }
        // The files open, kept for an upgrade (a look isn't kept): what
        // each window keeps, as one list.
        olo_kit::on_upgrade(move |windows| {
            if look {
                return Some("{}".into());
            }
            let docs: Vec<SavedDoc> = windows.iter().filter_map(|s| serde_json::from_str(s).ok()).collect();
            serde_json::to_string(&Saved { files: docs.iter().map(|d| d.file.clone()).collect(), speeds: docs.iter().map(|d| d.speed).collect(), shown: docs.iter().map(|d| d.shown.clone()).collect() }).ok()
        });
        // Unsaved changes, or a save under way: the new version waits.
        let due = shared.clone();
        olo_kit::on_upgrade_due(move || due.activity().upgrading = true);
        let failed = shared.clone();
        olo_kit::on_upgrade_failed(move || failed.activity().upgrading = false);
        let busy = shared.clone();
        olo_kit::upgrade_waits_while(move || busy.upgrade_waits());
        let restored = olo_kit::restored_state().filter(|_| !look).and_then(|s| serde_json::from_str::<Saved>(&s).ok());
        match restored {
            Some(saved) if !saved.files.is_empty() => {
                for (k, f) in saved.files.into_iter().enumerate() {
                    hub.open_file_as(f, None, saved.speeds.get(k).copied(), saved.shown.get(k).cloned().unwrap_or_default());
                }
            }
            _ => hub.open_from_command_line(&args),
        }
        olo_kit::message_handler(app, move |message, _| hub.message(message));
    });
    if follow && !finish_panel(std::time::Duration::from_secs(1)) {
        tracing::warn!("Viewer could not finish sending its last selection to the file panel");
    }
}

#[cfg(test)]
mod toolbar_tests {
    use super::*;

    #[test]
    fn pdf_info_gives_way_one_whole_label_at_a_time() {
        let (page, note) = (63.0, 54.0);
        let both = page + 2.0 * m::SPACING + note;
        assert_eq!(pdf_info_fits(both, page, note), (true, true));
        assert_eq!(pdf_info_fits(both - 1.0, page, note), (true, false));
        assert_eq!(pdf_info_fits(page, page, note), (true, false));
        assert_eq!(pdf_info_fits(page - 1.0, page, note), (false, false));
    }
}

#[cfg(test)]
mod size_tests {
    use super::*;

    /// A window never asks to be smaller than its least: a small
    /// picture's (16 × 16, 320 × 240: 320 across, as the preview fits
    /// it) is the least across; a PDF's least is its own; a big one keeps
    /// its size.
    #[test]
    fn windows_ask_for_at_least_their_least() {
        let picture = least_size(Path::new("/f/tiny_16x16.png"));
        assert_eq!(picture, (pdfview::MIN_WIDTH, 220.0));
        assert_eq!(at_least((320.0, 297.0), picture), (pdfview::MIN_WIDTH, 297.0));
        assert_eq!(at_least((320.0, 200.0), picture), (pdfview::MIN_WIDTH, 220.0));
        // The same least whichever a window shows first or next.
        assert_eq!(least_size(Path::new("/f/a.png")), least_size(Path::new("/f/b.pdf")));
        assert_eq!(at_least((720.0, 560.0), picture), (720.0, 560.0));
        let pdf = least_size(Path::new("/f/sample.PDF"));
        assert_eq!(pdf, (pdfview::MIN_WIDTH, 220.0));
        assert_eq!(at_least((360.0, 400.0), pdf), (pdfview::MIN_WIDTH, 400.0));
    }
}

#[cfg(test)]
mod save_all_tests;

#[cfg(test)]
mod key_tests {
    use super::*;

    /// Ends a test that would wait for ever.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(75);

    #[test]
    fn an_upgrade_waits_for_a_clean_pictures_save_as_before_the_next_draw() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-upgrade-write-");
        let original = dir.path().join("Original.png");
        let copy = dir.path().join("Copy.png");
        picture_fixture(&original);
        let window = open(original, false);
        loaded(&window, "Original.png");
        let (events, deliver) = hold_picture_replies(&window);
        let (tx, rx) = std::sync::mpsc::channel();
        let to = copy.clone();
        window.update(move |d, cx| {
            d.chosen(Purpose::SaveAs, to, After::Nothing, cx);
            tx.send(d.shared.upgrade_waits()).unwrap();
        });
        let held = rx.recv_timeout(HANG_GUARD).unwrap();
        let saved = picture_save_reply(&events);
        expect_picture_write(&saved, &copy, Some(0));
        deliver(saved);
        assert_eq!(shown_document(&window), ("Copy.png".into(), false));
        window.close();
        assert!(held, "the upgrade could end Viewer with a save in progress");
    }

    #[test]
    fn ordinary_save_keeps_a_replacement_picture_and_pdf() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-replaced-");
        let replace = |path: &Path| {
            let other = path.with_extension("new");
            std::fs::copy(path, &other).unwrap();
            std::fs::File::open(&other).unwrap().set_modified(path.metadata().unwrap().modified().unwrap()).unwrap();
            std::fs::rename(other, path).unwrap();
            files::Identity::at(path).unwrap()
        };
        let picture = dir.path().join("Photo.png");
        picture_fixture(&picture);
        let window = open(picture.clone(), false);
        loaded(&window, "Photo.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(|d, cx| d.run("rotate-right", cx));
        let shown = events.recv_timeout(HANG_GUARD).unwrap();
        assert!(matches!(shown, EditEvent::Shown { .. }));
        deliver(shown);
        let other = replace(&picture);
        window.update(|d, cx| d.run("save", cx));
        let refused = matches!(picture_save_reply(&events), EditEvent::SaveFailed { why: SaveWhy::Changed, .. });
        let kept = files::Identity::at(&picture).unwrap() == other;
        window.close();

        let form = dir.path().join("Form.pdf");
        std::fs::write(&form, pdfdoc::tests::sample_form()).unwrap();
        let window = open(form.clone(), false);
        let (events, _) = hold_pdf_replies(&window, form.clone());
        window.update(|d, cx| edit_pdf_text(d, "A new address", cx));
        assert!(shown_document(&window).1);
        let other = replace(&form);
        window.update(|d, cx| d.run("save", cx));
        let pdf_refused = matches!(pdf_write_reply(&events), Event::SaveFailed { why: Some(SaveWhy::Changed), .. });
        window.close();
        assert_eq!((refused, kept, pdf_refused, files::Identity::at(&form).unwrap() == other), (true, true, true, true));
    }

    #[test]
    fn save_as_shows_the_file_replaced_before_the_reply_in_another_folder() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-save-as-watch-");
        let source = dir.path().join("Original.png");
        let folder = dir.path().join("Copies");
        std::fs::create_dir(&folder).unwrap();
        let copy = folder.join("Copy.png");
        picture_fixture(&source);
        let window = open(source, false);
        loaded(&window, "Original.png");
        let (events, deliver) = hold_picture_replies(&window);
        let to = copy.clone();
        window.update(move |d, cx| d.chosen(Purpose::SaveAs, to, After::Nothing, cx));
        let saved = picture_save_reply(&events);
        expect_picture_write(&saved, &copy, Some(0));
        let other = folder.join("new");
        std::fs::copy(&copy, &other).unwrap();
        std::fs::File::open(&other).unwrap().set_modified(copy.metadata().unwrap().modified().unwrap()).unwrap();
        std::fs::rename(other, &copy).unwrap();
        let replacement = files::Identity::at(&copy).unwrap();
        deliver(saved);
        olo_kit::lint::until_drawn(&window, "the saved picture in its new folder", move |d, cx| {
            d.path == copy && d.looking.is_none() && !d.siblings.is_empty() && matches!(&d.content, Content::Other(p) if p.read(cx).body().is_some())
        });
        let shown = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doc, cx| d.shown_file(cx)).unwrap());
        window.close();
        assert_eq!(shown, replacement);
    }

    #[test]
    fn viewer_ignores_retired_picture_save_results() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("late-picture-first.png");
        let b = dir.path().join("late-picture-next.png");
        picture_fixture(&a);
        picture_fixture(&b);
        let window = open(a.clone(), false);
        loaded(&window, "late-picture-first.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(|d, cx| {
            d.run("rotate-right", cx);
            d.run("save", cx);
        });
        let saved = picture_save_reply(&events);
        window.update(move |d, cx| d.finish(After::Open(b), cx));
        loaded(&window, "late-picture-next.png");
        window.update(|d, cx| d.run("rotate-left", cx));
        deliver(saved);
        let (shown, dirty) = shown_document(&window);
        assert_eq!((shown.as_str(), dirty), ("late-picture-next.png", true), "the earlier write leaves the next picture's edits alone");
        assert_eq!(image::image_dimensions(a).unwrap(), (10, 30));
        window.close();
    }

    #[test]
    fn viewer_explains_a_failed_pdf_save_as_in_the_windows_language() {
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", "de");
        })
        .is_some()
        {
            return;
        }
        olo_kit::words::set("de");
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-save-as-error-");
        let original = dir.path().join("Formular.pdf");
        std::fs::write(&original, pdfdoc::tests::sample_form()).unwrap();
        let window = open(original.clone(), false);
        let (events, deliver) = hold_pdf_replies(&window, original);
        let to = dir.path().join("Ausgabe").join("Kopie.pdf");
        window.update(move |d, cx| d.chosen(Purpose::SaveAs, to, After::Nothing, cx));
        deliver(pdf_write_reply(&events));
        olo_kit::lint::until_drawn(&window, "the failed save", |d, _| d.writing.is_none());
        let alerts = olo_kit::ask_windows_with(HANG_GUARD, |cx, reply| {
            cx.flush_then(move |cx| {
                let words = olo_kit::agent::tree(cx).nodes.into_iter().filter_map(|n| n.name).collect::<Vec<_>>();
                if words.iter().any(|s| s.contains("Kopie.pdf")) {
                    let _ = reply.send(words);
                    cx.close_window();
                }
            });
        });
        window.close();
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert!(alerts[0].iter().any(|s| s.contains("Der Ordner „Ausgabe“ wurde nicht gefunden.")), "{alerts:?}");
    }

    /// A save the folder can't take without the risk of replacing
    /// another file says so in the person's words, naming the folder.
    /// Before, the alert ended in the editor's own English.
    #[test]
    fn viewer_says_a_folder_takes_no_new_file_safely() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Holiday");
        std::fs::create_dir(&folder).unwrap();
        let original = folder.join("no-safe-way.png");
        picture_fixture(&original);
        let window = open(original.clone(), false);
        loaded(&window, "no-safe-way.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(|d, cx| {
            d.run("rotate-right", cx);
            d.run("save", cx);
        });
        let EditEvent::Saved { id, .. } = picture_save_reply(&events) else { panic!("the save didn't go through") };
        // (As the editor answers on a disk with neither a move that
        // refuses a taken name nor hard links.)
        deliver(EditEvent::SaveFailed { id, from: original.clone(), to: original, reason: SaveWhy::NoSafeWay.to_string(), why: SaveWhy::NoSafeWay });
        assert_eq!(answer_alert("New files can’t be saved in “Holiday” without the risk of replacing another file.", "OK"), 1);
        window.close();
    }

    /// A save another program's file came in on as it went says what is
    /// under the name now and where the file left over is: in the same
    /// folder, or in the folder a link at the name led to. Before, it said
    /// the file changed outside this window, and nothing of the file left
    /// under a hidden name.
    #[test]
    fn viewer_says_where_an_unfinished_save_left_the_file() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("unfinished.png");
        picture_fixture(&original);
        let window = open(original.clone(), false);
        loaded(&window, "unfinished.png");
        let (events, deliver) = hold_picture_replies(&window);
        let cases: [(bool, Option<&str>, &'static str); 2] = [
            (
                false,
                None,
                "“unfinished.png” changed while it was being saved, and Viewer couldn’t return the file to that name. What was there is now named “.unfinished.png.olo-1” in the same folder.",
            ),
            (
                true,
                Some("/srv/Shared/Holiday"),
                "“unfinished.png” changed while it was being saved, so your changes weren’t saved. What was there is back under that name. A file left over from the save, which may hold another program’s changes, is now named “.unfinished.png.olo-1” in “/srv/Shared/Holiday”.",
            ),
        ];
        for (back, elsewhere, says) in cases {
            window.update(|d, cx| {
                d.run("rotate-right", cx);
                d.run("save", cx);
            });
            let EditEvent::Saved { id, .. } = picture_save_reply(&events) else { panic!("the save didn't go through") };
            // (As the editor answers when another file came in at the name
            // and the undo was left part-way.)
            let why = SaveWhy::Unfinished { displaced: ".unfinished.png.olo-1".into(), back, elsewhere: elsewhere.map(PathBuf::from) };
            deliver(EditEvent::SaveFailed { id, from: original.clone(), to: original.clone(), reason: why.to_string(), why });
            assert_eq!(answer_alert(says, "OK"), 1, "no alert said {says:?}");
        }
        window.close();
    }

    #[test]
    fn viewer_says_a_retired_picture_write_failed_over_the_next_file() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let earlier = dir.path().join("earlier");
        std::fs::create_dir(&earlier).unwrap();
        let a = earlier.join("failed-picture-before.png");
        let b = dir.path().join("file-with-no-editor.txt");
        picture_fixture(&a);
        std::fs::write(&b, "The other document").unwrap();
        let window = open(a, false);
        loaded(&window, "failed-picture-before.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(|d, cx| d.run("rotate-right", cx));
        assert!(matches!(events.recv_timeout(HANG_GUARD).unwrap(), EditEvent::Shown { .. }));
        std::fs::rename(earlier, dir.path().join("unmounted")).unwrap();
        window.update(|d, cx| d.run("save", cx));
        let failed = picture_save_reply(&events);
        window.update(move |d, cx| d.finish(After::Open(b), cx));
        loaded(&window, "file-with-no-editor.txt");
        deliver(failed);
        assert_eq!(shown_document(&window), ("file-with-no-editor.txt".to_owned(), false));
        assert_eq!(answer_alert("failed-picture-before.png” couldn’t be saved.", "OK"), 1);
        window.close();
    }

    #[test]
    fn viewer_save_as_keeps_the_newer_picture_edits() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("save-as-original.png");
        let destination = dir.path().join("save-as-destination.png");
        let next = dir.path().join("save-as-next.png");
        picture_fixture(&original);
        picture_fixture(&next);
        let window = open(original.clone(), false);
        loaded(&window, "save-as-original.png");
        let (events, deliver) = hold_picture_replies(&window);
        let to = destination.clone();
        window.update(move |d, cx| {
            d.run("rotate-right", cx);
            d.chosen(Purpose::SaveAs, to, After::Nothing, cx);
            d.run("rotate-right", cx);
            d.leave(After::Open(next), cx);
        });
        assert_eq!(shown_document(&window), ("save-as-original.png".to_owned(), true));
        assert_eq!(answer_alert("Save changes to “save-as-original.png” before moving on?", "Cancel"), 0);
        deliver(picture_save_reply(&events));
        assert_eq!(shown_document(&window), ("save-as-destination.png".to_owned(), true));
        assert_eq!(answer_alert("Save changes to “save-as-destination.png” before moving on?", "Cancel"), 1);
        assert_eq!(image::image_dimensions(&original).unwrap(), (30, 10));
        assert_eq!(image::image_dimensions(&destination).unwrap(), (10, 30));
        window.update(|d, cx| d.run("save", cx));
        deliver(picture_save_reply(&events));
        assert_eq!(shown_document(&window), ("save-as-destination.png".to_owned(), false));
        assert_eq!(image::image_dimensions(&destination).unwrap(), (30, 10));
        window.update(|d, cx| d.run("undo", cx));
        assert_eq!(shown_document(&window), ("save-as-destination.png".to_owned(), true));
        window.update(|d, cx| d.run("revert", cx));
        assert_eq!(shown_document(&window), ("save-as-destination.png".to_owned(), false));
        window.close();
    }

    #[test]
    fn viewer_closes_the_unsaved_question_for_a_retired_file() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("stale-question-first.png");
        let asked_for = dir.path().join("stale-question-next.png");
        let current = dir.path().join("stale-question-current.png");
        for path in [&first, &asked_for, &current] {
            picture_fixture(path);
        }
        let window = open(first, false);
        loaded(&window, "stale-question-first.png");
        window.update(move |d, cx| {
            d.run("rotate-right", cx);
            d.leave(After::Open(asked_for), cx);
        });
        const QUESTION: &str = "Save changes to “stale-question-first.png” before moving on?";
        assert_eq!(shown_document(&window), ("stale-question-first.png".into(), true));
        assert!(crate::save_all_tests::alert_up(QUESTION));
        window.update(move |d, cx| d.finish(After::Open(current), cx));
        loaded(&window, "stale-question-current.png");
        window.update(|d, cx| d.run("rotate-left", cx));
        assert!(!crate::save_all_tests::alert_up(QUESTION));
        assert_eq!(shown_document(&window), ("stale-question-current.png".into(), true));
        window.close();
    }

    #[test]
    fn viewer_preserves_the_step_when_saving_again_during_save_as() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("save-then-step-original.png");
        let destination = dir.path().join("save-then-step-destination.png");
        let next = dir.path().join("save-then-step-next.png");
        picture_fixture(&original);
        picture_fixture(&next);
        let window = open(original.clone(), false);
        loaded(&window, "save-then-step-original.png");
        let (events, deliver) = hold_picture_replies(&window);
        let to = destination.clone();
        window.update(move |d, cx| {
            d.run("rotate-right", cx);
            d.chosen(Purpose::SaveAs, to, After::Open(next), cx);
            d.run("rotate-right", cx);
            d.run("save", cx);
        });
        deliver(picture_save_reply(&events));
        deliver(picture_save_reply(&events));
        assert_eq!(shown_document(&window), ("save-then-step-next.png".into(), false));
        assert_eq!(image::image_dimensions(&destination).unwrap(), (30, 10));
        assert_eq!(image::image_dimensions(&original).unwrap(), (30, 10));
        window.close();
    }

    #[test]
    fn viewer_waits_before_leaving_an_undo_that_a_save_could_make_dirty() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let next = dir.path().join("undo-next.png");
        picture_fixture(&next);
        let restored: Vec<_> = [false, true]
            .into_iter()
            .map(|close| {
                let original = dir.path().join("undo-original.png");
                picture_fixture(&original);
                let window = open(original.clone(), false);
                loaded(&window, "undo-original.png");
                let (events, deliver) = hold_picture_replies(&window);
                window.update(|d, cx| {
                    d.run("rotate-right", cx);
                    d.run("save", cx);
                    d.run("undo", cx);
                });
                let written = picture_save_reply(&events);
                assert_eq!(shown_document(&window), ("undo-original.png".into(), false));
                if close {
                    window.with(|cx| cx.request_close());
                } else {
                    let next = next.clone();
                    window.update(move |d, cx| d.leave(After::Open(next), cx));
                }
                if !look_is_open(&window) || shown_document(&window).0 != "undo-original.png" {
                    window.close();
                    return false;
                }
                deliver(written);
                let question = if close { "Save changes to “undo-original.png” before closing?" } else { "Save changes to “undo-original.png” before moving on?" };
                assert_eq!(answer_alert(question, "Cancel"), 1);
                assert_eq!(shown_document(&window), ("undo-original.png".into(), true));
                assert_eq!(image::image_dimensions(&original).unwrap(), (10, 30));
                window.update(|d, cx| d.run("save", cx));
                deliver(picture_save_reply(&events));
                assert_eq!(shown_document(&window), ("undo-original.png".into(), false));
                window.close();
                image::image_dimensions(original).unwrap() == (30, 10)
            })
            .collect();
        assert_eq!(restored, [true, true], "stepping and closing both wait to ask about the Undo");
    }

    #[test]
    fn save_as_can_return_to_the_first_name() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("A.png");
        let b = dir.path().join("B.png");
        let moved = dir.path().join("moved.png");
        picture_fixture(&a);
        let window = open(a.clone(), false);
        loaded(&window, "A.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(|d, cx| d.run("rotate-right", cx));
        for path in [&b, &a] {
            let to = path.clone();
            window.update(move |d, cx| d.chosen(Purpose::SaveAs, to, After::Nothing, cx));
            let answer = picture_save_reply(&events);
            expect_picture_write(&answer, path, Some(1));
            deliver(answer);
            assert_eq!(shown_document(&window), (file_name(path), false));
            if path == &b {
                std::fs::rename(&a, &moved).unwrap();
            }
        }
        window.close();
        assert_eq!(image::image_dimensions(moved).unwrap(), (30, 10));
        for path in [a, b] {
            assert_eq!(image::image_dimensions(path).unwrap(), (10, 30));
        }
    }

    #[test]
    fn viewer_updates_the_window_path_when_save_as_keeps_the_basename() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("photo.png");
        let copies = dir.path().join("copies");
        std::fs::create_dir(&copies).unwrap();
        let destination = copies.join("photo.png");
        picture_fixture(&original);
        let window = open(original.clone(), false);
        loaded(&window, "photo.png");
        let published_path = || olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).path);
        assert_eq!(published_path(), Some(original));
        let (events, deliver) = hold_picture_replies(&window);
        let to = destination.clone();
        window.update(move |d, cx| d.chosen(Purpose::SaveAs, to, After::Nothing, cx));
        deliver(picture_save_reply(&events));
        assert_eq!(shown_document(&window), ("photo.png".into(), false));
        assert_eq!(published_path(), Some(destination));
        window.close();
    }

    #[test]
    fn viewer_saves_only_the_edits_present_when_save_was_requested_during_save_as() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("snapshot-original.png");
        let destination = dir.path().join("snapshot-destination.png");
        let next = dir.path().join("snapshot-next.png");
        picture_fixture(&original);
        picture_fixture(&next);
        let window = open(original, false);
        loaded(&window, "snapshot-original.png");
        let (events, deliver) = hold_picture_replies(&window);
        let to = destination.clone();
        window.update(move |d, cx| {
            d.run("rotate-right", cx);
            d.chosen(Purpose::SaveAs, to, After::Open(next), cx);
            d.run("rotate-right", cx);
            d.run("save", cx);
            d.run("rotate-right", cx);
        });
        deliver(picture_save_reply(&events));
        deliver(picture_save_reply(&events));
        assert_eq!(image::image_dimensions(&destination).unwrap(), (30, 10), "Save writes the first two rotations");
        assert_eq!(shown_document(&window), ("snapshot-destination.png".into(), true));
        assert_eq!(answer_alert("Save changes to “snapshot-destination.png” before moving on?", "Cancel"), 1);
        window.close();
    }

    #[test]
    fn viewer_honors_both_a_step_and_a_save_requested_during_save_as() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let next = dir.path().join("queued-next.png");
        picture_fixture(&next);
        let saved_and_stepped: Vec<_> = [true, false]
            .into_iter()
            .map(|step_first| {
                let original = dir.path().join("queued-original.png");
                let destination = dir.path().join("queued-destination.png");
                picture_fixture(&original);
                let window = open(original, false);
                loaded(&window, "queued-original.png");
                let (events, deliver) = hold_picture_replies(&window);
                let (to, next) = (destination.clone(), next.clone());
                window.update(move |d, cx| {
                    d.run("rotate-right", cx);
                    d.chosen(Purpose::SaveAs, to, After::Nothing, cx);
                    d.run("rotate-right", cx);
                    let step = After::Open(next);
                    if step_first {
                        d.leave(step.clone(), cx);
                    }
                    d.run("save", cx);
                    if !step_first {
                        d.leave(step, cx);
                    }
                });
                deliver(picture_save_reply(&events));
                let asked_early = answer_alert("Save changes to “queued-destination.png” before moving on?", "Cancel") > 0;
                let result = if asked_early {
                    (image::image_dimensions(&destination).unwrap(), shown_document(&window).0)
                } else {
                    deliver(picture_save_reply(&events));
                    (image::image_dimensions(&destination).unwrap(), shown_document(&window).0)
                };
                window.close();
                result
            })
            .collect();
        assert_eq!(saved_and_stepped, [((30, 10), "queued-next.png".into()), ((30, 10), "queued-next.png".into())]);
    }

    #[test]
    fn viewer_rechecks_a_step_when_save_as_retires_the_save_question() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let next = dir.path().join("adopted-question-next.png");
        picture_fixture(&next);
        let stayed: Vec<_> = [true, false]
            .into_iter()
            .map(|answer_early| {
                let original = dir.path().join("adopted-question-original.png");
                let destination = dir.path().join("adopted-question-destination.png");
                picture_fixture(&original);
                let window = open(original, false);
                loaded(&window, "adopted-question-original.png");
                let (events, deliver) = hold_picture_replies(&window);
                let next = next.clone();
                window.update(move |d, cx| {
                    d.run("rotate-right", cx);
                    d.leave(After::Open(next), cx);
                    d.chosen(Purpose::SaveAs, destination, After::Nothing, cx);
                    d.run("rotate-right", cx);
                });
                let saved = picture_save_reply(&events);
                let stale = "Save changes to “adopted-question-original.png” before moving on?";
                if answer_early {
                    answer_alert(stale, "Don’t Save");
                }
                deliver(saved);
                if !answer_early {
                    answer_alert(stale, "Don’t Save");
                }
                let shown = shown_document(&window);
                let asked_again = answer_alert("Save changes to “adopted-question-destination.png” before moving on?", "Cancel") == 1;
                window.close();
                (shown, asked_again)
            })
            .collect();
        assert_eq!(stayed, [(("adopted-question-destination.png".into(), true), true), (("adopted-question-destination.png".into(), true), true)]);
    }

    #[test]
    fn viewer_saves_in_request_order_between_two_save_as_requests() {
        let _lint = olo_kit::lint::Lint::new();
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Case {
            Distinct,
            SamePath,
            FirstFails,
            LastFails,
        }
        for case in [Case::Distinct, Case::SamePath, Case::FirstFails, Case::LastFails] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("ordered-original.png");
            let b = if case == Case::FirstFails { dir.path().join("missing/ordered-b.png") } else { dir.path().join("ordered-b.png") };
            let c = match case {
                Case::SamePath => b.clone(),
                Case::LastFails => dir.path().join("missing/ordered-c.png"),
                _ => dir.path().join("ordered-c.png"),
            };
            picture_fixture(&original);
            let original_bytes = std::fs::read(&original).unwrap();
            let window = open(original.clone(), false);
            loaded(&window, "ordered-original.png");
            let (events, deliver) = hold_picture_replies(&window);
            let (b_to, c_to) = (b.clone(), c.clone());
            window.update(move |d, cx| {
                d.run("rotate-right", cx);
                d.chosen(Purpose::SaveAs, b_to, After::Nothing, cx);
                d.run("rotate-right", cx);
                d.run("save", cx);
                d.run("rotate-right", cx);
                d.chosen(Purpose::SaveAs, c_to, After::Nothing, cx);
                d.run("rotate-right", cx);
            });
            let mut early = writes_before_picture_preview(&events, 4).into_iter();
            let first = early.next().expect("first Save As result");
            expect_picture_write(&first, &b, (case != Case::FirstFails).then_some(1));
            assert!(early.next().is_none(), "the next Save As waits for the first reply ({case:?})");
            deliver(first);
            if case != Case::FirstFails {
                let plain = picture_save_reply(&events);
                expect_picture_write(&plain, &b, Some(2));
                assert_eq!(image::image_dimensions(&b).unwrap(), (30, 10));
                deliver(plain);
            }
            let last = picture_save_reply(&events);
            expect_picture_write(&last, &c, (case != Case::LastFails).then_some(3));
            deliver(last);
            let adopted = if case == Case::LastFails { &b } else { &c };
            assert_eq!(shown_document(&window), (file_name(adopted), true));
            assert_eq!(std::fs::read(original).unwrap(), original_bytes);
            assert_eq!(image::image_dimensions(adopted).unwrap(), if case == Case::LastFails { (30, 10) } else { (10, 30) });
            if case == Case::FirstFails {
                assert_eq!(answer_alert("“ordered-b.png” couldn’t be saved.", "OK"), 1);
            }
            if case == Case::LastFails {
                assert_eq!(answer_alert("“ordered-c.png” couldn’t be saved.", "OK"), 1);
            }
            window.close();
        }
    }

    #[test]
    fn viewer_waits_for_an_in_place_reply_before_writing_a_named_copy() {
        let _lint = olo_kit::lint::Lint::new();
        for fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("pictures");
            std::fs::create_dir(&folder).unwrap();
            let original = folder.join("first-in-place.png");
            let b = dir.path().join("first-copy.png");
            let next = dir.path().join("first-next.png");
            picture_fixture(&original);
            picture_fixture(&next);
            let window = open(original.clone(), false);
            loaded(&window, "first-in-place.png");
            let (events, deliver) = hold_picture_replies(&window);
            window.update(|d, cx| d.run("rotate-right", cx));
            assert!(writes_before_picture_preview(&events, 1).is_empty());
            if fails {
                // (Its folder gone as it is saved: the save fails.)
                std::fs::rename(&folder, dir.path().join("away")).unwrap();
            }
            window.update(|d, cx| d.run("save", cx));
            let first = picture_save_reply(&events);
            if fails {
                std::fs::rename(dir.path().join("away"), &folder).unwrap();
            }
            expect_picture_write(&first, &original, (!fails).then_some(1));
            let to = b.clone();
            window.update(move |d, cx| {
                d.run("rotate-right", cx);
                d.chosen(Purpose::SaveAs, to, After::Nothing, cx);
                d.run("rotate-right", cx);
                d.leave(After::Open(next), cx);
            });
            assert!(writes_before_picture_preview(&events, 3).is_empty(), "the named copy waits for the in-place reply");
            deliver(first);
            let copy = picture_save_reply(&events);
            expect_picture_write(&copy, &b, Some(2));
            deliver(copy);
            assert_eq!(shown_document(&window), ("first-copy.png".into(), true));
            assert_eq!(image::image_dimensions(b).unwrap(), (30, 10));
            let questions = answer_alert("Save changes to “first-copy.png” before moving on?", "Cancel");
            assert_eq!(questions, usize::from(!fails), "an earlier failure cancels the pending step");
            if fails {
                assert_eq!(answer_alert("“first-in-place.png” couldn’t be saved.", "OK"), 1);
            }
            assert_eq!(image::image_dimensions(original).unwrap(), if fails { (30, 10) } else { (10, 30) });
            window.close();
        }
    }

    #[test]
    fn viewer_close_during_a_write_waits_even_with_later_edits() {
        let _lint = olo_kit::lint::Lint::new();
        for fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("pictures");
            std::fs::create_dir(&folder).unwrap();
            let original = folder.join("pending-close.png");
            picture_fixture(&original);
            let window = open(original.clone(), false);
            loaded(&window, "pending-close.png");
            let (events, deliver) = hold_picture_replies(&window);
            window.update(|d, cx| d.run("rotate-right", cx));
            assert!(writes_before_picture_preview(&events, 1).is_empty());
            if fails {
                // (Its folder gone as it is saved: the save fails.)
                std::fs::rename(&folder, dir.path().join("away")).unwrap();
            }
            window.update(|d, cx| {
                d.run("save", cx);
                d.run("rotate-right", cx);
                cx.request_close();
            });
            let saved = picture_save_reply(&events);
            expect_picture_write(&saved, &original, (!fails).then_some(1));
            let question = "Save changes to “pending-close.png” before closing?";
            assert_eq!(answer_alert(question, "Don’t Save"), 0, "the close question waits for the write");
            assert!(look_is_open(&window));
            deliver(saved);
            if fails {
                assert_eq!(answer_alert("“pending-close.png” couldn’t be saved.", "OK"), 1);
                assert_eq!(answer_alert(question, "Don’t Save"), 0);
                assert!(look_is_open(&window));
                window.close();
            } else {
                assert_eq!(answer_alert(question, "Don’t Save"), 1);
                assert!(!look_is_open(&window));
                assert_eq!(image::image_dimensions(original).unwrap(), (10, 30));
            }
        }
    }

    #[test]
    fn viewer_rechecks_discard_after_editing_over_an_open_save_question() {
        let _lint = olo_kit::lint::Lint::new();
        for answer_early in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("revised-question.png");
            let next = dir.path().join("revised-next.png");
            picture_fixture(&original);
            picture_fixture(&next);
            let window = open(original, false);
            loaded(&window, "revised-question.png");
            let (events, deliver) = hold_picture_replies(&window);
            window.update(move |d, cx| {
                d.run("rotate-right", cx);
                d.leave(After::Open(next), cx);
                d.run("save", cx);
                d.run(if answer_early { "rotate-right" } else { "undo" }, cx);
            });
            let first = picture_save_reply(&events);
            let question = "Save changes to “revised-question.png” before moving on?";
            if answer_early {
                assert_eq!(answer_alert(question, "Don’t Save"), 1);
                assert_eq!(shown_document(&window).0, "revised-question.png");
            }
            deliver(first);
            if !answer_early {
                assert_eq!(answer_alert(question, "Don’t Save"), 1);
            }
            assert_eq!(shown_document(&window), ("revised-question.png".into(), true));
            assert_eq!(answer_alert(question, "Cancel"), 1, "the new edits get their own confirmation");
            window.close();
        }
    }

    #[test]
    fn viewer_honors_discard_when_the_document_has_not_changed_since_the_question() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("plain-question.png");
        let next = dir.path().join("plain-next.png");
        picture_fixture(&original);
        picture_fixture(&next);
        let window = open(original.clone(), false);
        loaded(&window, "plain-question.png");
        window.update(move |d, cx| {
            d.run("rotate-right", cx);
            d.leave(After::Open(next), cx);
        });
        assert_eq!(answer_alert("Save changes to “plain-question.png” before moving on?", "Don’t Save"), 1);
        assert_eq!(shown_document(&window), ("plain-next.png".into(), false));
        assert_eq!(image::image_dimensions(original).unwrap(), (30, 10));
        window.close();
    }

    #[test]
    fn viewer_queues_save_from_an_open_question_and_keeps_the_step() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("queued-question.png");
        let next = dir.path().join("queued-question-next.png");
        picture_fixture(&original);
        picture_fixture(&next);
        let window = open(original.clone(), false);
        loaded(&window, "queued-question.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(move |d, cx| {
            d.run("rotate-right", cx);
            d.leave(After::Open(next), cx);
            d.run("save", cx);
            d.run("rotate-right", cx);
        });
        let first = picture_save_reply(&events);
        let question = "Save changes to “queued-question.png” before moving on?";
        assert_eq!(answer_alert(question, "Save"), 1);
        window.update(|d, cx| d.run("rotate-right", cx));
        assert!(writes_before_picture_preview(&events, 3).is_empty(), "Save from the question waits for the first reply");
        deliver(first);
        let second = picture_save_reply(&events);
        expect_picture_write(&second, &original, Some(2));
        window.update(|d, cx| d.run("undo", cx));
        deliver(second);
        assert_eq!(shown_document(&window), ("queued-question-next.png".into(), false));
        assert_eq!(image::image_dimensions(original).unwrap(), (30, 10));
        window.close();
    }

    #[test]
    fn viewer_writes_every_accepted_flattened_export_before_leaving() {
        let _lint = olo_kit::lint::Lint::new();
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Case {
            Step,
            Close,
            Discard,
            EditAfterDiscard,
            SaveAfterDiscard,
            SaveThenStep,
            FailedExport,
        }
        let mut left_early = Vec::new();
        for case in [Case::Step, Case::Close, Case::Discard, Case::EditAfterDiscard, Case::SaveAfterDiscard, Case::SaveThenStep, Case::FailedExport] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("exporting.pdf");
            let next = dir.path().join("export-next.png");
            let first = if case == Case::FailedExport { dir.path().join("missing/flat-one.pdf") } else { dir.path().join("flat-one.pdf") };
            let second = dir.path().join("flat-two.pdf");
            let bytes = pdfdoc::tests::sample_form();
            std::fs::write(&original, &bytes).unwrap();
            picture_fixture(&next);
            let window = open(original.clone(), false);
            let (events, deliver) = hold_pdf_replies(&window, original.clone());
            let (first_to, second_to, step, step_later) = (first.clone(), second.clone(), next.clone(), next.clone());
            window.update(move |d, cx| {
                if matches!(case, Case::Discard | Case::EditAfterDiscard | Case::SaveAfterDiscard | Case::SaveThenStep) {
                    edit_pdf_text(d, "Before export", cx);
                }
                if matches!(case, Case::Discard | Case::EditAfterDiscard | Case::SaveAfterDiscard) {
                    d.leave(After::Open(step), cx);
                }
                if case == Case::SaveThenStep {
                    d.run("save", cx);
                }
                d.chosen(Purpose::Export, first_to, After::Nothing, cx);
                d.chosen(Purpose::Export, second_to, After::Nothing, cx);
            });
            let first_reply = pdf_write_reply(&events);
            let question = "Save changes to “exporting.pdf” before moving on?";
            match case {
                Case::Close => window.with(|cx| cx.request_close()),
                Case::Discard | Case::EditAfterDiscard | Case::SaveAfterDiscard => {
                    assert_eq!(answer_alert(question, "Don’t Save"), 1);
                }
                _ => window.update(move |d, cx| d.leave(After::Open(step_later), cx)),
            }
            let still_on_pdf = || look_is_open(&window) && shown_document(&window).0 == "exporting.pdf";
            if !still_on_pdf() {
                left_early.push(case);
                window.close();
                continue;
            }
            if matches!(case, Case::EditAfterDiscard | Case::SaveAfterDiscard) {
                window.update(move |d, cx| {
                    if case == Case::SaveAfterDiscard {
                        d.run("save", cx);
                    }
                    edit_pdf_text(d, "While exporting", cx);
                });
            }
            let destinations = match case {
                Case::SaveThenStep => vec![&original, &first, &second],
                Case::SaveAfterDiscard => vec![&first, &second, &original],
                _ => vec![&first, &second],
            };
            let mut replies = std::iter::once(first_reply).chain(std::iter::from_fn(|| Some(pdf_write_reply(&events))));
            for (index, to) in destinations.iter().copied().enumerate() {
                let reply = replies.next().unwrap();
                if to == &first && case == Case::FailedExport {
                    assert!(matches!(&reply, Event::SaveFailed { .. }));
                } else {
                    assert!(matches!(&reply, Event::Saved { to: saved, adopted, .. } if saved == to && adopted.is_some() == (to == &original)));
                }
                deliver(reply);
                if index + 1 != destinations.len() && !still_on_pdf() {
                    left_early.push(case);
                    break;
                }
            }
            if left_early.last() == Some(&case) {
                window.close();
                continue;
            }
            match case {
                Case::Close => assert!(!look_is_open(&window)),
                Case::EditAfterDiscard | Case::SaveAfterDiscard => {
                    assert_eq!(shown_document(&window), ("exporting.pdf".into(), true));
                    assert_eq!(answer_alert(question, "Cancel"), 1, "edits after the discard answer need a new question");
                }
                Case::FailedExport => {
                    assert!(still_on_pdf());
                    assert_eq!(answer_alert("“flat-one.pdf” couldn’t be saved.", "OK"), 1);
                }
                _ => assert_eq!(shown_document(&window), ("export-next.png".into(), false)),
            }
            for path in [&first, &second] {
                if path != &first || case != Case::FailedExport {
                    let flat = lopdf::Document::load(path).unwrap();
                    assert!(pdfdoc::read_model(&flat).fields.is_empty());
                }
            }
            if matches!(case, Case::SaveThenStep | Case::SaveAfterDiscard) {
                let written = lopdf::Document::load(&original).unwrap();
                assert_eq!(pdfdoc::read_model(&written).fields[0].value, pdfdoc::Value::Text("Before export".into()));
            } else {
                assert_eq!(std::fs::read(&original).unwrap(), bytes);
            }
            window.close();
        }
        assert!(left_early.is_empty(), "left with accepted exports still queued: {left_early:?}");
    }

    #[test]
    fn viewer_cancel_stops_a_repeated_step_or_close_while_saving() {
        let _lint = olo_kit::lint::Lint::new();
        let mut stayed = Vec::new();
        for close in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("cancel-during-save.png");
            let next = dir.path().join("cancel-next.png");
            picture_fixture(&original);
            picture_fixture(&next);
            let window = open(original.clone(), false);
            loaded(&window, "cancel-during-save.png");
            let (events, deliver) = hold_picture_replies(&window);
            let after = if close { After::Close } else { After::Open(next) };
            let asked = after.clone();
            window.update(move |d, cx| {
                d.run("rotate-right", cx);
                d.leave(asked, cx);
                d.run("save", cx);
            });
            let reply = picture_save_reply(&events);
            if close {
                window.with(|cx| cx.request_close());
            } else {
                window.update(move |d, cx| d.leave(after, cx));
            }
            let question = if close { "Save changes to “cancel-during-save.png” before closing?" } else { "Save changes to “cancel-during-save.png” before moving on?" };
            assert_eq!(answer_alert(question, "Cancel"), 1);
            deliver(reply);
            stayed.push(look_is_open(&window) && shown_document(&window) == ("cancel-during-save.png".into(), false));
            assert_eq!(image::image_dimensions(&original).unwrap(), (10, 30));
            window.close();
        }
        assert_eq!(stayed, [true, true], "Cancel keeps the saved picture open after a repeated step or close");
    }

    #[test]
    fn viewer_close_replaces_a_stale_step_question_when_idle() {
        let _lint = olo_kit::lint::Lint::new();
        let mut outcomes = Vec::new();
        for saved in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("idle-question.png");
            let next = dir.path().join("idle-next.png");
            picture_fixture(&original);
            picture_fixture(&next);
            let window = open(original, false);
            loaded(&window, "idle-question.png");
            let (events, deliver) = hold_picture_replies(&window);
            window.update(move |d, cx| {
                d.run("rotate-right", cx);
                d.leave(After::Open(next), cx);
                d.run(if saved { "save" } else { "rotate-right" }, cx);
            });
            if saved {
                deliver(picture_save_reply(&events));
            }
            assert_eq!(shown_document(&window), ("idle-question.png".into(), !saved));
            window.with(|cx| cx.request_close());
            let old_question = answer_alert("Save changes to “idle-question.png” before moving on?", "Cancel");
            let close_question = answer_alert("Save changes to “idle-question.png” before closing?", "Cancel");
            let open = look_is_open(&window);
            if open {
                assert_eq!(shown_document(&window), ("idle-question.png".into(), !saved));
            }
            outcomes.push((old_question, close_question, open));
            window.close();
        }
        assert_eq!(outcomes, [(0, 0, false), (0, 1, true)], "an idle Close uses the current edits and requested action");
    }

    #[test]
    fn viewer_checks_video_edits_before_stepping() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("video-cut-first.mp4");
        let next = dir.path().join("video-cut-next.mp4");
        video_fixture(&first);
        std::fs::copy(&first, &next).unwrap();
        let window = open(first, false);
        loaded(&window, "video-cut-first.mp4");
        olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
        edit_video(&window);
        for scale in [2.0, 1.75, 1.5, 1.25, 1.0] {
            olo_kit::lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
            olo_kit::lint::settle(&window);
            let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
            let row = |label: &str| {
                let (_, baseline, _) = lines.iter().find(|(s, _, _)| s.contains(label)).unwrap_or_else(|| panic!("Missing {label} in {lines:?}"));
                (baseline * scale).round() as i32
            };
            for label in ["Cut", "Add Mark", "Crop", " kept of ", "Export", "Done"] {
                assert_eq!(row(label), row("Mute"), "{label} and Mute at {scale}×. {lines:?}");
            }
        }
        window.update(|d, cx| {
            d.video_edit.as_mut().expect("video editor").selection = Some((0.3, 0.9));
            d.run("edit-cut", cx);
        });
        assert_eq!(press(&window, "down").0, "video-cut-first.mp4", "the cut must be considered before stepping");
        window.update(|d, cx| d.run("close", cx));
        assert_eq!(shown_document(&window).0, "video-cut-first.mp4");
        assert_eq!(answer_alert("Stop editing without exporting?", "Keep Editing"), 1);
        assert_eq!(shown_document(&window).0, "video-cut-first.mp4");
        assert_eq!(press(&window, "down").0, "video-cut-first.mp4");
        assert_eq!(answer_alert("Stop editing without exporting?", "Stop Editing"), 1);
        loaded(&window, "video-cut-next.mp4");
        assert_eq!(shown_document(&window), ("video-cut-next.mp4".into(), false));
        assert!(!olo_kit::lint::nodes(&window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Done")));
        edit_video(&window);
        window.update(|d, cx| {
            d.video_edit.as_mut().expect("video editor").selection = Some((0.3, 0.9));
            d.run("edit-cut", cx);
            d.run("close", cx);
        });
        assert_eq!(shown_document(&window), ("video-cut-next.mp4".into(), true));
        assert_eq!(answer_alert("Stop editing without exporting?", "Stop Editing"), 1);
    }

    /// Pause the worker once the MP4 is complete, before it takes a name.
    fn trim_until_sealed(folder: &Path) -> (olo_kit::WindowHandle<Doc>, std::sync::mpsc::Sender<()>) {
        let src = folder.join("Trip.mp4");
        video_fixture(&src);
        let window = open(src, false);
        loaded(&window, "Trip.mp4");
        olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
        let (sealed, resume) = video_edit::export_hold::at_seal();
        window.update(|d, cx| {
            d.run("trim", cx);
            d.run("trim-save", cx);
        });
        sealed.recv_timeout(HANG_GUARD).expect("the trim worker never finished writing");
        (window, resume)
    }

    #[test]
    fn viewer_trim_keeps_a_copy_that_arrived_during_the_save_and_ignores_the_old_part_link() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("Trip (trimmed).mp4");
        let part = first.with_extension("mp4.part");
        let other = dir.path().join("notes");
        std::fs::write(&other, b"notes").unwrap();
        symlink(&other, &part).unwrap();
        let (window, resume) = trim_until_sealed(dir.path());
        std::fs::write(&first, b"another copy").unwrap();
        resume.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "Trim to finish", |d, _| d.trimming.is_none());
        let shown = shown_document(&window).0;
        window.close();
        assert_eq!(shown, "Trip (trimmed) (2).mp4");
        assert_eq!(std::fs::read(first).unwrap(), b"another copy");
        assert_eq!(std::fs::read_link(part).unwrap(), other);
        assert_eq!(std::fs::read(other).unwrap(), b"notes");
        let copy = dir.path().join(shown);
        assert_eq!(copy.symlink_metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(olo_video::read::Video::open(&copy).unwrap().seconds(), 2.0);
    }

    #[test]
    fn viewer_trim_cancelled_after_sync_discards_only_its_own_draft() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("Trip (trimmed).mp4.part");
        std::fs::write(&part, b"unfinished download").unwrap();
        let (window, resume) = trim_until_sealed(dir.path());
        window.update(|d, cx| d.run("trim-cancel", cx));
        olo_kit::lint::settle(&window);
        resume.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "Trim to stop", |d, _| d.trimming.is_none());
        assert_eq!(shown_document(&window).0, "Trip.mp4");
        window.update(|d, cx| d.run("trim", cx));
        let can_retry = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Trim")));
        window.close();
        assert!(can_retry, "cancelling a trim left the player unable to trim again");
        assert_eq!(std::fs::read(part).unwrap(), b"unfinished download");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn viewer_trim_neither_publishes_nor_removes_a_replacement_draft() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let (window, resume) = trim_until_sealed(dir.path());
        let draft = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().path()).find(|p| !p.ends_with("Trip.mp4")).unwrap();
        let mode = draft.metadata().unwrap().permissions().mode() & 0o777;
        let moved = dir.path().join("moved");
        std::fs::rename(&draft, &moved).unwrap();
        symlink(&moved, &draft).unwrap();
        resume.send(()).unwrap();
        olo_kit::lint::until_drawn(&window, "Trim to finish", |d, _| d.trimming.is_none());
        assert_eq!(shown_document(&window).0, "Trip.mp4");
        assert_eq!(answer_alert("The video couldn’t be trimmed.", "OK"), 1);
        window.close();
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_link(draft).unwrap(), moved);
        assert!(!dir.path().join("Trip (trimmed).mp4").exists());
    }

    #[test]
    fn mp4_regression_editor_refuses_a_replacement_with_the_same_size_and_mtime() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Trip.mp4");
        let replacement = dir.path().join("replacement");
        video_fixture(&src);
        std::fs::copy(&src, &replacement).unwrap();
        let old = src.metadata().unwrap();
        std::fs::File::open(&replacement).unwrap().set_modified(old.modified().unwrap()).unwrap();
        let replaced = replacement.metadata().unwrap();
        assert_eq!((old.modified().unwrap(), old.len()), (replaced.modified().unwrap(), replaced.len()));
        assert_ne!(files::Identity::at(&src).unwrap(), files::Identity::at(&replacement).unwrap());
        let window = open(src.clone(), false);
        loaded(&window, "Trip.mp4");
        olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
        window.update(move |d, cx| {
            std::fs::rename(replacement, src).unwrap();
            d.run("edit-video", cx);
        });
        olo_kit::lint::until_drawn(&window, "Edit Video to finish opening", |d, _| !d.opening_video);
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, _| tx.send(d.video_edit.is_some()).unwrap());
        let editing = rx.recv_timeout(HANG_GUARD).unwrap();
        let alerts = answer_alert("“Trip.mp4” changed outside this window.", "OK");
        window.close();
        assert!(!editing);
        assert_eq!(alerts, 1);
    }

    #[test]
    fn mp4_regression_late_cancel_keeps_the_published_copy_error_visible() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Trip.mp4");
        video_fixture(&src);
        let window = open(src, false);
        loaded(&window, "Trip.mp4");
        for (error, alerts) in [("cancelled", 0), ("Trip (trimmed) (2).mp4: Input/output error", 1)] {
            window.update(move |d, cx| {
                d.trimming = Some(Arc::new(AtomicBool::new(true)));
                cx.send(DocMsg::Trimmed(d.load_id, Err(error.into())));
            });
            olo_kit::lint::until_drawn(&window, "Trim to finish", |d, _| d.trimming.is_none());
            olo_kit::lint::settle(&window);
            assert_eq!(answer_alert("The video couldn’t be trimmed.", "OK"), alerts);
        }
        window.close();
    }

    #[test]
    fn trim_regression_uses_the_video_the_player_opened() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Trip.mp4");
        let replacement = dir.path().join("replacement");
        video_fixture(&src);
        std::fs::copy(&src, &replacement).unwrap();
        let old = src.metadata().unwrap();
        std::fs::File::open(&replacement).unwrap().set_modified(old.modified().unwrap()).unwrap();
        let replaced = replacement.metadata().unwrap();
        assert_eq!((old.modified().unwrap(), old.len()), (replaced.modified().unwrap(), replaced.len()));
        let (asked, answer) = stall(&src);
        let window = open(src.clone(), false);
        asked();
        std::fs::rename(&replacement, &src).unwrap();
        drop(answer);
        olo_kit::lint::until_drawn(&window, "the replacement video", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).is_video()));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| tx.send((d.loaded_as, d.shown_file(cx))).unwrap());
        let (initial, shown) = rx.recv_timeout(HANG_GUARD).unwrap();
        window.close();
        assert_eq!(initial, Some(files::Identity::of(&old)));
        assert_ne!(initial, shown);
        assert_eq!(shown, files::Identity::at(&src).unwrap());
        video_edit::trim_new(&src, shown, 0.0, 1.0, &AtomicBool::new(false)).unwrap();
        std::fs::rename(dir.path().join("Trip (trimmed).mp4"), &src).unwrap();
        assert!(video_edit::trim_new(&src, shown, 0.0, 1.0, &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn trim_regression_upgrade_waits_for_cleanup_after_close_or_switch() {
        let _lint = olo_kit::lint::Lint::new();
        let mut waited = Vec::new();
        for close in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (window, resume) = trim_until_sealed(dir.path());
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |d, _| tx.send((d.shared.clone(), d.busy_said.clone(), d.trimming.clone().unwrap())).unwrap());
            let (shared, busy, cancel) = rx.recv_timeout(HANG_GUARD).unwrap();
            olo_kit::lint::until_drawn(&window, "the window to report the trim", |d, _| d.busy_said.load(Ordering::Relaxed));
            if close {
                window.close();
            } else {
                let next = dir.path().join("next.png");
                picture_fixture(&next);
                window.update(move |d, cx| d.load(next, cx));
                loaded(&window, "next.png");
            }
            let deadline = std::time::Instant::now() + HANG_GUARD;
            while busy.load(Ordering::Relaxed) || !cancel.load(Ordering::Relaxed) {
                assert!(std::time::Instant::now() < deadline, "the window didn't retire the trim");
                std::thread::park_timeout(std::time::Duration::from_millis(5));
            }
            waited.push(shared.upgrade_waits());
            resume.send(()).unwrap();
            while shared.upgrade_waits() || Arc::strong_count(&cancel) > 1 {
                assert!(std::time::Instant::now() < deadline, "the trim didn't finish");
                std::thread::park_timeout(std::time::Duration::from_millis(5));
            }
            if !close {
                window.close();
            }
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), if close { 1 } else { 2 });
        }
        assert_eq!(waited, [true, true], "upgrade should wait for each retiring worker");
    }

    fn menu_enabled(d: &Doc, cx: &WindowCx, command: &str) -> bool {
        d.menus(cx)
            .iter()
            .flat_map(|m| &m.items)
            .find_map(|item| match item {
                olo_kit::MenuItem::Action(a) if a.command.as_ref() == command => Some(a.enabled),
                _ => None,
            })
            .expect("missing menu item")
    }

    #[test]
    fn video_menus_follow_the_keyboard_profile() {
        use olo_protocol::{KeyboardProfile, Keys, Platform, app_keys, shortcuts};

        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Trip.mp4");
        video_fixture(&path);
        let window = open(path, false);
        loaded(&window, "Trip.mp4");
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| tx.send(d.menus(cx)).unwrap());
        let menus = rx.recv_timeout(HANG_GUARD).unwrap();
        window.close();

        let keys = |command: &str, profile: &KeyboardProfile| {
            let item = menus.iter().find_map(|m| m.find_action(command)).expect(command);
            let entry = app_keys::app_key(APP_ID, item.keyed_as.unwrap_or(&item.command)).expect(command);
            shortcuts::working_keys(entry.id, profile)
        };
        for (platform, modifier) in [(Platform::Mac, "Cmd"), (Platform::Windows, "Ctrl"), (Platform::Beos, "Alt")] {
            let profile = KeyboardProfile::builtin(platform);
            for (command, key) in [("edit-video", "E"), ("trim", "T"), ("video-actual", "0"), ("video-fit", "9"), ("video-fill", "Shift+9")] {
                assert_eq!(keys(command, &profile), [format!("{modifier}+{key}").parse::<Keys>().unwrap()], "{platform:?} {command}");
            }
        }
        let mut profile = KeyboardProfile::builtin(Platform::Windows);
        profile.shortcuts.insert("viewer.zoom-100".into(), Vec::new());
        profile.shortcuts.insert("viewer.zoom-fit".into(), vec!["Ctrl+F7".into()]);
        assert!(keys("video-actual", &profile).is_empty());
        assert_eq!(keys("video-fit", &profile), ["Ctrl+F7".parse::<Keys>().unwrap()]);
    }

    #[test]
    fn video_menus_take_two_step_shortcuts_only_when_enabled() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Trip.mp4");
        video_fixture(&path);
        let window = open(path, false);
        loaded(&window, "Trip.mp4");
        olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));

        // On a second press the server invokes the profile command.
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            d.run("video-fill", cx);
            let fit = d.command("zoom-fit", cx) && matches!(&d.content, Content::Other(p) if p.read(cx).video_zoom() == VideoZoom::Fit);
            let actual = d.command("zoom-100", cx) && matches!(&d.content, Content::Other(p) if p.read(cx).video_zoom() == VideoZoom::Actual);
            d.run("trim", cx);
            let blocked = !menu_enabled(d, cx, "edit-video") && !d.command("toggle-video-edit", cx) && !d.opening_video;
            d.run("trim-cancel", cx);
            tx.send((fit, actual, blocked)).unwrap();
        });
        let player = rx.recv_timeout(HANG_GUARD).unwrap();

        edit_video(&window);
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let menus = d.menus(cx);
            let blocked = !d.command("cut", cx) && !d.command("undo", cx);
            let marked = d.command("crop", cx) && menu_enabled(d, cx, "edit-cut");
            let cut = d.command("cut", cx) && !menu_enabled(d, cx, "edit-cut");
            let undo = d.command("undo", cx) && menu_enabled(d, cx, "edit-redo");
            let redo = d.command("redo", cx) && !menu_enabled(d, cx, "edit-redo");
            d.command("undo", cx);
            d.command("undo", cx);
            let done = d.command("toggle-video-edit", cx) && d.video_edit.is_none();
            tx.send((menus, [blocked, marked, cut, undo, redo, done])).unwrap();
        });
        let (menus, actions) = rx.recv_timeout(HANG_GUARD).unwrap();
        window.close();
        assert_eq!(player, (true, true, true), "Fit, Actual Size and Edit while trimming");
        assert_eq!(actions, [true; 6], "disabled commands, Add Mark, Cut, Undo, Redo and Done Editing");
        for (command, id) in
            [("edit-undo", "app.undo"), ("edit-redo", "app.redo"), ("edit-cut", "app.cut"), ("edit-add-mark", "viewer.crop"), ("edit-export", "viewer.export"), ("edit-done", "viewer.edit-video")]
        {
            let item = menus.iter().find_map(|m| m.find_action(command)).expect(command);
            let entry = olo_protocol::app_keys::app_key(APP_ID, item.keyed_as.unwrap_or(&item.command)).expect(command);
            assert_eq!(entry.id, id, "{command}");
        }
    }

    #[test]
    fn the_video_timeline_borrows_space_until_done_or_a_manual_resize() {
        use olo_kit::lint;

        let _lint = lint::Lint::new();
        let dir = crate::test_dir::new("viewer-timeline-");
        let path = dir.path().join("Trip.mp4");
        video_fixture(&path);
        let window = open(path, false);
        loaded(&window, "Trip.mp4");
        let settled_size = || {
            lint::settle(&window);
            lint::drawn(&window, |cx| cx.viewport_size())
        };
        let resize = |w, h| {
            window.update(move |_, cx| cx.resize_window(size(px(w), px(h))));
            assert_eq!(settled_size(), size(px(w), px(h)));
        };
        let saved = || {
            let state = lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doc, cx| d.save_state(cx).unwrap()).unwrap());
            serde_json::from_str::<SavedDoc>(&state).unwrap().shown.size
        };

        // At 1.25× a 642-point window spans 803 pixels. Reopening
        // the timeline kept that fraction and added its height again.
        for (viewport, player) in [(803. / 1.25, 642f32), (480., 480.)] {
            resize(viewport, 320.);
            for _ in 0..2 {
                edit_video(&window);
                let editing = settled_size();
                assert_eq!(editing.width, px(player.max(640.)));
                assert!(editing.height > px(320.));
                assert_eq!(saved(), Some((player, 320.)));
                window.update(|d, cx| d.run("edit-done", cx));
                assert_eq!(settled_size(), size(px(player), px(320.)));
            }
        }

        // Done while tiled or full screen must give the timeline's
        // space back only after the window returns to its own size.
        let configure = |bounds, state| {
            window.update(move |_, cx| cx.headless_configure(bounds, state));
            lint::until_drawn(&window, "the compositor's size and state", move |_, cx| cx.held_state() == state && cx.viewport_size() == bounds);
            assert_eq!(settled_size(), bounds);
        };
        let free = olo_kit::WindowState::default();
        for held in [olo_kit::WindowState { tiling: olo_kit::Tiling::tiled(), ..free }, olo_kit::WindowState { fullscreen: true, ..free }] {
            resize(642., 320.);
            edit_video(&window);
            let editing = settled_size();
            let large = size(px(720.), px(740.));
            configure(large, held);
            window.update(|d, cx| d.run("edit-done", cx));
            lint::until_drawn(&window, "the held player", |d, _| d.video_edit.is_none());
            assert_eq!(settled_size(), large);
            if held.tiling.is_tiled() {
                // Restore releases the tile before the first step. The
                // last two configures can have identical dimensions.
                let moving = olo_kit::WindowState { resizing: true, ..free };
                configure(large, moving);
                configure(size(px(680.), px(600.)), moving);
                configure(editing, moving);
                assert_eq!(saved(), Some((642., 320.)));
            }
            window.update(move |_, cx| cx.headless_configure(editing, free));
            lint::until_drawn(&window, "the floating player", move |_, cx| cx.held_state() == free);
            assert_eq!(settled_size(), size(px(642.), px(320.)));
        }

        resize(780., 460.);
        edit_video(&window);
        let editing = settled_size();
        window.update(|d, cx| {
            d.run("edit-add-mark", cx);
            d.run("edit-done", cx);
        });
        lint::until_drawn(&window, "discard question", |d, _| d.video_edit.as_ref().is_some_and(|e| e.has_question()));
        assert_eq!(answer_alert("Stop editing without exporting?", "Keep Editing"), 1);
        lint::until_drawn(&window, "the editor after Keep Editing", |d, _| d.video_edit.as_ref().is_some_and(|e| !e.has_question()));
        assert_eq!(settled_size(), editing);
        resize(620., f32::from(editing.height));
        window.update(|d, cx| d.run("edit-done", cx));
        lint::until_drawn(&window, "discard question", |d, _| d.video_edit.as_ref().is_some_and(|e| e.has_question()));
        assert_eq!(answer_alert("Stop editing without exporting?", "Stop Editing"), 1);
        lint::until_drawn(&window, "the player", |d, _| d.video_edit.is_none());
        assert_eq!(settled_size(), size(px(620.), editing.height));
        assert_eq!(saved(), Some((620., f32::from(editing.height))));
        window.close();
    }

    #[test]
    fn trim_regression_menu_waits_while_the_editor_opens() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Trip.mp4");
        video_fixture(&src);
        let window = open(src, false);
        loaded(&window, "Trip.mp4");
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            d.run("edit-video", cx);
            let enabled = menu_enabled(d, cx, "trim");
            d.run("trim", cx);
            let began = matches!(&d.content, Content::Other(p) if p.read(cx).trimming().is_some());
            tx.send((d.opening_video, enabled, began)).unwrap();
        });
        let state = rx.recv_timeout(HANG_GUARD).unwrap();
        window.close();
        assert_eq!(state, (true, false, false));
    }

    #[test]
    fn a_video_exposes_the_playback_and_edit_controls_in_the_window_language() {
        use olo_kit::lint;
        if !lint::own_program_in_own_state("key_tests::a_video_exposes_the_playback_and_edit_controls_in_the_window_language", |child| {
            child.env("OLO_LANGUAGE", "it");
        }) {
            return;
        }
        let _lint = lint::Lint::new();
        olo_kit::words::set("it");
        let dir = crate::test_dir::new("viewer-transport-");
        let src = dir.path().join("Save.mp4");
        video_fixture(&src);
        let window = open(src, false);
        loaded(&window, "Save.mp4");
        window.update(|d, cx| {
            d.run("speed-1.5", cx);
            d.run("trim", cx);
        });
        let controls = || lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        let handles = || {
            let nodes = controls();
            for (name, value) in [("Inizio del taglio", "0:00"), ("Fine del taglio", "0:02")] {
                assert!(nodes.iter().any(|n| n.role == "Slider" && n.name.as_deref() == Some(name) && n.value.as_deref() == Some(value)), "Missing {name} at {value} in {nodes:?}");
            }
        };
        handles();
        let normal = lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doc, cx| d.menus(cx).iter().find_map(|m| m.find_action("speed-1")).unwrap().label.to_string()).unwrap());
        let lines = lint::drawn(&window, olo_kit::review::drawn_lines);
        assert!(normal == "1× (Normale)" && lines.iter().any(|(t, _, _)| t == "0:02 conservati"), "{normal:?} {lines:?}");
        window.update(|d, cx| d.run("trim-cancel", cx));
        edit_video(&window);
        window.update(|d, cx| d.run("edit-add-mark", cx));
        lint::settle(&window);
        handles();
        let nodes = controls();
        for (role, name) in [("Slider", "Posizione"), ("Slider", "Sequenza temporale"), ("Button", "Segno: Mark 1"), ("Image", "Save")] {
            assert!(nodes.iter().any(|n| n.role == role && n.name.as_deref() == Some(name)), "Missing {name} in {nodes:?}");
        }
        assert!(nodes.iter().any(|n| n.role == "Button" && matches!(n.name.as_deref(), Some("Riproduci" | "Pausa"))));
        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Velocità di riproduzione") && n.value.as_deref() == Some("1.5×")));
        window.update(|_, cx| {
            olo_kit::words::set("de");
            cx.resize_window(size(px(630.), px(369.)));
            cx.refresh();
        });
        lint::settle(&window);
        let nodes = controls();
        let button = |name: &str| nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(name) && n.enabled && !n.offscreen).unwrap();
        let export = button("Exportieren …");
        let done = button("Fertig");
        let status = nodes.iter().find(|n| n.name.as_deref() == Some("0:02 von 0:02 behalten") && !n.offscreen).unwrap();
        assert!(status.x + status.width <= export.x && export.x + export.width <= done.x && done.x + done.width <= 630.);
        let lines = lint::drawn(&window, olo_kit::review::drawn_lines);
        assert!(lines.iter().any(|(t, _, _)| t.starts_with("0:02") && t.ends_with('…')), "The kept duration should fit in a quarter tile. {lines:?}");
        let mut missing = Vec::new();
        for (width, height) in [(417., 769.), (1270., 236.)] {
            window.update(move |_, cx| cx.resize_window(size(px(width), px(height))));
            lint::settle(&window);
            let nodes = controls();
            for (role, name, min_width) in [
                ("Image", "Save", 1.),
                ("Slider", "Zeitleiste", 1.),
                ("Button", "Ausschneiden", button("Ausschneiden").width),
                ("CheckBox", "Stumm", 1.),
                ("Button", "Exportieren …", export.width),
                ("Button", "Fertig", done.width),
            ] {
                if !nodes.iter().any(|n| {
                    n.role == role && n.name.as_deref() == Some(name) && n.enabled && !n.offscreen && n.width >= min_width && n.height > 0. && n.x + n.width <= width && n.y + n.height <= height
                }) {
                    missing.push((width, height, name));
                }
            }
        }
        assert!(missing.is_empty(), "Missing from a third of the screen: {missing:?}");
        window.close();
    }

    #[test]
    fn trim_regression_dragging_to_the_shortest_selection_keeps_trim_available() {
        use olo_kit::lint::{drawn, until_drawn};
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-short-trim-");
        let src = dir.path().join("Trip.mp4");
        let short = dir.path().join("Short.mp4");
        video_fixture(&src);
        olo_video::trim::trim(&src, &short, 0., 0.5).unwrap();
        let window = open(short, false);
        loaded(&window, "Short.mp4");
        until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 0.0)));
        window.update(|d, cx| d.run("trim", cx));
        let [from, to] = drawn(&window, |cx| {
            let tree = olo_kit::agent::tree(cx);
            ["Trim Start", "Trim End"].map(|name| {
                let handle = tree.nodes.iter().find(|n| n.role == "Slider" && n.name.as_deref() == Some(olo_kit::words::tr(name))).unwrap();
                point(px(handle.x + handle.width / 2.), px(handle.y + handle.height / 2.))
            })
        });
        drawn(&window, move |cx| cx.headless_button(from, MouseButton::Left, true)).recv_timeout(HANG_GUARD).unwrap();
        drawn(&window, move |cx| cx.headless_move(to, Some(MouseButton::Left), Default::default())).recv_timeout(HANG_GUARD).unwrap();
        drawn(&window, move |cx| cx.headless_button(to, MouseButton::Left, false)).recv_timeout(HANG_GUARD).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let Content::Other(p) = &d.content else { panic!("no video") };
            tx.send((p.read(cx).trimming().unwrap(), menu_enabled(d, cx, "trim-save"))).unwrap();
        });
        let ((start, end), enabled) = rx.recv_timeout(HANG_GUARD).unwrap();
        window.close();
        assert!((end - start - 0.1).abs() < 1e-9, "{start}..{end}");
        assert!(enabled, "the handles allow {start}..{end} but Trim is disabled");
    }

    #[test]
    fn trim_regression_short_selection_disables_menu_button_and_command() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Trip.mp4");
        let short = dir.path().join("Short.mp4");
        video_fixture(&src);
        olo_video::trim::trim(&src, &short, 0.0, 0.05).unwrap();
        let window = open(short, false);
        loaded(&window, "Short.mp4");
        window.update(|d, cx| d.run("trim", cx));
        let button = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes.into_iter().find(|n| n.role == "Button" && n.name.as_deref() == Some("Trim")).map(|n| n.enabled));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let enabled = menu_enabled(d, cx, "trim-save");
            d.run("trim-save", cx);
            tx.send((enabled, d.trimming.is_some())).unwrap();
        });
        let (enabled, began) = rx.recv_timeout(HANG_GUARD).unwrap();
        olo_kit::lint::until_drawn(&window, "no trim running", |d, _| d.trimming.is_none());
        window.close();
        assert_eq!((button, enabled, began), (Some(false), false, false));
    }

    #[test]
    fn viewer_cancels_the_video_export_on_direct_close() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("direct-close.mp4");
        video_fixture(&path);
        let window = open(path, false);
        loaded(&window, "direct-close.mp4");
        olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
        let cancel = Arc::new(AtomicBool::new(false));
        let exporting = video_edit::Exporting { progress: 0.25, cancel: cancel.clone() };
        let (upgrades, waiting) = std::sync::mpsc::channel();
        edit_video(&window);
        window.update(move |d, _| {
            d.video_edit.as_mut().expect("video editor").exporting = Some(exporting);
            upgrades.send(d.busy_said.clone()).unwrap();
        });
        let busy = waiting.recv_timeout(HANG_GUARD).unwrap();
        olo_kit::lint::until_drawn(&window, "export keeps the window busy", |d, _| d.busy_said.load(Ordering::Relaxed));
        window.close();
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while busy.load(Ordering::Relaxed) {
            assert!(std::time::Instant::now() < deadline, "the window didn't close");
            std::thread::park_timeout(std::time::Duration::from_millis(5));
        }
        assert!(cancel.load(Ordering::Relaxed), "closing the window cancels its running export");
    }

    #[test]
    fn viewer_look_asks_about_video_edits_on_space_and_escape() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("look-video-edit.mp4");
        video_fixture(&path);
        let warnings: Vec<_> = ["space", "escape"]
            .into_iter()
            .map(|key| {
                let window = open(path.clone(), true);
                loaded(&window, "look-video-edit.mp4");
                olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
                edit_video(&window);
                window.update(|d, cx| {
                    d.video_edit.as_mut().expect("video editor").selection = Some((0.3, 0.9));
                    d.run("edit-cut", cx);
                });
                ask(&window, Box::new(move |cx| cx.headless_key(key)));
                let count = answer_alert("Stop editing without exporting?", "Keep Editing");
                if count == 1 {
                    assert_eq!(shown_document(&window), ("look-video-edit.mp4".into(), true));
                }
                window.close();
                count
            })
            .collect();
        assert_eq!(warnings, [1, 1], "Space and Escape both ask before closing the edited video");
    }

    #[test]
    fn viewer_look_waits_for_save_as_before_closing() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("look-save-as-original.png");
        let destination = dir.path().join("look-save-as-destination.png");
        picture_fixture(&first);
        let window = open(first, true);
        loaded(&window, "look-save-as-original.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(move |d, cx| {
            d.run("rotate-right", cx);
            d.chosen(Purpose::SaveAs, destination, After::Nothing, cx);
            d.run("rotate-right", cx);
        });
        let saved = picture_save_reply(&events);
        ask(&window, Box::new(|cx| cx.headless_key("space")));
        assert!(look_is_open(&window), "the look stays open while Save As is pending");
        assert_eq!(answer_alert("Save changes to “look-save-as-original.png” before closing?", "Cancel"), 0);
        deliver(saved);
        assert_eq!(shown_document(&window), ("look-save-as-destination.png".into(), true));
        assert_eq!(answer_alert("Save changes to “look-save-as-destination.png” before closing?", "Cancel"), 1);
        window.close();
    }

    #[test]
    fn the_crop_button_applies_the_dragged_selection() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Crop.png");
        image::RgbaImage::from_pixel(320, 200, image::Rgba([110, 50, 20, 255])).save(&path).unwrap();
        let window = open(path.clone(), false);
        loaded(&window, "Crop.png");
        window.update(|d, cx| d.run("crop", cx));
        olo_kit::lint::settle(&window);
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let Content::Other(p) = &d.content else { panic!("no picture") };
            tx.send(p.read(cx).image_view().read(cx).picture_bounds().unwrap().0).unwrap();
        });
        let bounds = rx.recv_timeout(HANG_GUARD).unwrap();
        let at = |f: f32| point(bounds.left() + bounds.size.width * f, bounds.top() + bounds.size.height * f);
        let (start, end) = (at(0.25), at(0.75));
        ask(&window, Box::new(move |cx| cx.headless_button(start, MouseButton::Left, true)));
        ask(&window, Box::new(move |cx| cx.headless_move(end, Some(MouseButton::Left), Default::default())));
        ask(&window, Box::new(move |cx| cx.headless_button(end, MouseButton::Left, false)));
        olo_kit::lint::settle(&window);
        assert!(olo_kit::lint::nodes(&window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Crop") && n.enabled));
        click_on(&window, "Button", "Crop");
        assert!(shown_document(&window).1, "clicking Crop left the picture unchanged");
        window.update(|d, cx| d.run("save", cx));
        olo_kit::lint::until_drawn(&window, "saved the cropped picture", |d, cx| !d.dirty(cx) && !d.writes_pending());
        assert_eq!(image::image_dimensions(&path).unwrap(), (160, 100));
        window.close();
    }

    #[test]
    fn dragging_a_crop_keeps_the_video_paused_and_the_play_button_usable() {
        use olo_kit::lint;
        let _lint = lint::Lint::new();
        let dir = crate::test_dir::new("viewer-crop-play-");
        let path = dir.path().join("Trip.mp4");
        video_fixture(&path);
        let window = open(path, false);
        loaded(&window, "Trip.mp4");
        edit_video(&window);
        // Opening the editor asks for a taller window. Tile that window
        // before choosing a crop on the picture at its new size.
        lint::settle(&window);
        window.update(|_, cx| cx.resize_window(size(px(1270.), px(236.))));
        lint::settle(&window);
        lint::until_drawn(&window, "a picture in the horizontal third", |_, cx| {
            cx.viewport_size() == size(px(1270.), px(236.)) && olo_kit::agent::tree(cx).nodes.iter().any(|n| n.role == "Image" && n.width > 0. && n.height > 0.)
        });
        window.update(|d, cx| {
            d.run("speed-0.25", cx);
            d.run("edit-crop", cx);
        });
        lint::settle(&window);
        let offers = |action| lint::nodes(&window).iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::words::tr(action)));
        assert!(offers("Play"));
        let frame = lint::nodes(&window).into_iter().find(|n| n.role == "Image").unwrap();
        let at = |f: f32| point(px(frame.x + frame.width * f), px(frame.y + frame.height * f));
        let (start, end) = (at(0.25), at(0.75));
        ask(&window, Box::new(move |cx| cx.headless_button(start, MouseButton::Left, true)));
        ask(&window, Box::new(move |cx| cx.headless_move(end, Some(MouseButton::Left), Default::default())));
        ask(&window, Box::new(move |cx| cx.headless_button(end, MouseButton::Left, false)));
        lint::settle(&window);
        let has_crop = || lint::nodes(&window).iter().any(|n| n.name.as_deref() == Some("32 × 32"));
        assert!(has_crop(), "No 32 × 32 crop on {frame:?}. Controls after the drag: {:?}", lint::nodes(&window));
        assert!(offers("Play"), "choosing the crop started the video");
        click_on(&window, "Button", olo_kit::words::tr("Play"));
        lint::settle(&window);
        assert!(offers("Pause") && has_crop());
        window.close();
    }

    #[test]
    fn viewer_look_escape_cancels_picture_and_video_crops() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("look-crop.png");
        let video = dir.path().join("look-crop.mp4");
        picture_fixture(&photo);
        video_fixture(&video);
        let cropped: Vec<_> = [(photo, "look-crop.png", false), (video, "look-crop.mp4", true)]
            .into_iter()
            .map(|(path, name, video)| {
                let window = open(path, true);
                loaded(&window, name);
                if video {
                    olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
                }
                if video {
                    edit_video(&window);
                }
                window.update(move |d, cx| {
                    if video {
                        d.run("edit-crop", cx);
                    } else {
                        d.run("crop", cx);
                    }
                });
                let cropping = |window: &olo_kit::WindowHandle<Doc>| {
                    let (tx, rx) = std::sync::mpsc::channel();
                    window.update(move |d, _| {
                        tx.send(d.edit.as_ref().is_some_and(|e| e.crop.is_some()) || d.video_edit.as_ref().is_some_and(|e| e.cropping.is_some())).unwrap();
                    });
                    rx.recv_timeout(HANG_GUARD).unwrap()
                };
                assert!(cropping(&window));
                ask(&window, Box::new(|cx| cx.headless_key("escape")));
                let result = look_is_open(&window).then(|| cropping(&window));
                window.close();
                result
            })
            .collect();
        assert_eq!(cropped, [Some(false), Some(false)], "Escape cancels either crop and keeps the look open");
    }

    /// A file on a disk that doesn't answer: which, what is told as it is asked, and what lets it
    /// answer.
    struct Stalled {
        path: PathBuf,
        told: std::sync::mpsc::Sender<()>,
        waits: std::sync::mpsc::Receiver<()>,
    }
    static STALLED: Mutex<Option<Stalled>> = Mutex::new(None);

    pub(super) fn answers(path: &Path) {
        let stalled = STALLED.lock().unwrap().take_if(|stalled| stalled.path == path);
        if let Some(Stalled { told, waits, .. }) = stalled {
            let _ = told.send(());
            let _ = waits.recv_timeout(HANG_GUARD);
        }
    }

    /// Wait for the worker to ask about `path`, then send or drop its reply to let it continue.
    /// Sending checks that this worker was still waiting when the window responded.
    pub(super) fn stall(path: &Path) -> (impl Fn(), std::sync::mpsc::Sender<()>) {
        let (told, asked) = std::sync::mpsc::channel();
        let (answer, waits) = std::sync::mpsc::channel();
        *STALLED.lock().unwrap() = Some(Stalled { path: path.to_owned(), told, waits });
        (move || asked.recv_timeout(HANG_GUARD).expect("hit the hang guard waiting for the disk to be asked"), answer)
    }

    /// A window is there and draws while the disk its file is on doesn't answer, and shows the
    /// file once it does: as it opens, as another program changes the file, and as a save here
    /// ends. (Fault: the window's own thread asked what the file was at each, so Viewer stood
    /// still for as long as a disk did.)
    #[test]
    fn viewer_a_disk_that_does_not_answer_holds_up_no_window() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("far-away.png");
        picture_fixture(&path);
        let (asked, answer) = stall(&path);
        let window = open(path.clone(), false);
        asked();
        olo_kit::lint::until_drawn(&window, "the window while the disk is asked", |d, _| matches!(d.content, Content::Loading));
        answer.send(()).expect("the disk worker stopped waiting before the window responded");
        loaded(&window, "far-away.png");

        // Crossing the drag threshold starts a read for apps that accept
        // image bytes. The pointer can be released before that read ends.
        let (asked, answer) = stall(&path);
        window.update(|d, cx| d.drag_out(cx));
        asked();
        let (tx, rx) = std::sync::mpsc::channel();
        window.with(move |cx| tx.send(cx.headless_button(cx.mouse_position(), MouseButton::Left, false)).unwrap());
        let released = rx.recv_timeout(std::time::Duration::from_secs(3)).ok().and_then(|done| done.recv_timeout(std::time::Duration::from_secs(3)).ok());
        answer.send(()).expect("the disk worker stopped waiting before the window responded");
        assert!(released.is_some(), "the picture read blocked the release");

        let told = |path: &Path| {
            let path = path.to_owned();
            window.update(move |_, cx| cx.send(DocMsg::OnDisk(vec![path])));
        };
        let (asked, answer) = stall(&path);
        image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 50, 110, 255])).save(&path).unwrap();
        told(&path);
        asked();
        olo_kit::lint::until_drawn(&window, "the window while the disk is asked again", |d, _| d.looking.is_some() && matches!(d.content, Content::Other(_)));
        // (Written once more meanwhile: what is there at the end is what shows.)
        picture_fixture(&path);
        told(&path);
        answer.send(()).expect("the disk worker stopped waiting before the window responded");
        let last = files::Identity::at(&path).unwrap();
        olo_kit::lint::until_drawn(&window, "the file as it was last written", move |d, cx| d.looking.is_none() && d.shown_file(cx) == last);
        loaded(&window, "far-away.png");

        // (Saved as another file, whose disk doesn't answer from then on. Told of it, the window
        // knows its own save and shows nothing again.)
        let saved = dir.path().join("saved.png");
        picture_fixture(&saved);
        let (_, reply) = hold_picture_replies(&window);
        let (to, target) = (saved.clone(), saved.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, _| {
            d.writing = Some(PendingSave { id: 0, target: SaveTarget::SaveAs(target) });
            let _ = tx.send(d.load_id);
        });
        let load = rx.recv_timeout(HANG_GUARD).unwrap();
        let (asked, answer) = stall(&saved);
        reply(EditEvent::Saved { id: 0, to, ops: Vec::new(), identity: files::Identity::at(&saved).unwrap() });
        olo_kit::lint::until_drawn(&window, "the save to end", |d, _| !d.writes_pending() && file_name(&d.path) == "saved.png");
        told(&saved);
        asked();
        olo_kit::lint::until_drawn(&window, "the window while the disk is asked of its save", |d, _| d.looking.is_some());
        answer.send(()).expect("the disk worker stopped waiting before the window responded");
        olo_kit::lint::until_drawn(&window, "the answer", |d, _| d.looking.is_none());
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, _| {
            let _ = tx.send(d.load_id);
        });
        assert_eq!(rx.recv_timeout(HANG_GUARD), Ok(load), "its own save was taken for another program’s");
        window.close();
    }

    /// What another program writes to the file while a save here is ending is
    /// what shows once that has ended. (Fault: told of it while it was still
    /// saving, the window took it for its own save's and went on showing that.)
    #[test]
    fn viewer_shows_what_another_program_wrote_as_it_saved() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.png");
        picture_fixture(&path);
        let window = open(path.clone(), false);
        loaded(&window, "shared.png");
        let (_, reply) = hold_picture_replies(&window);
        window.update(|d, _| d.writing = Some(PendingSave { id: 0, target: SaveTarget::InPlace }));
        // (Its own save's file, then the other program's in its place before the save is told.)
        image::RgbaImage::from_pixel(30, 30, image::Rgba([90, 50, 10, 255])).save(&path).unwrap();
        let identity = files::Identity::at(&path).unwrap();
        image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 50, 110, 255])).save(&path).unwrap();
        let last = files::Identity::at(&path).unwrap();
        let (asked, answer) = stall(&path);
        let told = path.clone();
        window.update(move |_, cx| cx.send(DocMsg::OnDisk(vec![told])));
        asked();
        drop(answer);
        olo_kit::lint::until_drawn(&window, "the answer", |d, _| d.looking.is_none());
        reply(EditEvent::Saved { id: 0, to: path.clone(), ops: Vec::new(), identity });
        olo_kit::lint::until_drawn(&window, "the other program’s file", move |d, cx| d.looking.is_none() && d.shown_file(cx) == last);
        loaded(&window, "shared.png");
        window.close();
    }

    /// And where the picture was edited again as it was saved, once that edit is undone: nothing
    /// here is unsaved any more. (Fault: the window went on showing its own save's.)
    #[test]
    fn viewer_shows_what_another_program_wrote_once_an_edit_is_undone() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("undone.png");
        picture_fixture(&path);
        let window = open(path.clone(), false);
        loaded(&window, "undone.png");
        let (events, deliver) = hold_picture_replies(&window);
        window.update(|d, cx| {
            for command in ["rotate-right", "save", "flip-h"] {
                d.run(command, cx);
            }
        });
        let saved = picture_save_reply(&events);
        image::RgbaImage::from_pixel(20, 20, image::Rgba([20, 50, 110, 255])).save(&path).unwrap();
        let last = files::Identity::at(&path).unwrap();
        let told = path.clone();
        window.update(move |_, cx| cx.send(DocMsg::OnDisk(vec![told])));
        olo_kit::lint::until_drawn(&window, "the other program’s file to be passed over", |d, _| d.missed);
        deliver(saved);
        olo_kit::lint::until_drawn(&window, "the save to end", |d, _| !d.writes_pending() && d.looking.is_none());
        assert_eq!(shown_document(&window), ("undone.png".into(), true));
        window.update(|d, cx| d.run("undo", cx));
        olo_kit::lint::until_drawn(&window, "the other program’s file", move |d, cx| d.looking.is_none() && d.shown_file(cx) == last);
        loaded(&window, "undone.png");
        window.close();
    }

    /// A look that only shows changes nothing: the Image menu, Trim, Edit
    /// Video, Save, a PDF's fields and its tools leave the file and the look
    /// as they were. Save As writes the file elsewhere as it is, and the look
    /// goes on showing the one it was opened on. (Fault: Armada's Quick Look
    /// opened the whole Viewer on a copy it deletes, so Save and Trim wrote
    /// into a folder about to go, and the next file closed it with the edits
    /// not saved.)
    #[test]
    fn viewer_a_look_that_only_shows_changes_nothing() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let (copies, kept) = (dir.path().join("copies"), dir.path().join("kept"));
        for folder in [&copies, &kept] {
            std::fs::create_dir(folder).unwrap();
        }
        // (What each did that a look mustn't: all of it said at once.)
        let mut wrong: Vec<String> = Vec::new();
        let save_as = |window: &olo_kit::WindowHandle<Doc>, from: &Path, to: PathBuf, before: &[u8]| {
            let (chosen, name) = (to.clone(), file_name(from));
            window.update(move |d, cx| d.chosen(Purpose::SaveAs, chosen, After::Nothing, cx));
            olo_kit::lint::until_drawn(window, "Save As to end", |d, _| !d.writes_pending());
            let mut wrong = Vec::new();
            if std::fs::read(&to).unwrap() != before {
                wrong.push(format!("Save As of {name} wrote other bytes than it has"));
            }
            if shown_document(window).0 != name {
                wrong.push(format!("Save As of {name} left the look on {}", shown_document(window).0));
            }
            wrong
        };

        let photo = copies.join("harbour.png");
        picture_fixture(&photo);
        // (Bytes a picture written again wouldn't have.)
        let mut before = std::fs::read(&photo).unwrap();
        before.extend_from_slice(b"what a camera wrote after the picture");
        std::fs::write(&photo, &before).unwrap();
        let window = look_only(photo.clone());
        loaded(&window, "harbour.png");
        wrong.extend(save_as(&window, &photo, kept.join("pier.png"), &before));
        // (Another file at its name since isn't the one the look shows.)
        let (another, seen, to) = (copies.join("another.png"), photo.clone(), kept.join("quay.png"));
        picture_fixture(&another);
        let chosen = to.clone();
        window.update(move |d, cx| {
            std::fs::rename(&another, &seen).unwrap();
            d.chosen(Purpose::SaveAs, chosen, After::Nothing, cx);
        });
        olo_kit::lint::until_drawn(&window, "Save As to end", |d, _| !d.writes_pending());
        if to.exists() {
            wrong.push("Save As wrote a file the look never showed".into());
        }
        std::fs::write(&photo, &before).unwrap();
        window.close();
        let window = look_only(photo.clone());
        loaded(&window, "harbour.png");
        window.update(|d, cx| {
            for command in ["rotate-right", "flip-h", "save", "crop"] {
                d.run(command, cx);
            }
        });
        olo_kit::lint::until_drawn(&window, "no write under way", |d, _| !d.writes_pending());
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let _ = tx.send(d.dirty(cx) || d.edit.as_ref().is_some_and(|e| e.crop.is_some()));
        });
        if rx.recv_timeout(HANG_GUARD).unwrap() || std::fs::read(&photo).unwrap() != before {
            wrong.push("the Image menu and Save changed a picture".into());
        }
        window.close();

        let film = copies.join("ferry.mp4");
        video_fixture(&film);
        let window = look_only(film);
        loaded(&window, "ferry.mp4");
        olo_kit::lint::until_drawn(&window, "video duration", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).duration().is_some_and(|n| n > 1.0)));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            d.run("trim", cx);
            d.run("edit-video", cx);
            let trimming = matches!(&d.content, Content::Other(p) if p.read(cx).trimming().is_some());
            let _ = tx.send((trimming, d.opening_video || d.video_edit.is_some()));
        });
        let (trimming, editing) = rx.recv_timeout(HANG_GUARD).unwrap();
        for (began, what) in [(trimming, "Trim…"), (editing, "Edit Video…")] {
            if began {
                wrong.push(format!("{what} began on a film"));
            }
        }
        window.close();

        let form = copies.join("mooring.pdf");
        let before = pdfdoc::tests::sample_form();
        std::fs::write(&form, &before).unwrap();
        let window = look_only(form.clone());
        olo_kit::lint::until_drawn(&window, "the form", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
        olo_kit::lint::settle(&window);
        wrong.extend(save_as(&window, &form, kept.join("berth.pdf"), &before));
        window.close();
        let window = look_only(form.clone());
        olo_kit::lint::until_drawn(&window, "the form", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
        olo_kit::lint::settle(&window);
        click_on(&window, "TextInput", "name");
        press(&window, "x->x");
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let typed = d.dirty(cx);
            d.run("tool-draw", cx);
            d.run("save", cx);
            let Content::Pdf(v) = &d.content else { return };
            let _ = tx.send((typed, v.read(cx).tool == Tool::Draw));
        });
        let (typed, drawing) = rx.recv_timeout(HANG_GUARD).unwrap();
        olo_kit::lint::until_drawn(&window, "no write under way", |d, _| !d.writes_pending());
        for (did, what) in [(typed, "a PDF’s field took what was typed"), (drawing, "a PDF’s Draw tool was taken"), (std::fs::read(&form).unwrap() != before, "Save wrote over a PDF")] {
            if did {
                wrong.push(what.into());
            }
        }
        window.close();
        assert_eq!(wrong, Vec::<String>::new());
    }

    /// A look put away with its Save As panel open takes the panel with it,
    /// over a host's file and over one of this computer's. (Fault: the panel
    /// stayed by itself, what was chosen in it went nowhere, and the Viewer
    /// ran on with the copy it had been shown; Save As chosen twice left the
    /// first of two there.)
    #[test]
    fn viewer_a_look_put_away_takes_its_panel_with_it() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("harbour.png");
        picture_fixture(&photo);
        for view_only in [true, false] {
            let window = open_as(photo.clone(), true, view_only);
            loaded(&window, "harbour.png");
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |d, cx| {
                d.run("save-as", cx);
                let _ = tx.send(d.panels.iter().map(|(_, panel)| panel.clone()).collect::<Vec<_>>());
            });
            let [panel] = &rx.recv_timeout(HANG_GUARD).unwrap()[..] else { panic!("no Save As panel of the look’s") };
            olo_kit::lint::drawn(panel, |_| ());
            // (Asked for again: the same one.)
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |d, cx| {
                d.run("save-as", cx);
                let _ = tx.send(d.panels.iter().map(|(_, panel)| panel.id()).collect::<Vec<_>>());
            });
            assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), [panel.id()], "two Save As panels");
            if !view_only {
                window.update(|d, cx| d.run("rotate-right", cx));
                window.messenger().send(DocMsg::LookOver);
                assert_eq!(shown_document(&window), ("harbour.png".into(), true));
                assert_eq!(answer_alert("Save changes to “harbour.png” before closing?", "Cancel"), 1);
                assert_eq!(shown_document(&window), ("harbour.png".into(), true));
                window.update(|d, cx| d.run("undo", cx));
            }
            // (As the app it follows puts it away.)
            window.messenger().send(DocMsg::LookOver);
            let until = std::time::Instant::now() + HANG_GUARD;
            while look_is_open(&window) || look_is_open(panel) {
                assert!(std::time::Instant::now() < until, "still open: the look {}, its panel {}", look_is_open(&window), look_is_open(panel));
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    fn look_is_open<V: olo_kit::View>(window: &olo_kit::WindowHandle<V>) -> bool {
        let id = window.id();
        olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
            let _ = reply.send(cx.window_id() == id);
        })
        .into_iter()
        .any(|open| open)
    }

    /// Edit Video…, as its menu item does, once the editor is up (the
    /// video is read for it on a worker).
    pub(super) fn edit_video(window: &olo_kit::WindowHandle<Doc>) {
        window.update(|d, cx| d.run("edit-video", cx));
        olo_kit::lint::until_drawn(window, "the video editor", |d, _| d.video_edit.is_some());
    }

    pub(super) fn video_fixture(path: &Path) {
        let mut encoder = olo_video::H264::new(64, 64, 10).unwrap();
        let mut muxer = olo_video::Mp4::create(path, 64, 64, 1000).unwrap();
        for _ in 0..20 {
            let (data, key) = encoder.encode(&[220; 64 * 64 * 4], 64 * 4, olo_video::Order::Rgba).unwrap();
            muxer.add(&data, key, 100).unwrap();
        }
        muxer.finish().unwrap();
    }

    pub(super) fn picture_fixture(path: &Path) {
        image::RgbaImage::from_pixel(30, 10, image::Rgba([110, 50, 20, 255])).save(path).unwrap();
    }

    pub(super) type PictureReply = Box<dyn Fn(EditEvent) + Send>;

    pub(super) fn hold_picture_replies(window: &olo_kit::WindowHandle<Doc>) -> (std::sync::mpsc::Receiver<EditEvent>, PictureReply) {
        let (events, rx) = std::sync::mpsc::channel();
        let (sender, op) = std::sync::mpsc::channel::<PictureReply>();
        window.update(move |d, cx| {
            let messages = d.picture_messages(cx);
            d.edit = Some(ImageEdit {
                editor: Editor::new(d.path.clone(), (30, 10), move |event| {
                    let _ = events.send(event);
                }),
                crop: None,
            });
            sender.send(Box::new(messages)).unwrap();
        });
        (rx, op.recv_timeout(HANG_GUARD).unwrap())
    }

    pub(super) fn picture_save_reply(rx: &std::sync::mpsc::Receiver<EditEvent>) -> EditEvent {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            let event = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("picture save reply");
            if !matches!(event, EditEvent::Shown { .. }) {
                return event;
            }
        }
    }

    fn writes_before_picture_preview(rx: &std::sync::mpsc::Receiver<EditEvent>, steps: usize) -> Vec<EditEvent> {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        let mut writes = Vec::new();
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("picture preview reply") {
                EditEvent::Shown { steps: shown, .. } if shown == steps => return writes,
                event @ (EditEvent::Saved { .. } | EditEvent::SaveFailed { .. }) => writes.push(event),
                _ => {}
            }
        }
    }

    fn expect_picture_write(event: &EditEvent, path: &Path, steps: Option<usize>) {
        let actual = match event {
            EditEvent::Saved { to, ops, .. } => (to.as_path(), Some(ops.len())),
            EditEvent::SaveFailed { to, .. } => (to.as_path(), None),
            _ => panic!("expected a write reply, got {event:?}"),
        };
        assert_eq!(actual, (path, steps));
    }

    type PdfReply = Box<dyn Fn(Event) + Send>;

    fn hold_pdf_replies(window: &olo_kit::WindowHandle<Doc>, path: PathBuf) -> (std::sync::mpsc::Receiver<Event>, PdfReply) {
        let (events, rx) = std::sync::mpsc::channel();
        let tx = pdfwork::start(path, move |event| {
            let _ = events.send(event);
        });
        assert!(matches!(rx.recv_timeout(HANG_GUARD).unwrap(), Event::Found(_)));
        let opened = rx.recv_timeout(HANG_GUARD).unwrap();
        assert!(matches!(opened, Event::Opened { editable: true, .. }));
        let (sender, op) = std::sync::mpsc::channel::<PdfReply>();
        window.update(move |d, cx| {
            d.load_id += 1;
            d.content = Content::Pdf(cx.new_view(move |cx| {
                let mut pdf = PdfView::new(tx);
                pdf.event(opened, cx);
                pdf
            }));
            sender.send(Box::new(pdf_messages(cx.messenger(), d.load_id, &d.path))).unwrap();
        });
        (rx, op.recv_timeout(HANG_GUARD).unwrap())
    }

    fn edit_pdf_text(d: &mut Doc, text: &str, cx: &mut Cx<Doc>) {
        let Content::Pdf(pdf) = &d.content else { panic!("PDF expected") };
        pdf.update(cx, |pdf, cx| {
            pdf.model.fields[0].value = pdfdoc::Value::Text(text.to_owned());
            cx.invalidate();
        });
    }

    fn pdf_write_reply(events: &std::sync::mpsc::Receiver<Event>) -> Event {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            let event = events.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("PDF write reply");
            match event {
                Event::Saved { .. } | Event::SaveFailed { .. } => return event,
                Event::Failed(reason) => panic!("{reason}"),
                _ => {}
            }
        }
    }

    pub(super) fn shown_document(window: &olo_kit::WindowHandle<Doc>) -> (String, bool) {
        let (sender, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            sender.send((file_name(&d.path), d.dirty(cx))).unwrap();
        });
        rx.recv_timeout(HANG_GUARD).unwrap()
    }

    pub(super) fn answer_alert(message: &'static str, button: &'static str) -> usize {
        olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
            cx.flush_then(move |cx| {
                let nodes = olo_kit::agent::tree(cx).nodes;
                let mut found = false;
                if nodes.iter().any(|n| n.name.as_deref().is_some_and(|name| name.contains(message)))
                    && let Some(button) = nodes.iter().find(|n| n.role == "Button" && n.name.as_deref() == Some(button))
                {
                    let at = olo_kit::point(olo_kit::px(button.x + button.width / 2.0), olo_kit::px(button.y + button.height / 2.0));
                    cx.click_at(at);
                    found = true;
                }
                let _ = reply.send(found);
            });
        })
        .into_iter()
        .filter(|found| *found)
        .count()
    }

    /// Viewer's arrows scroll a document taller than its window, by
    /// three lines of text a press, and stop at its foot without opening
    /// another file; where the document fits they open the next file, as
    /// → does beside a document no wider than the window. A look that
    /// follows a panel gives its panel every arrow, but those typed in
    /// Find's field.
    #[test]
    fn viewer_arrows_scroll_a_tall_document_and_open_the_next_file_where_it_fits() {
        const TEST: &str = "viewer_arrows_scroll_a_tall_document_and_open_the_next_file_where_it_fits";
        // (In a program of its own, whose output is read: what a look that
        // follows a panel tells the panel goes to its standard output.)
        if let Some(stdout) = olo_kit::lint::own_program(&format!("key_tests::{TEST}")) {
            let told: Vec<_> = stdout
                .lines()
                .filter_map(|line| {
                    if let Some((_, path)) = line.split_once("showing ") {
                        return Path::new(path).file_name()?.to_str();
                    }
                    line.starts_with("step ").then_some(line)
                })
                .collect();
            assert_eq!(told, ["a.txt", "step 1", "c.txt", "step 1"], "Each look should ask for the next file once. Find should keep its arrow keys.");
            return;
        }
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), (1..=120).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
        std::fs::write(dir.path().join("b.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "one\ntwo\nthree\n").unwrap();
        let open = |name: &str, follow: bool| {
            let window = open(dir.path().join(name), follow);
            loaded(&window, name);
            window
        };
        // The file shown once a key has been taken, and where line 5 and
        // the last line are drawn (None where they aren't).
        let press = |window: &olo_kit::WindowHandle<Doc>, key: &'static str| {
            let (file, nodes) = press(window, key);
            let y = |line: &str| nodes.iter().find(|n| n.name.as_deref() == Some(line)).map(|n| n.y);
            let shown = (file, y("line 5"), y("line 120"));
            println!("{key}: {shown:?}");
            shown
        };

        let a = open("a.txt", false);
        let (_, top, _) = press(&a, "home");
        let top = top.expect("line 5 drawn at the start");
        assert_eq!(press(&a, "down"), ("a.txt".to_owned(), Some(top - 48.0), None), "↓ on 120 lines");
        let (_, _, foot) = press(&a, "end");
        assert!(foot.is_some(), "End shows the last line");
        assert_eq!(press(&a, "down"), ("a.txt".to_owned(), None, foot), "↓ at the foot of 120 lines");
        assert_eq!(press(&a, "right").0, "b.txt", "→ beside lines no wider than the window");
        loaded(&a, "b.txt");
        assert_eq!(press(&a, "down").0, "c.txt", "↓ on 3 lines");
        a.close();

        let look = open("a.txt", true);
        assert_eq!(press(&look, "down"), ("a.txt".to_owned(), Some(top), None), "↓ in a look that follows a panel");
        look.update(|d, cx| d.run("find", cx));
        olo_kit::lint::until_drawn(&look, "Find's field to have the keyboard", |d, cx| matches!(&d.content, Content::Other(p) if p.read(cx).field_focused(cx)));
        // (Find's bar over the text moves it down.)
        let (_, under_find, _) = press(&look, "right");
        assert!(under_find.is_some_and(|y| y > top), "line 5 under Find's bar");
        assert_eq!(press(&look, "left"), ("a.txt".to_owned(), under_find, None), "← in Find's field");
        assert_eq!(press(&look, "down"), ("a.txt".to_owned(), under_find, None), "↓ in Find's field");
        look.close();

        // (On a copy alone in its folder, or among others that aren't its
        // panel's: the next file is the panel's to show.)
        let look = look_only(dir.path().join("c.txt"));
        loaded(&look, "c.txt");
        // A panel that stopped reading must not stop this window.
        let output = std::io::stdout().lock();
        let (tx, rx) = std::sync::mpsc::channel();
        look.update(move |d, cx| {
            d.run("next-file", cx);
            tx.send(()).unwrap();
        });
        let stepped = rx.recv_timeout(std::time::Duration::from_secs(3));
        drop(output);
        stepped.expect("the panel held the Viewer window");
        assert_eq!(press(&look, "home").0, "c.txt", "Go ▸ Next File in a look that only shows");
        look.close();
        assert!(finish_panel(HANG_GUARD), "the file panel never received the last step");
    }

    #[test]
    fn viewer_tells_which_rows_can_be_searched_in_a_large_csv() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("totals.csv");
        std::fs::write(&path, format!("Name,Count\n{}Last,2\n", "First,1\n".repeat(4999))).unwrap();
        let window = open(path, false);
        loaded(&window, "totals.csv");
        let notice = olo_kit::tr!("Only the first {} of {} are shown and searched.", olo_kit::words::grouped_count(4999, "1", "{n}"), olo_kit::words::grouped_count(5000, "1 row", "{n} rows"));
        let drawn = olo_kit::lint::nodes(&window);
        window.close();
        assert!(drawn.iter().any(|n| n.name.as_deref() == Some(notice.as_str()) && !n.offscreen), "no search limit on the table");
    }

    /// A table taller than its window: ↓ scrolls it two rows and leaves
    /// the row clicked chosen, and → opens the next file, the table being
    /// no wider than the window. A table wider than its window: → scrolls
    /// it sideways, and ↓ opens the next file, the table being no taller.
    #[test]
    fn viewer_arrows_scroll_a_table_the_way_it_overflows_and_leave_its_chosen_row() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tall.csv"), std::iter::once("name,count\n".to_owned()).chain((1..=100).map(|i| format!("row {i},{i}\n"))).collect::<String>()).unwrap();
        let line = |cell: &dyn Fn(usize) -> String| (1..=30).map(cell).collect::<Vec<_>>().join(",") + "\n";
        std::fs::write(dir.path().join("wide.csv"), line(&|c| format!("column {c}")) + &line(&|c| format!("cell {c}")) + &line(&|c| format!("more {c}"))).unwrap();
        std::fs::write(dir.path().join("z.txt"), "one\n").unwrap();
        let window = open(dir.path().join("tall.csv"), false);
        loaded(&window, "tall.csv");
        let row = |nodes: &[olo_kit::commands::UiNode], name: &str| nodes.iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|t| t.starts_with(name))).map(|n| (n.x, n.y));
        let chosen = |nodes: &[olo_kit::commands::UiNode]| nodes.iter().filter(|n| n.role == "Row" && n.selected == Some(true)).filter_map(|n| n.name.clone()).collect::<Vec<_>>();

        click(&window, "row 3");
        let (_, before) = press(&window, "home");
        assert_eq!(chosen(&before).len(), 1, "the row clicked is chosen");
        let (file, after) = press(&window, "down");
        let ((_, y0), (_, y1)) = (row(&before, "row 6").expect("row 6 drawn"), row(&after, "row 6").expect("row 6 drawn after ↓"));
        assert_eq!((file.as_str(), y0 - y1, chosen(&after)), ("tall.csv", 40.0, chosen(&before)), "↓ on a table of 100 rows");
        assert_eq!(press(&window, "right").0, "wide.csv", "→ beside a table no wider than the window");
        loaded(&window, "wide.csv");

        // (The title of its third column, C, whole in the window: a row is
        // read as much of it as shows, which starts at the list's edge
        // however it scrolls. No line of it is all names over numbers, so
        // its columns are titled by letter.)
        let title = |nodes: &[olo_kit::commands::UiNode]| nodes.iter().find(|n| n.role == "ColumnHeader" && n.name.as_deref() == Some("C")).map(|n| n.x);
        let (_, before) = press(&window, "home");
        let (file, after) = press(&window, "right");
        let (x0, x1) = (title(&before).expect("column C's title drawn"), title(&after).expect("column C's title drawn after →"));
        assert_eq!((file.as_str(), x0 - x1), ("wide.csv", 40.0), "→ on a table of 30 columns");
        assert_eq!(press(&window, "down").0, "z.txt", "↓ beside a table no taller than the window");
        window.close();
    }

    #[test]
    fn viewer_arrows_step_from_a_missing_file_or_an_open_folder() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        for name in ["A.txt", "C.txt"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        let middle = dir.path().join("B.txt");
        for folder in [false, true] {
            if folder {
                std::fs::create_dir(&middle).unwrap();
            }
            for (key, expected) in [("left", "A.txt"), ("right", "C.txt")] {
                let window = open(middle.clone(), false);
                olo_kit::lint::until_drawn(&window, "the file and both its neighbours", |d, _| d.siblings.len() >= 2 && !matches!(&d.content, Content::Loading));
                assert_eq!(press(&window, key).0, expected, "{key} from B.txt, folder: {folder}");
                window.close();
            }
        }
    }

    #[test]
    fn viewer_marks_the_edited_picture_in_the_windows_language() {
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", "de");
        })
        .is_some()
        {
            return;
        }
        olo_kit::words::set("de");
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Hafen.png");
        picture_fixture(&path);
        let window = open(path, false);
        loaded(&window, "Hafen.png");
        let title = || olo_kit::lint::drawn(&window, |cx| cx.window_title().to_string());
        window.update(|d, cx| d.run("rotate-right", cx));
        assert_eq!(title(), "Hafen.png · Bearbeitet");
        let image_names = |w: &olo_kit::WindowHandle<Doc>| olo_kit::lint::nodes(w).into_iter().filter(|n| n.role == "Image").filter_map(|n| n.name).collect::<Vec<_>>();
        olo_kit::lint::until_drawn(&window, "the turned picture", |d, _| d.edit.as_ref().is_some_and(|e| !e.editor.busy));
        let turned = image_names(&window);
        window.update(|d, cx| d.run("undo", cx));
        assert_eq!(title(), "Hafen.png");
        window.close();

        let path = dir.path().join("Open.svg");
        std::fs::write(&path, r#"<svg xmlns="http://www.w3.org/2000/svg" width="31" height="17"><rect width="31" height="17"/></svg>"#).unwrap();
        let drawing = open(path, false);
        loaded(&drawing, "Open.svg");
        let names = image_names(&drawing);
        assert_eq!(olo_kit::lint::drawn(&drawing, |cx| cx.window_title().to_string()), "Open.svg");
        drawing.close();
        assert!(turned.iter().any(|name| name == "Bearbeitetes Bild, 10 × 30") && names.iter().any(|name| name == "SVG-Zeichnung, 31 × 17"), "turned {turned:?}, drawing {names:?}");
    }

    /// A late answer from the worker of the PDF shown before (opened, a
    /// page drawn, a failure) is not taken for the one shown now: it
    /// keeps its own pages, name and save state. (It took the other's:
    /// the arrows step from a PDF still opening to the next.) A write of
    /// the one before that failed (an Export left for the next file) is
    /// said once, of the file it was then: the one a Save As adopted.
    /// (Dropped with the rest, it went unsaid; said, it named the file
    /// first opened.)
    #[test]
    fn viewer_takes_no_late_answer_from_the_last_pdf_for_the_next() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        pdf_of(&dir.path().join("a.pdf"), 1);
        pdf_of(&dir.path().join("b.pdf"), 1);
        pdf_of(&dir.path().join("c.pdf"), 3);
        let window = open(dir.path().join("a.pdf"), false);
        let pages = |window: &olo_kit::WindowHandle<Doc>, name: &'static str| {
            olo_kit::lint::until_drawn(window, name, move |d, cx| file_name(&d.path) == name && matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |d, cx| {
                let pages = if let Content::Pdf(v) = &d.content { v.read(cx).geoms.len() } else { 0 };
                let _ = tx.send(pages);
            });
            rx.recv_timeout(HANG_GUARD).unwrap()
        };
        assert_eq!(pages(&window, "a.pdf"), 1);
        // What a.pdf's worker sends, as it sends it.
        let (tx, rx) = std::sync::mpsc::channel();
        let b = dir.path().join("b.pdf");
        let target = b.clone();
        window.update(move |d, cx| {
            d.writing = Some(PendingSave { id: 0, target: SaveTarget::SaveAs(target) });
            let _ = tx.send(pdf_messages(cx.messenger(), d.load_id, &d.path));
        });
        let worker = rx.recv_timeout(HANG_GUARD).unwrap();
        // A Save As as b.pdf, adopted: the document is b.pdf now.
        let identity = files::Identity::at(&b).unwrap();
        worker(Event::Saved { id: 0, to: b, adopted: Some(pdfdoc::Model::default()), identity });
        assert_eq!(pages(&window, "b.pdf"), 1, "a.pdf saved as b.pdf");
        let c = dir.path().join("c.pdf");
        window.update(move |d, cx| d.load(c, cx));
        assert_eq!(pages(&window, "c.pdf"), 3);
        // What the worker sends now, as one still opening, or still
        // writing, would.
        worker(Event::Opened { geoms: vec![pdfdoc::PageGeom { size: (300.0, 400.0), transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0] }], model: pdfdoc::Model::default(), editable: false, source: None });
        worker(Event::Failed("late".to_owned()));
        worker(Event::SaveFailed { id: 1, reason: "the disk is full".to_owned(), why: None });
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, cx| {
            let shown = match &d.content {
                Content::Pdf(v) => format!("{}, {} pages, saving {}, edited {}", file_name(&d.path), v.read(cx).geoms.len(), v.read(cx).saving, d.dirty(cx)),
                Content::Failed(e) => format!("failed: {e}"),
                _ => "something else".to_owned(),
            };
            let _ = tx.send(shown);
        });
        assert_eq!(rx.recv_timeout(HANG_GUARD).unwrap(), "c.pdf, 3 pages, saving false, edited false", "c.pdf after a late answer from the last PDF's worker");
        // (In the catalog's words, in the language the test runs in; and
        // its own, as the tests of this program run side by side.)
        let said = |name: &str| olo_kit::tr!("“{}” couldn’t be saved.", name);
        let (adopted, first) = (said("b.pdf"), said("a.pdf"));
        let holding = olo_kit::ask_windows_with(HANG_GUARD, move |cx, reply| {
            let (adopted, first) = (adopted.clone(), first.clone());
            cx.flush_then(move |cx| {
                let nodes = olo_kit::agent::tree(cx).nodes;
                let count = |text: &str| nodes.iter().filter(|n| n.name.as_deref().is_some_and(|s| s.contains(text))).count();
                let holds = (count(&adopted), count(&first));
                if holds != (0, 0) {
                    cx.close_window();
                }
                let _ = reply.send(holds);
            });
        });
        window.close();
        let holds = holding.iter().fold((0, 0), |(b, a), (nb, na)| (b + nb, a + na));
        assert_eq!(holds, (1, 0), "b.pdf's failed write, then a.pdf's, said after c.pdf is shown");
    }

    #[test]
    fn holding_a_viewer_key_toggles_once_but_still_turns_pages() {
        if olo_kit::lint::own_program(std::thread::current().name().unwrap()).is_some() {
            return;
        }
        olo_kit::keys::use_command_profile(APP_ID);
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-key-repeat-");
        let path = dir.path().join("Field notes.pdf");
        pdf_of(&path, 3);
        let window = open(path, false);
        olo_kit::lint::until_drawn(&window, "the PDF", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
        let hold = |stroke: &'static str| {
            for is_held in [false, true] {
                let event = KeyDownEvent { keystroke: olo_kit::Keystroke::parse(stroke).unwrap(), is_held };
                ask(&window, Box::new(move |cx| cx.headless_key_event(event)));
                olo_kit::lint::settle(&window);
            }
            ask(&window, Box::new(move |cx| cx.headless_key_event(olo_kit::KeyUpEvent { keystroke: olo_kit::Keystroke::parse(stroke).unwrap() })));
        };
        let size_now = || {
            olo_kit::lint::settle(&window);
            olo_kit::lint::drawn(&window, |cx| cx.viewport_size())
        };
        let normal = size(px(800.), px(560.));
        window.update(move |_, cx| cx.resize_window(normal));
        assert_eq!(size_now(), normal);
        for enter in ["p", "ctrl-shift-p"] {
            hold(enter);
            assert_eq!(size_now(), size(px(420.), px(560.)), "{enter}");
            hold("right");
            assert!(olo_kit::lint::nodes(&window).iter().any(|n| n.role == "Page" && !n.offscreen && n.name.as_deref() == Some("Page 3")));
            hold("left");
            press(&window, enter);
            assert_eq!(size_now(), normal, "{enter}");
        }
        // This display does not acknowledge Full Screen. The menu
        // still shows whether Viewer has requested it.
        let choice = || olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doc, cx| d.menus(cx).iter().find_map(|m| m.find_action("fullscreen")).unwrap().label.to_string()).unwrap());
        let enter = choice();
        hold("f");
        assert_ne!(choice(), enter);
        window.close();
    }

    #[test]
    fn a_second_full_screen_key_or_escape_cancels_the_pending_request() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-full-screen-");
        let path = dir.path().join("Field notes.pdf");
        pdf_of(&path, 1);
        let window = open(path, false);
        olo_kit::lint::until_drawn(&window, "the PDF", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
        let choice = || olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doc, cx| d.menus(cx).iter().find_map(|m| m.find_action("fullscreen")).unwrap().label.to_string()).unwrap());
        let enter = choice();
        // No configure arrives between the two keys on a headless display.
        for cancel in ["escape", "f"] {
            press(&window, "f");
            assert_ne!(choice(), enter);
            press(&window, cancel);
            assert_eq!(choice(), enter);
            // The first request can still succeed after cancellation.
            window.update(|d, cx| {
                d.full_screen_state(true, cx);
                cx.invalidate();
            });
            assert_eq!(choice(), enter);
        }
        window.close();
    }

    #[test]
    fn a_pdf_keeps_its_window_size_through_presentation_and_full_screen() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = crate::test_dir::new("viewer-presentation-");
        let path = dir.path().join("Field notes.pdf");
        pdf_of(&path, 2);
        let window = open(path.clone(), false);
        olo_kit::lint::until_drawn(&window, "the PDF", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
        let settled_size = || {
            olo_kit::lint::settle(&window);
            olo_kit::lint::drawn(&window, |cx| cx.viewport_size())
        };
        // Wayland reports the rounded 1003 × 703 buffer at 1.25×. Reusing
        // its fractional size made the window grow on the next display.
        let original = size(px(802.), px(562.));
        let viewport = size(px(1003. / 1.25), px(703. / 1.25));
        for full in [false, true] {
            window.update(move |_, cx| cx.resize_window(viewport));
            assert_eq!(settled_size(), viewport);
            press(&window, "p");
            assert_eq!(settled_size(), size(px(422.), px(562.)));
            if full {
                press(&window, "f");
                // The headless display ignores Full Screen. Supply the
                // last drawn state before it returns the windowed frame.
                window.update(|d, cx| {
                    d.full_screen_state(true, cx);
                    cx.invalidate();
                });
            } else {
                press(&window, "escape");
            }
            assert_eq!(settled_size(), original);
        }

        let free = olo_kit::WindowState::default();
        let tiled = olo_kit::WindowState { tiling: olo_kit::Tiling::tiled(), ..free };
        let moving = olo_kit::WindowState { resizing: true, ..free };
        let tile = size(px(618.), px(753.));
        let slide = size(px(422.), px(562.));
        let configure = |bounds, state| {
            window.update(move |_, cx| cx.headless_configure(bounds, state));
            olo_kit::lint::until_drawn(&window, "the PDF window configure", move |_, cx| cx.held_state() == state && (!state.resizing || cx.viewport_size() == bounds));
            settled_size()
        };

        // Starting Presentation in a tile must not save the tile as the window's own size.
        assert_eq!(configure(tile, tiled), tile);
        press(&window, "p");
        assert_eq!(settled_size(), tile);
        assert_eq!(configure(original, free), slide);
        // The fitted page leaves a later manual resize alone. Reloading
        // the document in a tile fits it again once Restore finishes.
        let manual = size(px(637.), px(499.));
        assert_eq!(configure(manual, moving), manual);
        assert_eq!(configure(manual, free), manual);
        assert_eq!(configure(tile, tiled), tile);
        window.update(|d, cx| d.load(d.path.clone(), cx));
        olo_kit::lint::until_drawn(&window, "the reloaded PDF", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
        assert_eq!(settled_size(), tile);
        assert_eq!(configure(manual, moving), manual);
        assert_eq!(configure(manual, free), slide);
        press(&window, "escape");
        assert_eq!(settled_size(), original);

        // Escape can arrive before Restore or during its glide. The tile's
        // edges are released first and the final size can arrive twice.
        for during_glide in [false, true] {
            press(&window, "p");
            assert_eq!(settled_size(), slide);
            assert_eq!(configure(tile, tiled), tile);
            if during_glide {
                assert_eq!(configure(tile, moving), tile);
            }
            press(&window, "escape");
            assert_eq!(settled_size(), tile);
            let saved = olo_kit::lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doc, cx| d.save_state(cx).unwrap()).unwrap());
            assert_eq!(serde_json::from_str::<SavedDoc>(&saved).unwrap().shown.size, Some((802., 562.)));
            assert_eq!(configure(slide, moving), slide);
            assert_eq!(configure(slide, free), original);
        }
        window.close();

        // Escape after upgrading from a Viewer that saved the fractional size.
        let shown = serde_json::from_str(r#"{"presenting":true,"before":[802.4,562.4]}"#).unwrap();
        let restored = open_shown(path, false, false, shown);
        olo_kit::lint::until_drawn(&restored, "the restored PDF", |d, cx| matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded()));
        olo_kit::lint::settle(&restored);
        assert_eq!(olo_kit::lint::drawn(&restored, |cx| cx.viewport_size()), slide);
        press(&restored, "escape");
        olo_kit::lint::settle(&restored);
        assert_eq!(olo_kit::lint::drawn(&restored, |cx| cx.viewport_size()), original);
        restored.close();
    }

    #[test]
    fn a_deferred_presentation_size_does_not_follow_next_file_into_a_picture() {
        use olo_kit::lint;

        let _lint = lint::Lint::new();
        let dir = crate::test_dir::new("viewer-next-file-");
        let first = dir.path().join("First.pdf");
        pdf_of(&first, 1);
        pdf_with_size(&dir.path().join("Second.pdf"), 1, 400, 300);
        picture_fixture(&dir.path().join("Third.png"));
        let window = open(first, false);
        let pdf = |name: &'static str| {
            lint::until_drawn(&window, name, move |d, cx| {
                d.path.ends_with(name) && d.siblings.iter().any(|p| p.ends_with("Third.png")) && matches!(&d.content, Content::Pdf(v) if v.read(cx).loaded())
            });
            lint::settle(&window);
        };
        let saved = || {
            let state = lint::drawn(&window, |cx| cx.update_main_view(|d: &mut Doc, cx| d.save_state(cx).unwrap()).unwrap());
            serde_json::from_str::<SavedDoc>(&state).unwrap().shown
        };

        // Presentation stays on across PDFs and a reload of the same file.
        pdf("First.pdf");
        window.update(|_, cx| cx.resize_window(size(px(802.), px(562.))));
        lint::settle(&window);
        press(&window, "p");
        lint::settle(&window);
        window.update(|d, cx| d.run("next-file", cx));
        pdf("Second.pdf");
        let landscape = size(px(749.), px(562.));
        assert_eq!(lint::drawn(&window, |cx| cx.viewport_size()), landscape);
        window.update(|d, cx| d.load(d.path.clone(), cx));
        pdf("Second.pdf");
        assert_eq!(lint::drawn(&window, |cx| cx.viewport_size()), landscape);
        let second = saved();
        assert!(second.presenting);
        assert_eq!(second.before, Some((802., 562.)));

        // Leaving Presentation in a tile defers the resize. Next File
        // must leave the picture's own window size in the upgrade state.
        let tiled = olo_kit::WindowState { tiling: olo_kit::Tiling::tiled(), ..Default::default() };
        window.update(move |_, cx| cx.headless_configure(size(px(618.), px(753.)), tiled));
        lint::until_drawn(&window, "the tiled PDF", move |_, cx| cx.held_state() == tiled);
        press(&window, "escape");
        assert_eq!(saved().size, Some((802., 562.)));
        window.update(|d, cx| d.run("next-file", cx));
        loaded(&window, "Third.png");
        window.update(|_, cx| cx.headless_configure(size(px(422.), px(562.)), Default::default()));
        lint::until_drawn(&window, "the floating picture", |_, cx| !cx.held_state().held());
        window.update(|_, cx| cx.resize_window(size(px(723.), px(521.))));
        lint::settle(&window);
        let picture = saved();
        assert_eq!(picture.before, None);
        assert_eq!(picture.size, Some((723., 521.)));
        window.close();
    }

    /// A PDF of `pages` blank pages, 300 × 400 points each.
    fn pdf_of(path: &Path, pages: usize) {
        pdf_with_size(path, pages, 300, 400);
    }

    fn pdf_with_size(path: &Path, pages: usize, width: i32, height: i32) {
        use lopdf::{Dictionary, Document, Object, Stream};
        let mut doc = Document::with_version("1.7");
        let tree = doc.new_object_id();
        let kids: Vec<Object> = (0..pages)
            .map(|_| {
                let content = doc.add_object(Stream::new(Dictionary::new(), Vec::new()));
                let mut page = Dictionary::new();
                page.set("Type", "Page");
                page.set("Parent", tree);
                page.set("MediaBox", vec![0.into(), 0.into(), width.into(), height.into()]);
                page.set("Contents", content);
                Object::Reference(doc.add_object(page))
            })
            .collect();
        let mut tree_dict = Dictionary::new();
        tree_dict.set("Type", "Pages");
        tree_dict.set("Kids", kids);
        tree_dict.set("Count", pages as i64);
        doc.objects.insert(tree, Object::Dictionary(tree_dict));
        let mut catalog = Dictionary::new();
        catalog.set("Type", "Catalog");
        catalog.set("Pages", tree);
        let catalog = doc.add_object(catalog);
        doc.trailer.set("Root", catalog);
        doc.save(path).unwrap();
    }

    /// A Viewer window on `path` (`follow`: a look that follows a file
    /// panel).
    pub(super) fn open(path: PathBuf, follow: bool) -> olo_kit::WindowHandle<Doc> {
        open_as(path, follow, false)
    }

    fn open_as(path: PathBuf, follow: bool, view_only: bool) -> olo_kit::WindowHandle<Doc> {
        open_shown(path, follow, view_only, Shown::default())
    }

    fn open_shown(path: PathBuf, follow: bool, view_only: bool, shown: Shown) -> olo_kit::WindowHandle<Doc> {
        let (save_video, _) = std::sync::mpsc::channel();
        let shared = Arc::new(Shared { look: follow, follow, view_only, copies: Arc::default(), signatures: Mutex::default(), video: Arc::default(), save_video, busy: Mutex::default() });
        olo_kit::open_window(olo_kit::WindowOptions::new("Viewer", 480.0, 320.0), move |cx| Doc::new(1, shared, path, None, 1.0, shown, cx))
    }

    /// A look that only shows, on a copy its app deletes (Olo Agent
    /// Armada's Quick Look: `--look --follow --view-only`).
    fn look_only(path: PathBuf) -> olo_kit::WindowHandle<Doc> {
        open_as(path, true, true)
    }

    /// A key or a button handed to the window, which answers once it has
    /// taken it.
    type Pressed = Box<dyn FnOnce(&mut olo_kit::WindowCx) -> std::sync::mpsc::Receiver<()> + Send>;

    fn ask(window: &olo_kit::WindowHandle<Doc>, f: Pressed) {
        let (tx, rx) = std::sync::mpsc::channel();
        window.with(move |cx| {
            let _ = tx.send(f(cx));
        });
        rx.recv_timeout(HANG_GUARD).unwrap().recv_timeout(HANG_GUARD).unwrap();
    }

    /// The file shown once `key` has been taken, and what the window drew
    /// for it. (Read once the window has drawn what the key changed: what
    /// it drew before can hold the rows of where it was.)
    fn press(window: &olo_kit::WindowHandle<Doc>, key: &'static str) -> (String, Vec<olo_kit::commands::UiNode>) {
        ask(window, Box::new(move |cx: &mut olo_kit::WindowCx| cx.headless_key(key)));
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |d, _| {
            let _ = tx.send(file_name(&d.path));
        });
        let file = rx.recv_timeout(HANG_GUARD).unwrap();
        (file, olo_kit::lint::drawn(window, |cx| olo_kit::agent::tree(cx).nodes))
    }

    /// The left button pressed and let go in the middle of the row whose
    /// name starts `name`.
    fn click(window: &olo_kit::WindowHandle<Doc>, name: &'static str) {
        click_on(window, "Row", name);
    }

    fn click_on(window: &olo_kit::WindowHandle<Doc>, role: &'static str, name: &'static str) {
        let named = move |n: &olo_kit::commands::UiNode| n.role == role && n.name.as_deref().is_some_and(|t| t.starts_with(name));
        olo_kit::lint::until_drawn(window, name, move |_, cx| olo_kit::agent::tree(cx).nodes.iter().any(named));
        let node = olo_kit::lint::nodes(window).into_iter().find(|n| named(n)).unwrap_or_else(|| panic!("nothing drawn named {name}"));
        let middle = olo_kit::point(olo_kit::px(node.x + node.width / 2.0), olo_kit::px(node.y + node.height / 2.0));
        for down in [true, false] {
            ask(window, Box::new(move |cx: &mut olo_kit::WindowCx| cx.headless_button(middle, olo_kit::MouseButton::Left, down)));
        }
    }

    /// The document's file read and shown, the others in its folder
    /// listed (for the arrows to step to), and its window come to the size
    /// it asked for it.
    pub(super) fn loaded(window: &olo_kit::WindowHandle<Doc>, name: &str) {
        olo_kit::lint::until_drawn(window, name, |d, cx| !d.siblings.is_empty() && matches!(&d.content, Content::Other(p) if p.read(cx).item.path == d.path && p.read(cx).body().is_some()));
        olo_kit::lint::settle(window);
        println!("loaded: {name}");
    }
}
