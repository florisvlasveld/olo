//! Editing a video (Edit ▸ Edit Video…, ⌘E; `olo-viewer --edit PATH`, the
//! Edit of Screenshot's card after a recording), as CleanShot X's editor:
//! under the playing video, a timeline (pictures along it, the sound's
//! waveform, the marks, the playhead) with a handle at each end of what's
//! kept, and a bar of what can be done: Cut a stretch dragged out on the
//! timeline, Add and Delete marks, Crop (a frame dragged over the
//! picture), Mute, Export… (MP4 or GIF, size, frame rate, quality: on a
//! worker, with its progress and Cancel) and Done. Nothing is changed
//! until it's exported, as "NAME (edited).mp4" beside it; every step can
//! be undone. While it plays, what's cut is skipped. The export is
//! `olo_video::export`, as `olo-screenshot --export` (an agent's).

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use olo_kit::{
    Bounds, ClickEvent, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, LocalWindow, Messenger, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter,
    ParentElement as _, Pixels, RenderImage, Styled as _, View, ViewRef, WindowOptions, agent, canvas, div, metrics as m, point, px, size,
    style::{self, Align},
    theme,
    widgets::{
        Alert, Button, CheckBox, MenuField, StringView,
        buttons::{SMALL_BUTTON_HEIGHT, button_width},
    },
};

use olo_kit::{
    files::{
        Identity,
        entry::{self, Entry, Refused},
    },
    save_all::{OneWord, Turn},
    widgets::Report,
};

use crate::{
    After, Content, Doc, DocMsg,
    crop::CropFrame,
    save_all::{ActHere, Plan, RowEnd, end_row},
};

/// The timeline's rows (points): the marks' flags, the pictures, the
/// waveform.
const MARKS_H: f32 = 16.0;
const PICTURES_H: f32 = 40.0;
const WAVE_H: f32 = 26.0;
/// The whole timeline, with its margins.
pub const TIMELINE_H: f32 = m::TIGHT + MARKS_H + m::TIGHT + PICTURES_H + m::TIGHT + WAVE_H + m::TIGHT;
/// The bar under it.
pub const BAR_H: f32 = SMALL_BUTTON_HEIGHT + 2.0 * m::TIGHT;
/// Pictures made for the timeline, evenly along the video.
const PICTURES: usize = 48;
/// The waveform's peaks.
const PEAKS: usize = 1200;
/// How near a trim handle a press takes it (points).
const NEAR: f32 = 7.0;
/// The shortest stretch kept or cut (seconds).
const SHORTEST: f64 = 0.1;

/// What the edits are (a step of the history).
#[derive(Clone, Debug, PartialEq)]
pub struct Edits {
    /// The stretch kept, before the cuts.
    pub trim: (f64, f64),
    /// Stretches cut out (in order, apart).
    pub cuts: Vec<(f64, f64)>,
    /// What's kept of each picture (its pixels: x, y, w, h).
    pub crop: Option<[u32; 4]>,
    pub mute: bool,
    pub marks: Vec<(f64, String)>,
}

impl Edits {
    /// What's kept, in order.
    pub fn keep(&self) -> Vec<(f64, f64)> {
        let mut out = vec![self.trim];
        for &(ca, cb) in &self.cuts {
            out = out.into_iter().flat_map(|(a, b)| [(a, b.min(ca)), (a.max(cb), b)]).filter(|(a, b)| b - a > 1e-6).collect();
        }
        out
    }

    /// Where playing from `t` goes on: `t` if it's kept, else the start
    /// of the next stretch kept (None past the last).
    pub fn kept_from(&self, t: f64) -> Option<f64> {
        self.keep().into_iter().find_map(|(a, b)| {
            if t < a {
                Some(a)
            } else if t < b {
                Some(t)
            } else {
                None
            }
        })
    }

    /// A stretch cut out (joined with those it touches).
    pub fn cut(&mut self, (a, b): (f64, f64)) {
        let mut all = self.cuts.clone();
        all.push((a.min(b), a.max(b)));
        all.sort_by(|x, y| x.0.total_cmp(&y.0));
        let mut out: Vec<(f64, f64)> = Vec::new();
        for (a, b) in all {
            match out.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        self.cuts = out;
    }
}

/// An export under way.
pub struct Exporting {
    pub progress: f32,
    pub cancel: Arc<AtomicBool>,
}

/// A press on the timeline being dragged.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Drag {
    TrimStart,
    TrimEnd,
    /// A stretch dragged out from here (seconds).
    Select(f64),
}

pub struct VideoEdit {
    id: u64,
    question: Option<LocalWindow<Alert>>,
    pub path: PathBuf,
    pub duration: f64,
    pub now: Edits,
    undo: Vec<(String, Edits)>,
    redo: Vec<(String, Edits)>,
    /// A stretch dragged out on the timeline (to cut).
    pub selection: Option<(f64, f64)>,
    /// The mark chosen (to delete).
    pub mark: Option<usize>,
    /// The crop frame shown over the picture, being chosen.
    pub cropping: Option<CropFrame>,
    /// A press on the picture while cropping, and whether it has moved.
    crop_press: Option<bool>,
    drag: Option<Drag>,
    /// The timeline's pictures (made for `pictures_scale`).
    pictures: Vec<Option<Arc<RenderImage>>>,
    pictures_scale: f32,
    peaks: Option<Vec<f32>>,
    /// The workers making the pictures and peaks, stopped when it's done.
    work: Arc<AtomicBool>,
    pub exporting: Option<Exporting>,
    /// What the last export made, or why not.
    pub note: Option<String>,
    /// The edits exported last (nothing to lose on Done if they're these).
    exported: Option<Edits>,
    /// The video as it was when editing began, from the descriptor it was
    /// looked at through: a Save All export of a file changed since makes
    /// nothing.
    pub source: Option<Identity>,
    /// Its pictures' width, as read then (what a smaller export is a share
    /// of).
    width: u32,
    /// Where the timeline's strip was drawn (window points).
    strip: std::rc::Rc<std::cell::Cell<Bounds<Pixels>>>,
}

impl VideoEdit {
    fn new(id: u64, path: PathBuf, duration: f64, opened: Opened) -> VideoEdit {
        let Opened { source, width, marks } = opened;
        VideoEdit {
            id,
            question: None,
            path,
            duration,
            now: Edits { trim: (0.0, duration), cuts: Vec::new(), crop: None, mute: false, marks },
            undo: Vec::new(),
            redo: Vec::new(),
            selection: None,
            mark: None,
            cropping: None,
            crop_press: None,
            drag: None,
            pictures: vec![None; PICTURES],
            pictures_scale: 0.0,
            peaks: None,
            work: Arc::new(AtomicBool::new(false)),
            exporting: None,
            note: None,
            exported: None,
            source: Some(source),
            width,
            strip: Default::default(),
        }
    }

    /// The edits as they are, given: whether they are all exported.
    pub fn is_exported(&self, edits: &Edits) -> bool {
        self.exported.as_ref() == Some(edits)
    }

    /// Its number (what its workers' words name).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether its question about stopping without exporting is up.
    pub fn has_question(&self) -> bool {
        self.question.is_some()
    }

    /// Its question put away, as if Keep Editing.
    pub(crate) fn put_question_away(&mut self, cx: &mut Cx<Doc>) {
        if let Some(question) = self.question.take() {
            question.close(cx);
        }
    }

    /// Its question brought forward.
    pub(crate) fn raise_question(&self, cx: &mut Cx<Doc>) {
        if let Some(question) = self.question {
            question.with(cx, |cx| cx.activate_window());
        }
    }

    /// The options of an export made with `choices`.
    fn options(&self, choices: Choices) -> olo_video::export::Options {
        let gif = choices.format == 1;
        let width = {
            let full = self.now.crop.map(|c| c[2]).unwrap_or(self.width);
            let share = SIZES[choices.size.min(SIZES.len() - 1)].1;
            if share >= 1.0 { 0 } else { (full as f32 * share).round() as u32 }
        };
        olo_video::export::Options {
            format: if gif { olo_video::export::Format::Gif } else { olo_video::export::Format::Mp4 },
            width,
            fps: RATES[choices.fps.min(RATES.len() - 1)].1,
            quality: QUALITIES[choices.quality.min(QUALITIES.len() - 1)].1,
            encoder: olo_video::Choice::Auto,
            codec: olo_video::Codec::H264,
        }
    }

    /// The edits as they are now kept for Undo, the step named `name`.
    fn step(&mut self, name: &str) {
        self.undo.push((name.to_owned(), self.now.clone()));
        self.redo.clear();
        self.note = None;
    }

    /// What Undo and Redo would take back, by name.
    pub fn undo_name(&self) -> Option<&str> {
        self.undo.last().map(|(n, _)| n.as_str())
    }

    pub fn redo_name(&self) -> Option<&str> {
        self.redo.last().map(|(n, _)| n.as_str())
    }

    fn undo(&mut self) {
        if let Some((name, e)) = self.undo.pop() {
            self.redo.push((name, std::mem::replace(&mut self.now, e)));
            self.selection = None;
            self.mark = None;
        }
    }

    fn redo(&mut self) {
        if let Some((name, e)) = self.redo.pop() {
            self.undo.push((name, std::mem::replace(&mut self.now, e)));
            self.selection = None;
            self.mark = None;
        }
    }

    /// Edited since it was last exported (or ever, if never).
    pub fn unsaved(&self) -> bool {
        !self.undo.is_empty() && self.exported.as_ref() != Some(&self.now)
    }

    /// The edit for `olo_video::export`.
    fn edit(&self) -> olo_video::export::Edit {
        olo_video::export::Edit { keep: self.now.keep(), crop: self.now.crop, mute: self.now.mute, marks: Some(self.now.marks.clone()) }
    }

    /// The pictures and the waveform made on workers, for `scale`.
    fn start_work(&mut self, scale: f32, to: Messenger<DocMsg>) {
        self.work.store(true, Ordering::Relaxed);
        self.work = Arc::new(AtomicBool::new(false));
        self.pictures_scale = scale;
        self.pictures.iter_mut().for_each(|p| *p = None);
        let (path, stop, duration) = (self.path.clone(), self.work.clone(), self.duration);
        let id = self.id;
        let pictures = to.clone();
        std::thread::spawn(move || {
            let Ok(video) = olo_video::read::Video::open(&path) else { return };
            let h = ((PICTURES_H - 4.0) * scale).round().max(1.0) as u32;
            let w = ((h as f32 * video.width as f32 / video.height.max(1) as f32).round() as u32).max(1);
            let times: Vec<f64> = (0..PICTURES).map(|k| (k as f64 + 0.5) / PICTURES as f64 * duration).collect();
            let _ = video.pictures_near(&times, w, h, &stop, &mut |k, rgba| {
                let mut bgra = rgba.to_vec();
                for p in bgra.chunks_exact_mut(4) {
                    p.swap(0, 2);
                }
                if let Some(img) = image::RgbaImage::from_raw(w, h, bgra) {
                    pictures.send(DocMsg::EditPicture(id, k, scale, Arc::new(RenderImage::new([image::Frame::new(img)]))));
                }
                Ok(())
            });
        });
        if self.peaks.is_none() {
            let (path, stop) = (self.path.clone(), self.work.clone());
            std::thread::spawn(move || {
                if let Ok(p) = olo_video::export::peaks(&path, PEAKS, &stop) {
                    to.send(DocMsg::EditPeaks(id, p));
                }
            });
        }
    }

    /// The time at window x on the strip.
    fn time_at(&self, x: Pixels) -> f64 {
        let s = self.strip.get();
        (f64::from(f32::from(x - s.left()) / f32::from(s.size.width).max(1.0))).clamp(0.0, 1.0) * self.duration
    }

    /// Window x of time `t` on `strip`.
    fn x_of(strip: Bounds<Pixels>, duration: f64, t: f64) -> Pixels {
        strip.left() + strip.size.width * (t / duration.max(1e-6)).clamp(0.0, 1.0) as f32
    }
}

/// `n` "Mark N" titles' next.
fn next_mark_title(marks: &[(f64, String)]) -> String {
    let n = (1..).find(|n| !marks.iter().any(|(_, t)| *t == format!("Mark {n}"))).unwrap_or(1);
    format!("Mark {n}")
}

/// The names an edited copy of `src` is given, in turn: "NAME
/// (edited).mp4", "NAME (edited 2).mp4" and on. Looks at nothing.
pub(crate) fn edited_names<'a>(src: &'a Path, ext: &str) -> impl Iterator<Item = PathBuf> + 'a {
    // (The name's own bytes, whatever their encoding.)
    let stem = src.file_stem().unwrap_or_default().to_os_string();
    let ext = ext.to_owned();
    (1..).map(move |n| {
        let mut name = stem.clone();
        name.push(if n == 1 { format!(" (edited).{ext}") } else { format!(" (edited {n}).{ext}") });
        src.with_file_name(name)
    })
}

/// How many names an edited copy tries before it gives up.
pub(crate) const NAMES_TRIED: usize = 1000;

/// What a video is, read for its editor through one descriptor: the file
/// it is (a Save All export checks the one it exports is still that), its
/// pictures' width and its marks.
pub(crate) struct Opened {
    source: Identity,
    width: u32,
    marks: Vec<(f64, String)>,
}

/// `path` read for its editor ([`Opened`]), a video Olo can make again,
/// or why not. On a worker.
fn open_to_edit(path: &Path) -> Result<Opened, String> {
    let (file, source) = pinned(path).map_err(|e| e.to_string())?;
    let at = by_descriptor(&file);
    let width = olo_video::read::Video::open(&at)?.width;
    Ok(Opened { source, width, marks: olo_video::export::marks_of(&at) })
}

/// The plain file a video's name leads to, opened (a link at its name
/// followed as it is shown), and which file it is.
fn pinned(path: &Path) -> std::io::Result<(std::fs::File, Identity)> {
    let entry = Entry::open_to_read(path)?.ok_or(std::io::ErrorKind::NotFound)?;
    let file = entry.read_file()?;
    let identity = Identity::of(&file.metadata()?);
    Ok((file, identity))
}

/// Whether a video read through `file`, pinned as `source`, is still the
/// one edited: not written into, and still the file its name `src` leads
/// to, as [`pinned`] follows it. (Another video renamed over it leaves
/// the file held as it was.) The name is only looked at, so a pipe put
/// there holds up nothing.
fn still_edited(src: &Path, file: &std::fs::File, source: Option<Identity>) -> bool {
    let of = |m: std::io::Result<std::fs::Metadata>| m.ok().map(|m| Identity::of(&m));
    source.is_some() && of(file.metadata()) == source && of(std::fs::metadata(src)) == source
}

/// A name that reaches `file` itself, while it is open, whatever is put
/// at its own name meanwhile.
fn by_descriptor(file: &std::fs::File) -> PathBuf {
    use std::os::fd::AsRawFd as _;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// A Save All row's export of `src`'s `edit` to `to` (or the next of its
/// names after it, past those `promised` and never over anything),
/// through a draft beside it: on a worker. The video is read through one
/// descriptor, held open till the export is done, and only while it is
/// still the file edited (`source`). `stop` is Stop's, `cancel` the
/// export's own; `progress` hears how far it is.
#[allow(clippy::too_many_arguments)]
fn export_row(
    src: &Path,
    source: Option<Identity>,
    to: &Path,
    promised: &[PathBuf],
    edit: &olo_video::export::Edit,
    opts: &olo_video::export::Options,
    stop: &olo_kit::widgets::StopCheck,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
    words: &olo_kit::widgets::FailureWords,
) -> RowEnd {
    let original = || RowEnd::Failed(olo_kit::tr!("“{}” changed outside this window.", crate::file_name(src)));
    let file = match pinned(src) {
        Ok((file, identity)) if Some(identity) == source => file,
        Ok(_) => return original(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return original(),
        Err(e) => return RowEnd::Failed(words.io(src, &e)),
    };
    let folder = to.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let entry = match to.file_name().map(|name| Entry::leaf(folder, name)) {
        Some(Ok(entry)) => entry,
        Some(Err(e)) => return RowEnd::Failed(words.io(folder, &e)),
        None => return RowEnd::Failed(words.io(folder, &std::io::ErrorKind::InvalidInput.into())),
    };
    let mut draft = match entry.draft(0o666) {
        Ok(draft) => draft,
        Err(e) => return RowEnd::Failed(words.io(folder, &e)),
    };
    // (Dropped on any road out but the last, the draft removes itself, and
    // nothing else.)
    let made = draft.file().try_clone().map_err(|e| e.to_string()).and_then(|out| olo_video::export::export_mp4_into(&by_descriptor(&file), src, out, edit, opts, cancel, progress));
    if let Err(why) = made {
        return if stop.stopped() || cancel.load(Ordering::Relaxed) { RowEnd::Left } else { RowEnd::Failed(olo_kit::tr!("It couldn’t be written ({}).", why)) };
    }
    #[cfg(test)]
    export_hold::encoded();
    // (Stopped, or the editor gone: nothing goes under a name, and the
    // draft goes.)
    let halted = || stop.stopped() || cancel.load(Ordering::Relaxed);
    // (What the put, or the look at its folder, refused.)
    let refused = |why: Refused| match why {
        Refused::NoSafeNew => RowEnd::Failed(words.because(olo_kit::widgets::Reason::NoSafeNewFile)),
        Refused::Failed { error, put, .. } => RowEnd::Failed(words.io(put.as_ref().map_or(to, |(path, _)| path), &error)),
        _ => RowEnd::Failed(words.io(to, &std::io::ErrorKind::AlreadyExists.into())),
    };
    // (The folder is looked at first, even when the video is unchanged,
    // and one moved away is said as the put would say it. Then the video:
    // one written into or renamed over meanwhile is no longer the one
    // edited.)
    let moved_or_changed = || match entry.in_its_folder() {
        Err(why) => Some(refused(why)),
        Ok(()) => (!still_edited(src, &file, source)).then(original),
    };
    if halted() {
        return RowEnd::Left;
    }
    if let Some(end) = moved_or_changed() {
        return end;
    }
    let identity = match draft.seal(None) {
        Ok(identity) => identity,
        Err(e) => return RowEnd::Failed(words.io(folder, &e)),
    };
    #[cfg(test)]
    export_hold::sealed();
    // (Again once the draft is synced, before any name is tried.)
    if halted() {
        return RowEnd::Left;
    }
    if let Some(end) = moved_or_changed() {
        return end;
    }
    drop(file);
    // (`to`, then the names after it in the sequence but those promised to
    // other rows, bounded before the search: a name outside the sequence
    // finds nothing after it. Each is made just before it is tried, and a
    // stop ends the tries.)
    let after = edited_names(src, "mp4").take(NAMES_TRIED).skip_while(|n| n != to).skip(1).filter(|n| !promised.contains(n));
    let tried = std::iter::once(to.to_path_buf()).chain(after).filter_map(|n| n.file_name().map(|n| n.to_os_string())).take_while(|_| !halted());
    match entry.put_new_first(draft, tried, &entry::System) {
        Ok(name) => RowEnd::Saved(entry.folder().join(name), Some(identity)),
        Err(Refused::Taken) if halted() => RowEnd::Left,
        Err(why) => refused(why),
    }
}

/// An export asked for (Export…): `src`'s `edit` made as `opts` say,
/// through a draft beside it, under the first of its edited names that is
/// free once it is made (“NAME (edited).mp4”, “NAME (edited 2).mp4” and
/// on), never over anything: a name taken while it ran, by a Save All row
/// or another program, is passed over. The video is read through one
/// descriptor, held open till the export is made, and only while it is
/// still the file edited (`source`), as a Save All row's is. Cancelled
/// (Cancel, or the editor put away), nothing goes under a name. Where it
/// went and which file it is, or why not in the export's words. On a
/// worker.
fn export_new(
    src: &Path,
    source: Option<Identity>,
    edit: &olo_video::export::Edit,
    opts: &olo_video::export::Options,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
) -> Result<(PathBuf, Identity), String> {
    let names = edited_names(src, opts.format.extension()).take(NAMES_TRIED);
    let saved = save_copy(src, source, names, 0o666, cancel, &entry::System, |held, out, first| olo_video::export::export_into(held, src, out, first, edit, opts, cancel, progress).map(|_| ()))?;
    progress(1.0);
    Ok(saved)
}

/// Trim uses Screenshot's names, including the separate number after
/// “(trimmed)”. Keep the source stem's bytes even when it isn't UTF-8.
pub(super) fn trim_new(src: &Path, source: Option<Identity>, from: f64, to: f64, cancel: &AtomicBool) -> Result<PathBuf, String> {
    let mut stem = src.file_stem().unwrap_or_default().to_owned();
    stem.push(" (trimmed)");
    let names = (1..=999).map(|n| {
        let mut name = stem.clone();
        if n > 1 {
            name.push(format!(" ({n})"));
        }
        name.push(".mp4");
        src.with_file_name(name)
    });
    let (path, identity) = save_copy(src, source, names, 0o600, cancel, &entry::System, |held, out, _| olo_video::trim::trim_into(held, out, from, to, cancel).map(|_| ()))?;
    // Viewer opens the copy. Check that the name still holds it after the folder sync.
    if Identity::at(&path).map_err(|e| format!("{}: {e}", path.display()))? != Some(identity) {
        return Err(olo_kit::tr!("“{}” changed outside this window.", crate::file_name(&path)));
    }
    Ok(path)
}

/// Both Trim and Export write once through an open draft. The kit tries
/// each name in the same directory without replacing an existing entry.
fn save_copy(
    src: &Path,
    source: Option<Identity>,
    mut names: impl Iterator<Item = PathBuf>,
    mode: u32,
    cancel: &AtomicBool,
    calls: &dyn entry::Calls,
    write: impl FnOnce(&Path, std::fs::File, &Path) -> Result<(), String>,
) -> Result<(PathBuf, Identity), String> {
    let said = |at: &Path, e: std::io::Error| format!("{}: {e}", at.display());
    let changed = || olo_kit::tr!("“{}” changed outside this window.", crate::file_name(src));
    let cancelled = || cancel.load(Ordering::Relaxed);
    let file = match pinned(src) {
        Ok((file, identity)) if Some(identity) == source => file,
        Ok(_) => return Err(changed()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
        Err(e) => return Err(said(src, e)),
    };
    let first = names.next().ok_or_else(|| said(src, std::io::ErrorKind::InvalidInput.into()))?;
    let folder = first.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let entry = first.file_name().map_or_else(|| Err(std::io::ErrorKind::InvalidInput.into()), |name| Entry::leaf(folder, name)).map_err(|e| said(folder, e))?;
    // On early return the draft checks its name before removing it.
    let mut draft = entry.draft(mode).map_err(|e| said(folder, e))?;
    let out = draft.file().try_clone().map_err(|e| said(&first, e))?;
    let made = write(&by_descriptor(&file), out, &first);
    #[cfg(test)]
    export_hold::encoded();
    // A cancellation during the last write still discards the copy.
    if cancelled() {
        return Err("cancelled".into());
    }
    // (What the put, or the look at its folder, refused.)
    let refused = |why: Refused| match why {
        Refused::NoSafeNew => olo_kit::tr!("New files can’t be saved in “{}” without the risk of replacing another file.", crate::file_name(folder)),
        Refused::Failed { error, put, .. } => said(put.as_ref().map_or(&first, |(path, _)| path), error),
        _ => said(&first, std::io::ErrorKind::AlreadyExists.into()),
    };
    // (The folder is looked at first, even when the video is unchanged,
    // and one moved away is said as the put would say it. Then the video:
    // one written into or renamed over meanwhile is no longer the one
    // edited.)
    let moved_or_changed = || match entry.in_its_folder() {
        Err(why) => Some(refused(why)),
        Ok(()) => (!still_edited(src, &file, source)).then(changed),
    };
    // Report a moved folder or changed source even when writing failed.
    if let Some(why) = moved_or_changed() {
        return Err(why);
    }
    made?;
    let identity = draft.seal(None).map_err(|e| said(&first, e))?;
    #[cfg(test)]
    export_hold::sealed();
    if cancelled() {
        return Err("cancelled".into());
    }
    // (Again once the draft is synced, before any name is tried.)
    if let Some(why) = moved_or_changed() {
        return Err(why);
    }
    drop(file);
    // (Each name made just before it is tried, and a cancel ends the
    // tries.)
    let tried = std::iter::once(first.clone()).chain(names).filter_map(|n| n.file_name().map(|n| n.to_os_string())).take_while(|_| !cancelled());
    match entry.put_new_first(draft, tried, calls) {
        Ok(name) => Ok((src.with_file_name(name), identity)),
        // Once the copy has a name, report it even if Cancel arrived during the folder sync.
        Err(why @ Refused::Failed { put: Some(_), .. }) => Err(refused(why)),
        Err(_) if cancelled() => Err("cancelled".into()),
        Err(why) => Err(refused(why)),
    }
}

/// Let tests pause a video save at a specific step.
#[cfg(test)]
pub(crate) mod export_hold {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    type Held = (mpsc::Sender<()>, mpsc::Receiver<()>);

    /// One point an export can be held at, for the next export to reach
    /// it.
    struct Hold(Mutex<Option<Held>>);

    impl Hold {
        /// The first receiver hears the export is held there, and it goes
        /// on when the second's sender says so.
        fn set(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            let ((there, heard), (go, waits)) = (mpsc::channel(), mpsc::channel());
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((there, waits));
            (heard, go)
        }

        /// Held here, if set: whether it was.
        fn wait(&self) -> bool {
            let held = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
            let Some((there, go)) = held else { return false };
            let _ = there.send(());
            let _ = go.recv_timeout(std::time::Duration::from_secs(75));
            true
        }
    }

    static PROGRESS: Hold = Hold(Mutex::new(None));
    static SEALED: Hold = Hold(Mutex::new(None));
    static ENCODED: Hold = Hold(Mutex::new(None));
    static PUBLISHED: Hold = Hold(Mutex::new(None));
    static ROW_ENDED: Hold = Hold(Mutex::new(None));
    static WENT_ON: AtomicUsize = AtomicUsize::new(0);

    /// Holds the next export (a row's or one asked for) at its first word
    /// of progress.
    pub(crate) fn next() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        WENT_ON.store(0, Ordering::SeqCst);
        PROGRESS.set()
    }

    /// Pause the next export or trim after sync, before it tries a name.
    pub(crate) fn at_seal() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        SEALED.set()
    }

    /// Holds the next export (a row's or one asked for) once its video is
    /// encoded, before anything else.
    pub(crate) fn at_encoded() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        ENCODED.set()
    }

    /// Holds the next row's export once its video is published under its
    /// name, before its row ends.
    pub(crate) fn at_published() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        PUBLISHED.set()
    }

    /// Holds the next row's export right after its row has ended.
    pub(crate) fn at_row_ended() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        ROW_ENDED.set()
    }

    /// The words of progress the export held gave after it went on.
    pub(crate) fn went_on() -> usize {
        WENT_ON.load(Ordering::SeqCst)
    }

    pub(super) fn here() {
        if !PROGRESS.wait() {
            WENT_ON.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(super) fn sealed() {
        SEALED.wait();
    }

    pub(super) fn encoded() {
        ENCODED.wait();
    }

    pub(super) fn published() {
        PUBLISHED.wait();
    }

    pub(super) fn row_ended() {
        ROW_ENDED.wait();
    }
}

/// The export's choices, as the panel offers them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Choices {
    pub format: usize,
    pub size: usize,
    pub fps: usize,
    pub quality: usize,
}

const FORMATS: [&str; 2] = ["MP4 Video", "Animated GIF"];
const SIZES: [(&str, f32); 4] = [("Full Size", 1.0), ("Three Quarters", 0.75), ("Half Size", 0.5), ("Quarter Size", 0.25)];
const RATES: [(&str, u32); 6] = [("As Recorded", 0), ("60 a Second", 60), ("30 a Second", 30), ("24 a Second", 24), ("15 a Second", 15), ("10 a Second", 10)];
const QUALITIES: [(&str, olo_video::Quality); 3] = [("High", olo_video::Quality::High), ("Medium", olo_video::Quality::Medium), ("Low", olo_video::Quality::Low)];

impl Default for Choices {
    fn default() -> Choices {
        Choices { format: 0, size: 0, fps: 0, quality: 0 }
    }
}

impl Doc {
    /// Edit Video…: the editor under the video (it must be one Olo can
    /// make again: an MP4 of H.264, HEVC or AV1).
    pub(crate) fn start_video_edit(&mut self, cx: &mut Cx<Self>) {
        let Content::Other(prev) = &self.content else { return };
        if self.video_edit.is_some() || self.opening_video || self.trimming.is_some() || prev.read(cx).trimming().is_some() || !prev.read(cx).is_video() {
            return;
        }
        // (Read on a worker: a video on a slow disk holds up no frame.)
        self.opening_video = true;
        cx.invalidate();
        let (load, path) = (self.load_id, self.path.clone());
        cx.work(move || open_to_edit(&path), move |opened| DocMsg::VideoOpened(load, opened));
    }

    /// The video read for its editor (`open_to_edit`): the editor under
    /// it, or why it can't be edited.
    pub(crate) fn video_opened(&mut self, load: u64, opened: Result<Opened, String>, cx: &mut Cx<Self>) {
        if load != self.load_id {
            return;
        }
        self.opening_video = false;
        cx.invalidate();
        let Content::Other(prev) = &self.content else { return };
        if self.video_edit.is_some() || !prev.read(cx).is_video() {
            return;
        }
        let opened = match opened {
            Ok(opened) => opened,
            Err(e) => return self.error(format!("Olo can’t edit this video.\n\n{e}"), cx),
        };
        if Some(opened.source) != self.shown_file(cx) {
            return self.error(olo_kit::tr!("“{}” changed outside this window.", crate::file_name(&self.path)), cx);
        }
        let duration = prev.read(cx).duration().unwrap_or(0.0);
        // (Its pictures and waveform are made as it's first drawn, for the
        // window's scale: `video_edit_area`.)
        // (While it plays, what's cut is skipped: the video tells the
        // window of each picture, `PreviewEvent::Played`, `skip_cuts`.)
        self.video_edit = Some(VideoEdit::new(self.next_video_edit, self.path.clone(), duration, opened));
        self.next_video_edit += 1;
        prev.update(cx, |p, cx| p.set_trimming(false, cx));
        // The window taller by the editor (within its screen), the video
        // as big as it was.
        let now = cx.viewport_size();
        let room = crate::screen().map_or(f32::MAX, |(_, h)| h - 40.0);
        let h = (f32::from(now.height) + TIMELINE_H + BAR_H).min(room);
        let w = f32::from(now.width).max(640.0);
        cx.resize_window(size(px(w), px(h)));
    }

    /// Playing into what's cut: on from where it's kept again (or stopped
    /// at the end of what's kept).
    pub(crate) fn skip_cuts(&mut self, cx: &mut Cx<Self>) {
        let Some(e) = &self.video_edit else { return };
        let Content::Other(prev) = &self.content else { return };
        cx.invalidate();
        if !prev.read(cx).playing_video() || e.drag.is_some() {
            return;
        }
        let Some(now) = prev.read(cx).position() else { return };
        let start = e.now.trim.0;
        match e.now.kept_from(now) {
            Some(t) if t - now > 0.02 => prev.update(cx, |p, cx| p.seek_to(t, cx)),
            Some(_) => {}
            // (Paused, not stopped: stopping lets the video go.)
            None => prev.update(cx, |p, cx| {
                if p.playing_video() {
                    p.toggle_playback(cx);
                }
                p.seek_to(start, cx);
            }),
        }
    }

    /// What the editor's workers made.
    pub(crate) fn video_edit_message(&mut self, m: DocMsg, cx: &mut Cx<Self>) {
        let Some(e) = self.video_edit.as_mut() else { return };
        match m {
            // (One made for another scale is let go.)
            DocMsg::EditPicture(id, k, scale, img) if id == e.id && scale == e.pictures_scale => {
                if let Some(slot) = e.pictures.get_mut(k) {
                    *slot = Some(img);
                }
            }
            DocMsg::EditPeaks(id, p) if id == e.id => e.peaks = Some(p.unwrap_or_default()),
            DocMsg::ExportProgress(id, p) if id == e.id => {
                if let Some(x) = e.exporting.as_mut() {
                    x.progress = p;
                }
            }
            DocMsg::Exported(id, r, edits) if id == e.id => {
                e.exporting = None;
                e.note = Some(match r {
                    Ok(path) => {
                        e.exported = Some(edits);
                        format!("Exported “{}”.", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                    }
                    Err(err) if err == "cancelled" => olo_kit::words::tr("Export cancelled.").into(),
                    Err(err) => olo_kit::tr!("The export failed: {}", err),
                });
                self.settled(cx);
            }
            _ => return,
        }
        cx.invalidate();
    }

    /// The editor's commands (its bar's, its menu's).
    pub(crate) fn video_edit_command(&mut self, command: &str, cx: &mut Cx<Self>) {
        let Content::Other(prev) = &self.content else { return };
        let now = prev.read(cx).position().unwrap_or(0.0);
        if command == "edit-video" {
            return self.start_video_edit(cx);
        }
        if command == "edit-done" {
            return self.leave_video_edit(After::Nothing, cx);
        }
        let Content::Other(prev) = &self.content else { return };
        let Some(e) = self.video_edit.as_mut() else { return };
        match command {
            "edit-undo" => e.undo(),
            "edit-redo" => e.redo(),
            "edit-cut" => {
                if let Some((a, b)) = e.selection.take().filter(|(a, b)| b - a >= SHORTEST) {
                    e.step("Cut");
                    e.now.cut((a, b));
                } else if let Some(k) = e.mark.take() {
                    e.step("Delete Mark");
                    e.now.marks.remove(k);
                }
            }
            "edit-add-mark" => {
                e.step("Add Mark");
                let title = next_mark_title(&e.now.marks);
                let at = e.now.marks.iter().position(|(t, _)| *t > now).unwrap_or(e.now.marks.len());
                e.now.marks.insert(at, (now, title));
                e.mark = Some(at);
            }
            "edit-delete-mark" => {
                if let Some(k) = e.mark.take().filter(|&k| k < e.now.marks.len()) {
                    e.step("Delete Mark");
                    e.now.marks.remove(k);
                }
            }
            "edit-crop" => match e.cropping.take() {
                // Done choosing: the frame is the crop.
                Some(frame) => {
                    if let Some(op) = frame.op()
                        && let olo_preview::edit::Op::Crop { x, y, w, h } = op
                        && w >= 16
                        && h >= 16
                    {
                        e.step("Crop");
                        e.now.crop = Some([x, y, w, h]);
                    }
                }
                None => {
                    let mut frame = CropFrame::default();
                    frame.sel = e.now.crop.map(|[x, y, w, h]| [x as f32, y as f32, (x + w) as f32, (y + h) as f32]);
                    e.cropping = Some(frame);
                    // (Paused, so the frame is chosen on a still picture.)
                    prev.update(cx, |p, cx| {
                        if p.playing_video() {
                            p.toggle_playback(cx);
                        }
                    });
                }
            },
            "edit-crop-reset" => {
                if e.now.crop.is_some() {
                    e.step("Crop");
                    e.now.crop = None;
                }
                e.cropping = None;
            }
            "edit-mute" => {
                e.step(if e.now.mute { "Unmute" } else { "Mute" });
                e.now.mute = !e.now.mute;
            }
            "edit-export" => {
                if e.exporting.is_none() {
                    let (doc, id) = (cx.view_ref(), e.id);
                    olo_kit::open_window_here(cx, WindowOptions::new("Export Video", 340.0, 200.0).dialog(), move |_| ExportPanel { doc, id, choices: Choices::default() });
                }
            }
            "edit-export-cancel" => {
                if let Some(x) = &e.exporting {
                    x.cancel.store(true, Ordering::Relaxed);
                }
            }
            "edit-show" => {
                if let Some((path, identity)) = e.note.as_ref().and_then(|_| exported_copy(&e.path)) {
                    // (On a worker: a folder on a slow disk, or a Tracker
                    // slow to answer, never stops the window.)
                    std::thread::spawn(move || show_export(path, identity));
                }
            }
            _ => return,
        }
        cx.invalidate();
    }

    /// The export asked for, on a worker.
    fn export_video(&mut self, id: u64, choices: Choices, cx: &mut Cx<Self>) {
        let Some(e) = self.video_edit.as_mut().filter(|e| e.id == id) else { return };
        if e.exporting.is_some() {
            return;
        }
        let opts = e.options(choices);
        let cancel = Arc::new(AtomicBool::new(false));
        e.exporting = Some(Exporting { progress: 0.0, cancel: cancel.clone() });
        e.note = None;
        let (src, source, edit, edits, to) = (e.path.clone(), e.source, e.edit(), e.now.clone(), cx.messenger());
        std::thread::spawn(move || {
            let last = std::cell::Cell::new(-1i32);
            let progress = |p: f32| {
                #[cfg(test)]
                export_hold::here();
                let pc = (p * 100.0) as i32;
                if pc != last.get() {
                    last.set(pc);
                    to.send(DocMsg::ExportProgress(id, p));
                }
            };
            let r = export_new(&src, source, &edit, &opts, &cancel, &progress);
            if let Ok((made, identity)) = &r {
                remember_export(&src, made, Some(*identity));
            }
            to.send(DocMsg::Exported(id, r.map(|(made, _)| made), edits));
        });
        // (An agreement to end the session given since is withdrawn now,
        // the window drawn or not.)
        self.check_watch(cx);
        cx.invalidate();
    }

    /// A Save All row: the video exported with the usual choices
    /// (`Choices::default`: MP4, as recorded, full size, high quality) to
    /// the name its row shows, on a worker, its progress the row's. Left
    /// when there is nothing to export or an export is under way already.
    pub(crate) fn export_row(&mut self, turn: olo_kit::save_all::Turn, report: Report, plan: Plan, cx: &mut Cx<Self>) {
        let Some(e) = self.video_edit.as_mut().filter(|e| e.exporting.is_none() && e.unsaved()) else { return report.left() };
        let opts = e.options(Choices::default());
        let cancel = Arc::new(AtomicBool::new(false));
        e.exporting = Some(Exporting { progress: 0.0, cancel: cancel.clone() });
        e.note = None;
        let (id, src, source, edit, edits, to) = (e.id, e.path.clone(), e.source, e.edit(), e.now.clone(), cx.messenger());
        let (stop, words) = (report.stop_check(), report.words());
        // (Stop stops the export at once, not at its next word of progress.)
        stop.also_cancels(cancel.clone());
        let (dst, promised, kind) = (plan.to.clone(), plan.promised.clone(), plan.kind);
        // (The row's report goes with the export, whose worker ends the
        // row: a video it published is told to the question even once this
        // window has closed or shows another file.)
        self.act = Some(ActHere::Exporting(id));
        std::thread::spawn(move || {
            let last = std::cell::Cell::new(-1i32);
            let progress = |p: f32| {
                #[cfg(test)]
                export_hold::here();
                let pc = (p * 100.0) as i32;
                if pc != last.get() {
                    last.set(pc);
                    report.progress(p);
                    to.send(DocMsg::ExportProgress(id, p));
                }
            };
            let end = export_row(&src, source, &dst, &promised, &edit, &opts, &stop, &cancel, &progress, &words);
            if let RowEnd::Saved(made, identity) = &end {
                #[cfg(test)]
                export_hold::published();
                remember_export(&src, made, *identity);
            }
            // (Its window first: whatever the question's end brings it, a
            // count for the next Quit, comes after this in its queue.)
            to.send(DocMsg::RowExported(id, end.clone(), edits));
            end_row(turn, report, kind, end);
            #[cfg(test)]
            export_hold::row_ended();
        });
        // (As `export_video`.)
        self.check_watch(cx);
        cx.invalidate();
    }

    /// What a Save All row's export came to, for its editor. (Its worker
    /// ends the row, even if the editor has gone since: Done, Stop
    /// Editing.)
    pub(crate) fn row_exported(&mut self, id: u64, end: RowEnd, edits: Edits, cx: &mut Cx<Self>) {
        if let Some(e) = self.video_edit.as_mut().filter(|e| e.id == id) {
            e.exporting = None;
            if let RowEnd::Saved(made, _) = &end {
                // (Exported: nothing to lose on Done, or on quitting.)
                e.exported = Some(edits);
                e.note = Some(format!("Exported “{}”.", made.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
            }
        }
        if matches!(self.act, Some(ActHere::Exporting(export)) if export == id) {
            self.act = None;
        }
        self.settled(cx);
        cx.invalidate();
    }

    /// Save All's question about this one window, a video with edits not
    /// exported: the editor's own, its window brought forward.
    pub(crate) fn ask_video_for_act(&mut self, turn: Turn, cx: &mut Cx<Self>) {
        let Some(e) = &mut self.video_edit else { return self.act_one(turn, OneWord::Ended) };
        let (doc, id, asked) = (cx.view_ref(), e.id, e.now.clone());
        e.question = olo_kit::widgets::open_alert(
            cx,
            "Viewer",
            "warning",
            "Stop editing without exporting? Your edits to this video haven’t been exported; the video itself is as it was.",
            &["Keep Editing", "Stop Editing"],
            move |choice, cx| {
                let (stop, asked) = (*choice == Some(1), asked.clone());
                doc.update(cx, move |d, cx| {
                    // (The editor gone since: the act counts again.)
                    let Some(e) = d.video_edit.as_mut().filter(|e| e.id == id) else { return d.act_one(turn, OneWord::Changed) };
                    e.question = None;
                    let word = match stop {
                        true if e.now == asked && e.exporting.is_none() => OneWord::DontSave,
                        true => OneWord::Changed,
                        false => OneWord::Ended,
                    };
                    d.act_one(turn, word);
                    cx.invalidate();
                });
            },
        );
        if self.video_edit.as_ref().is_some_and(|e| e.question.is_none()) {
            self.act_one(turn, OneWord::Ended);
        }
    }

    pub(crate) fn leave_video_edit(&mut self, after: After, cx: &mut Cx<Self>) {
        let Some(e) = &mut self.video_edit else { return };
        if let Some(question) = e.question
            && question.with(cx, |cx| cx.activate_window()).is_some()
        {
            return;
        }
        if e.unsaved() {
            let (doc, id) = (cx.view_ref(), e.id);
            e.question = olo_kit::widgets::open_alert(
                cx,
                "Viewer",
                "warning",
                "Stop editing without exporting? Your edits to this video haven’t been exported; the video itself is as it was.",
                &["Keep Editing", "Stop Editing"],
                move |choice, cx| {
                    let (stop, after) = (*choice == Some(1), after.clone());
                    doc.update(cx, move |d, cx| {
                        let Some(e) = d.video_edit.as_mut().filter(|e| e.id == id) else { return };
                        e.question = None;
                        if stop {
                            d.retire_video_editor(cx);
                            d.finish(after, cx);
                        }
                    });
                },
            );
            return;
        }
        self.retire_video_editor(cx);
        self.finish(after, cx);
    }

    pub(crate) fn retire_video_editor(&mut self, cx: &mut Cx<Self>) {
        if let Some(e) = self.video_edit.take() {
            e.work.store(true, Ordering::Relaxed);
            if let Some(x) = &e.exporting {
                x.cancel.store(true, Ordering::Relaxed);
            }
            // (Its export is stopped: the act stops waiting for it, and
            // counts the window, now showing something else, again.)
            self.act_export_done(e.id(), true);
            if let Some(question) = e.question {
                question.close(cx);
            }
            cx.invalidate();
        }
    }

    /// The editor under the video: the timeline and its bar.
    pub(crate) fn video_edit_area(&mut self, cx: &mut Cx<Self>) -> Option<(Element, Element, Option<Element>)> {
        let scale = cx.scale_factor();
        let to = cx.messenger();
        let e = self.video_edit.as_mut()?;
        if e.pictures_scale != scale {
            e.start_work(scale, to);
        }
        let Content::Other(prev) = &self.content else { return None };
        let position = prev.read(cx).position().unwrap_or(0.0);
        let placed = prev.read(cx).video_picture();
        let timeline = self.timeline(position, cx);
        let bar = self.edit_bar(cx);
        let crop = self.video_crop_overlay(placed, cx);
        Some((timeline, bar, crop))
    }

    fn timeline(&mut self, position: f64, cx: &mut Cx<Self>) -> Element {
        let e = self.video_edit.as_mut().expect("editing");
        let (duration, edits, selection, mark) = (e.duration, e.now.clone(), e.selection, e.mark);
        let pictures = e.pictures.clone();
        let peaks = e.peaks.clone();
        let strip_cell = e.strip.clone();
        let paint = canvas(move |g, b| {
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            style::hline(g, b.left(), b.right(), b.top(), style::tint(p.panel_background, 1.2));
            let left = b.left() + px(m::WINDOW_INSET);
            let right = b.right() - px(m::WINDOW_INSET);
            let marks_top = b.top() + px(m::TIGHT);
            let pics = style::snap(g, Bounds::from_corners(point(left, marks_top + px(MARKS_H + m::TIGHT)), point(right, marks_top + px(MARKS_H + m::TIGHT + PICTURES_H))));
            let wave = style::snap(g, Bounds::from_corners(point(left, pics.bottom() + px(m::TIGHT)), point(right, pics.bottom() + px(m::TIGHT + WAVE_H))));
            let strip = Bounds::from_corners(pics.origin, wave.bottom_right());
            strip_cell.set(strip);
            let x_of = |t: f64| VideoEdit::x_of(strip, duration, t);
            // The pictures: each tile the one made nearest its middle,
            // one of its pixels a device pixel.
            g.paint_quad(olo_kit::fill(pics, olo_kit::black()));
            let inner = style::inset(g, pics, 2.0);
            g.with_content_mask(Some(olo_kit::ContentMask { bounds: inner }), |g| {
                let tile = pictures.iter().flatten().next().map(|i| i.size(0));
                if let Some(tile) = tile {
                    let s = g.scale_factor();
                    let tw = px(tile.width.0 as f32 / s);
                    let mut x = inner.left();
                    while x < inner.right() {
                        let mid = (f32::from(x + tw / 2.0 - inner.left()) / f32::from(inner.size.width).max(1.0)).clamp(0.0, 0.999);
                        let k = (mid * PICTURES as f32) as usize;
                        let near = (0..PICTURES).map(|d| [k.saturating_sub(d), (k + d).min(PICTURES - 1)]).flat_map(|[a, b]| [a, b]).find_map(|i| pictures[i].clone());
                        if let Some(img) = near {
                            let at = Bounds::new(point(x, inner.top()), size(tw, px(tile.height.0 as f32 / s)));
                            let _ = g.paint_image(at, olo_kit::Corners::default(), img, 0, false);
                        }
                        x += tw;
                    }
                }
            });
            style::sunken(g, pics, &p, false);
            // The waveform: a bar a device pixel or two wide, from the
            // middle up and down.
            g.paint_quad(olo_kit::fill(wave, style::c(p.document_background)));
            style::sunken(g, wave, &p, false);
            if let Some(peaks) = peaks.as_ref().filter(|p| !p.is_empty()) {
                let s = g.scale_factor();
                let col = px(2.0 / s);
                let mid = wave.center().y;
                let half = f32::from(wave.size.height) / 2.0 - 2.0;
                // (Muted: what won't be heard, greyed.)
                let ink = if edits.mute { style::disabled_text(&p) } else { style::c(p.keyboard_navigation).opacity(0.85) };
                let mut x = wave.left() + px(2.0);
                while x < wave.right() - px(2.0) {
                    let f = f32::from(x - wave.left()) / f32::from(wave.size.width).max(1.0);
                    let v = peaks[((f * peaks.len() as f32) as usize).min(peaks.len() - 1)];
                    let h = (v.sqrt() * half).max(0.5 / s);
                    g.paint_quad(olo_kit::fill(Bounds::from_corners(point(x, mid - px(h)), point(x + col / 2.0, mid + px(h))), ink));
                    x += col;
                }
            }
            agent::record(g, agent::Node::label(if peaks.as_ref().is_some_and(|p| !p.is_empty()) { "Sound" } else { "No sound" }, wave));
            // What's not kept: dimmed, before the trim, after it and in
            // the cuts.
            let scrim = style::c(p.scrim);
            let gone = |g: &mut Painter, a: f64, b: f64| {
                let r = Bounds::from_corners(point(x_of(a), strip.top()), point(x_of(b), strip.bottom()));
                if r.size.width > px(0.0) {
                    g.paint_quad(olo_kit::fill(r, scrim));
                }
            };
            gone(g, 0.0, edits.trim.0);
            gone(g, edits.trim.1, duration);
            for &(a, b) in &edits.cuts {
                gone(g, a, b);
                let r = Bounds::from_corners(point(x_of(a), strip.top()), point(x_of(b), strip.bottom()));
                agent::record(g, agent::Node::label(olo_kit::tr!("Cut {} to {}", olo_preview::media::format_duration(a), olo_preview::media::format_duration(b)), r));
            }
            // The stretch dragged out.
            if let Some((a, b)) = selection {
                let r = Bounds::from_corners(point(x_of(a), strip.top()), point(x_of(b), strip.bottom()));
                g.paint_quad(olo_kit::fill(r, style::c(p.list_selected_background).opacity(0.45)));
                g.paint_quad(olo_kit::outline(r, style::c(p.selection_edge()), olo_kit::BorderStyle::Solid).border_widths(px(1.0)));
                agent::record(g, agent::Node::label(olo_kit::tr!("Selected {} to {}", olo_preview::media::format_duration(a), olo_preview::media::format_duration(b)), r));
            }
            // The trim's handles.
            for (t, name) in [(edits.trim.0, "Trim Start"), (edits.trim.1, "Trim End")] {
                let h = style::snap_centred(g, point(x_of(t), strip.center().y), 6.0, f32::from(strip.size.height));
                g.paint_quad(olo_kit::fill(h, style::c(p.frame_focused[0])));
                g.paint_quad(olo_kit::fill(h.dilate(px(-1.0)), style::c(p.tab_focused)));
                agent::record(
                    g,
                    agent::Node {
                        role: "Slider",
                        name: Some(name.into()),
                        value: Some(olo_preview::media::format_duration(t).into()),
                        bounds: h,
                        enabled: true,
                        clickable: true,
                        ..Default::default()
                    },
                );
            }
            // The marks: a flag each, its title beside it.
            let font = style::ui_font(FontWeight::NORMAL);
            for (k, (t, title)) in edits.marks.iter().enumerate() {
                let x = x_of(*t);
                let chosen = mark == Some(k);
                let ink = if chosen { style::c(p.keyboard_navigation) } else { style::c(p.panel_text) };
                // (Clear of the strip, its handles over it.)
                let pole = style::snap_centred(g, point(x, marks_top + px(MARKS_H / 2.0)), 1.0, MARKS_H - 6.0);
                g.paint_quad(olo_kit::fill(pole, ink));
                let flag = Bounds::new(point(pole.right(), pole.top()), size(px(6.0), px(5.0)));
                g.paint_quad(olo_kit::fill(style::snap(g, flag), ink));
                // Its title beside it, or before it where it would
                // pass the timeline's end.
                let colour = if chosen { ink } else { style::disabled_text(&p) };
                let wide = style::text_width(title.clone(), style::DETAIL_SIZE, font.clone());
                let at = if x + px(9.0) + wide <= strip.right() {
                    style::label(g, x + px(9.0), marks_top + px(MARKS_H / 2.0), Align::Left, title.clone(), style::DETAIL_SIZE, font.clone(), colour)
                } else {
                    style::label(g, x - px(m::TIGHT), marks_top + px(MARKS_H / 2.0), Align::Right, title.clone(), style::DETAIL_SIZE, font.clone(), colour)
                };
                agent::record(
                    g,
                    agent::Node {
                        role: "Button",
                        name: Some(format!("Mark: {title}").into()),
                        value: Some(olo_preview::media::format_duration(*t).into()),
                        bounds: at.union(&pole),
                        enabled: true,
                        clickable: true,
                        selected: Some(chosen),
                        ..Default::default()
                    },
                );
            }
            // The playhead.
            let x = x_of(position);
            let line = style::snap_centred(g, point(x, strip.center().y), 2.0, f32::from(strip.size.height) + 6.0);
            g.paint_quad(olo_kit::fill(line, style::c(p.failure)));
            agent::record(
                g,
                // (Round the trim's handles too: they're in it.)
                agent::Node {
                    role: "Slider",
                    name: Some("Timeline".into()),
                    value: Some(olo_preview::media::format_duration(position).into()),
                    bounds: Bounds::from_corners(strip.origin - point(px(5.0), px(0.0)), strip.bottom_right() + point(px(5.0), px(0.0))),
                    enabled: true,
                    clickable: true,
                    ..Default::default()
                },
            );
        })
        .size_full();
        div()
            .id("video-timeline")
            .h(px(TIMELINE_H))
            .w_full()
            .flex_none()
            .child(paint)
            .on_mouse_down(MouseButton::Left, cx.listener(|d: &mut Doc, ev: &MouseDownEvent, cx| d.timeline_press(ev, cx)))
            .moves_matter_while_pressed()
            .on_mouse_move(cx.listener(|d: &mut Doc, ev: &MouseMoveEvent, cx| d.timeline_drag(ev, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|d: &mut Doc, _: &MouseUpEvent, cx| d.timeline_release(cx)))
            .into_any_element()
    }

    fn timeline_press(&mut self, ev: &MouseDownEvent, cx: &mut Cx<Self>) {
        let Content::Other(prev) = &self.content else { return };
        let Some(e) = self.video_edit.as_mut() else { return };
        let strip = e.strip.get();
        let marks_row = Bounds::from_corners(point(strip.left() - px(60.0), strip.top() - px(MARKS_H + m::TIGHT)), point(strip.right() + px(60.0), strip.top() - px(m::TIGHT / 2.0)));
        let x_of = |t: f64| VideoEdit::x_of(strip, e.duration, t);
        // A mark's flag: chosen.
        if marks_row.contains(&ev.position) {
            let near = e
                .now
                .marks
                .iter()
                .enumerate()
                .filter(|(_, (t, _))| (ev.position.x - x_of(*t)).abs() <= px(48.0))
                .min_by(|a, b| (ev.position.x - x_of(a.1.0)).abs().partial_cmp(&(ev.position.x - x_of(b.1.0)).abs()).unwrap_or(std::cmp::Ordering::Equal));
            if let Some((k, (t, _))) = near {
                let t = *t;
                e.mark = Some(k);
                e.selection = None;
                prev.update(cx, |p, cx| p.seek_to(t, cx));
            }
            cx.invalidate();
            return;
        }
        let tall = Bounds::from_corners(strip.origin - point(px(NEAR), px(4.0)), strip.bottom_right() + point(px(NEAR), px(4.0)));
        if !tall.contains(&ev.position) {
            return;
        }
        let (a, b) = (x_of(e.now.trim.0), x_of(e.now.trim.1));
        e.mark = None;
        e.drag = Some(if (ev.position.x - b).abs() <= px(NEAR) {
            e.step("Trim");
            Drag::TrimEnd
        } else if (ev.position.x - a).abs() <= px(NEAR) {
            e.step("Trim");
            Drag::TrimStart
        } else {
            Drag::Select(e.time_at(ev.position.x))
        });
        e.selection = None;
        let t = e.time_at(ev.position.x);
        prev.update(cx, |p, cx| p.seek_to(t, cx));
        cx.invalidate();
    }

    fn timeline_drag(&mut self, ev: &MouseMoveEvent, cx: &mut Cx<Self>) {
        let Content::Other(prev) = &self.content else { return };
        let Some(e) = self.video_edit.as_mut() else { return };
        let Some(drag) = e.drag else { return };
        if ev.pressed_button != Some(MouseButton::Left) {
            e.drag = None;
            return;
        }
        let t = e.time_at(ev.position.x);
        let shown = match drag {
            Drag::TrimStart => {
                e.now.trim.0 = t.min(e.now.trim.1 - SHORTEST).max(0.0);
                e.now.trim.0
            }
            Drag::TrimEnd => {
                e.now.trim.1 = t.max(e.now.trim.0 + SHORTEST).min(e.duration);
                e.now.trim.1
            }
            Drag::Select(from) => {
                e.selection = Some((from.min(t), from.max(t))).filter(|(a, b)| b - a > 0.0);
                t
            }
        };
        prev.update(cx, |p, cx| p.seek_to(shown, cx));
        cx.invalidate();
    }

    fn timeline_release(&mut self, cx: &mut Cx<Self>) {
        let Some(e) = self.video_edit.as_mut() else { return };
        if let Some(Drag::Select(_)) = e.drag {
            // (A click, not a drag: only where to play from.)
            if e.selection.is_some_and(|(a, b)| b - a < SHORTEST / 2.0) {
                e.selection = None;
            }
        }
        e.drag = None;
        cx.invalidate();
    }

    fn edit_bar(&mut self, cx: &mut Cx<Self>) -> Element {
        let e = self.video_edit.as_ref().expect("editing");
        let cmd = |c: &'static str| cx.listener(move |d: &mut Doc, _: &ClickEvent, cx| d.video_edit_command(c, cx));
        let busy = e.exporting.is_some();
        let kept: f64 = e.now.keep().iter().map(|(a, b)| b - a).sum();
        let status: String = match (&e.exporting, &e.note) {
            (Some(x), _) => format!("Exporting… {}%", (x.progress * 100.0).round()),
            (None, Some(n)) => n.clone(),
            (None, None) => olo_kit::tr!("{} kept of {}", olo_preview::media::format_duration(kept), olo_preview::media::format_duration(e.duration)),
        };
        // (No Show in Tracker when Tracker can be sent nothing of the copy.)
        let shown_export = e.note.as_ref().is_some_and(|n| n.starts_with("Exported")) && !busy && last_export(&e.path).is_some_and(|made| olo_kit::tracker::can_show(&[made]));
        let mute = e.now.mute;
        // (A bar along the window's foot: its ground painted, so it sets
        // its own insets, as a tool bar's.)
        let ground = canvas(|g, b| style::fill_rect(g, b, style::c(theme::palette().panel_background))).absolute().inset_0();
        let mut row = div()
            .relative()
            .h(px(BAR_H))
            .w_full()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(m::TIGHT))
            .px(px(m::WINDOW_INSET))
            .child(ground)
            .child(Button::new("Cut").small().enabled(!busy && (e.selection.is_some_and(|(a, b)| b - a >= SHORTEST) || e.mark.is_some())).on_click(cmd("edit-cut")))
            .child(Button::new("Add Mark").small().enabled(!busy).on_click(cmd("edit-add-mark")))
            .child(Button::new("Crop").small().pushed(e.cropping.is_some()).enabled(!busy).on_click(cmd("edit-crop")))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(CheckBox::new("Mute", mute).height(SMALL_BUTTON_HEIGHT).enabled(!busy).on_toggle(cx.listener(|d: &mut Doc, _: &bool, cx| d.video_edit_command("edit-mute", cx)))),
            )
            // (A name with a line break in it, on one line.)
            .child(div().flex_1().min_w_0().overflow_hidden().child(StringView::new(style::one_line(&status).into_owned()).dim(!busy && e.note.is_none())));
        if shown_export {
            row = row.child(Button::new("Show in Tracker").small().on_click(cmd("edit-show")));
        }
        row = if busy {
            row.child(Button::new("Cancel").small().on_click(cmd("edit-export-cancel")))
        } else {
            row.child(Button::new("Export…").small().enabled(!e.now.keep().is_empty()).on_click(cmd("edit-export")))
        };
        row.child(Button::new("Done").small().default(true).on_click(cmd("edit-done"))).into_any_element()
    }

    /// While cropping: the frame over the video's picture; else, a crop
    /// chosen shown (what goes dimmed).
    fn video_crop_overlay(&mut self, placed: Option<(Bounds<Pixels>, Bounds<Pixels>, (u32, u32))>, cx: &mut Cx<Self>) -> Option<Element> {
        let e = self.video_edit.as_ref()?;
        let (shown, view, full) = placed?;
        match e.cropping.clone() {
            Some(frame) => {
                let paint = canvas(move |g, b| {
                    frame.note_cursors(g, b, shown, full);
                    frame.paint(g, view, shown, full);
                })
                .absolute()
                .inset_0();
                Some(
                    div()
                        .id("video-crop")
                        .absolute()
                        .inset_0()
                        .child(paint)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |d: &mut Doc, ev: &MouseDownEvent, cx| {
                                if let Some(e) = d.video_edit.as_mut()
                                    && let Some(f) = e.cropping.as_mut()
                                {
                                    f.press(ev.position, shown, full);
                                    e.crop_press = Some(false);
                                    cx.invalidate();
                                }
                            }),
                        )
                        // (A drag's alone: the pointer's shapes are the
                        // drawing's cursor areas.)
                        .moves_matter_while_pressed()
                        .on_mouse_move(cx.listener(move |d: &mut Doc, ev: &MouseMoveEvent, cx| {
                            let Some(e) = d.video_edit.as_mut() else { return };
                            let Some(f) = e.cropping.as_mut() else { return };
                            if ev.pressed_button == Some(MouseButton::Left) && e.crop_press.is_some() {
                                e.crop_press = Some(true);
                                if f.drag_to(ev.position, shown, full) {
                                    cx.invalidate();
                                }
                            }
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|d: &mut Doc, _: &MouseUpEvent, cx| {
                                let Some(e) = d.video_edit.as_mut() else { return };
                                let moved = e.crop_press.take().unwrap_or(false);
                                if let Some(f) = e.cropping.as_mut() {
                                    f.release(moved);
                                }
                                cx.invalidate();
                            }),
                        )
                        .into_any_element(),
                )
            }
            None => {
                let [x, y, w, h] = e.now.crop?;
                let paint = canvas(move |g, _| {
                    let p = theme::palette();
                    let k = f32::from(shown.size.width) / (full.0 as f32).max(1.0);
                    let r = Bounds::new(point(shown.left() + px(x as f32 * k), shown.top() + px(y as f32 * k)), size(px(w as f32 * k), px(h as f32 * k)));
                    let scrim = style::c(p.scrim);
                    for b in [
                        Bounds::from_corners(shown.origin, point(shown.right(), r.top())),
                        Bounds::from_corners(point(shown.left(), r.bottom()), shown.bottom_right()),
                        Bounds::from_corners(point(shown.left(), r.top()), point(r.left(), r.bottom())),
                        Bounds::from_corners(point(r.right(), r.top()), point(shown.right(), r.bottom())),
                    ] {
                        if b.size.width > px(0.0) && b.size.height > px(0.0) {
                            g.paint_quad(olo_kit::fill(b.intersect(&view), scrim));
                        }
                    }
                    agent::record(g, agent::Node::label(olo_kit::tr!("Cropped to {} × {}", w, h), r));
                })
                .absolute()
                .inset_0();
                Some(paint.into_any_element())
            }
        }
    }
}

/// Where each video's last export went (this process), for Show in
/// Tracker.
static EXPORTS: std::sync::Mutex<Vec<(PathBuf, PathBuf, Option<Identity>)>> = std::sync::Mutex::new(Vec::new());

/// `dst`, the copy of `src` just exported, and which file it is.
fn remember_export(src: &Path, dst: &Path, identity: Option<Identity>) {
    let mut all = EXPORTS.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|(s, ..)| s != src);
    all.push((src.to_path_buf(), dst.to_path_buf(), identity));
}

/// The copy of `src` exported last, and which file it was.
fn exported_copy(src: &Path) -> Option<(PathBuf, Option<Identity>)> {
    EXPORTS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(s, ..)| s == src).map(|(_, d, identity)| (d.clone(), *identity))
}

/// The copy of `src` exported last: what its bar says it exported, and
/// what its Show in Tracker shows while it is still there.
pub(crate) fn last_export(src: &Path) -> Option<PathBuf> {
    exported_copy(src).map(|(copy, _)| copy)
}

/// Show in Tracker for an exported copy, `path`: the copy while it is
/// still the file exported (`identity`), as a Save All receipt shows its
/// files, else its folder; its folder too when Tracker can't be sent the
/// copy's name ([`olo_kit::tracker::to_show`]). Looks at the disk and
/// waits for Tracker: on a worker.
fn show_export(path: PathBuf, identity: Option<Identity>) {
    let folder = path.parent().map(Path::to_path_buf);
    let there = std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file() && identity == Some(Identity::of(&m)));
    let shown = olo_kit::tracker::to_show(folder.as_deref(), if there { vec![path] } else { Vec::new() });
    #[cfg(test)]
    crate::save_all::tests_seam::revealed(shown);
    #[cfg(not(test))]
    if !shown.is_empty()
        && let Err(error) = olo_kit::tracker::reveal(&shown)
    {
        tracing::warn!(%error, "Viewer couldn't show the exported video in Tracker");
    }
}

/// Export Video: the choices, then Export (it runs under the video, in the
/// editor's bar).
struct ExportPanel {
    doc: ViewRef<Doc>,
    id: u64,
    choices: Choices,
}

impl ExportPanel {
    fn done(&mut self, export: bool, cx: &mut Cx<Self>) {
        if export {
            let (id, choices) = (self.id, self.choices);
            self.doc.update(cx, move |d, cx| d.export_video(id, choices, cx));
        }
        cx.close_window();
    }
}

impl View for ExportPanel {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let c = self.choices;
        let pick = |id: &'static str, label: &'static str, options: Vec<&'static str>, selected: usize, set: fn(&mut Choices, usize)| {
            MenuField::new(id, options.into_iter().map(Into::into).collect::<Vec<olo_kit::SharedString>>(), selected).label(label).divider(90.0).width(300.0).on_change(cx.listener(
                move |p: &mut ExportPanel, i: &usize, cx| {
                    set(&mut p.choices, *i);
                    cx.invalidate();
                },
            ))
        };
        let gif = c.format == 1;
        let bw = button_width("Export", false).max(button_width("Cancel", false));
        div()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::STACK))
            .on_key_down(cx.listener(|p: &mut ExportPanel, ev: &KeyDownEvent, cx| {
                if ev.keystroke.key == "escape" {
                    p.done(false, cx);
                    cx.stop_propagation();
                }
            }))
            .child(pick("format", "Format:", FORMATS.to_vec(), c.format, |c, i| c.format = i))
            .child(pick("size", "Size:", SIZES.iter().map(|s| s.0).collect(), c.size, |c, i| c.size = i))
            .child(pick("rate", "Frame rate:", RATES.iter().map(|r| if gif && r.1 == 0 { "15 a Second" } else { r.0 }).collect(), c.fps, |c, i| c.fps = i))
            .child(pick("quality", "Quality:", QUALITIES.iter().map(|q| q.0).collect(), c.quality, |c, i| c.quality = i).enabled(!gif))
            .child(
                div()
                    .pt(px(m::TIGHT))
                    .flex()
                    .justify_end()
                    .gap(px(m::SPACING))
                    .child(Button::new("Cancel").min_width(bw).on_click(cx.listener(|p: &mut ExportPanel, _, cx| p.done(false, cx))))
                    .child(Button::new("Export").default(true).min_width(bw).on_click(cx.listener(|p: &mut ExportPanel, _, cx| p.done(true, cx)))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp4_regression_sync_failure_names_the_copy_that_was_published() {
        use std::{ffi::OsStr, io, os::fd::BorrowedFd};
        struct NoSync<'a>(&'a AtomicBool, bool);
        impl entry::Calls for NoSync<'_> {
            fn rename(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr, how: entry::How) -> io::Result<()> {
                entry::System.rename(dir, from, to, how)
            }
            fn link(&self, dir: BorrowedFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
                entry::System.link(dir, from, to)
            }
            fn unlink(&self, dir: BorrowedFd, name: &OsStr) -> io::Result<()> {
                entry::System.unlink(dir, name)
            }
            fn fsync(&self, _: BorrowedFd) -> io::Result<()> {
                self.0.store(self.1, Ordering::Relaxed);
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        }
        let _lint = olo_kit::lint::Lint::new();
        for late_cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("Trip.mp4");
            let first = dir.path().join("Trip (trimmed).mp4");
            let second = dir.path().join("Trip (trimmed) (2).mp4");
            crate::key_tests::video_fixture(&src);
            std::fs::write(&first, b"earlier copy").unwrap();
            let cancel = AtomicBool::new(false);
            let names = [first.clone(), second.clone()].into_iter();
            let error =
                save_copy(&src, Identity::at(&src).unwrap(), names, 0o600, &cancel, &NoSync(&cancel, late_cancel), |held, out, _| olo_video::trim::trim_into(held, out, 0.0, 1.0, &cancel).map(|_| ()))
                    .unwrap_err();
            assert_eq!(std::fs::read(first).unwrap(), b"earlier copy");
            assert!(second.is_file());
            assert!(error.contains("Trip (trimmed) (2).mp4"), "{error}");
            assert!(error.contains(&io::Error::from_raw_os_error(libc::EIO).to_string()), "{error}");
        }
    }

    fn edits() -> Edits {
        Edits { trim: (1.0, 9.0), cuts: Vec::new(), crop: None, mute: false, marks: Vec::new() }
    }

    #[test]
    fn what_is_kept_is_the_trim_less_the_cuts() {
        let mut e = edits();
        e.cut((3.0, 4.0));
        e.cut((6.0, 7.5));
        // Touching and overlapping cuts join.
        e.cut((7.0, 8.0));
        assert_eq!(e.cuts, vec![(3.0, 4.0), (6.0, 8.0)]);
        assert_eq!(e.keep(), vec![(1.0, 3.0), (4.0, 6.0), (8.0, 9.0)]);
        // Playing goes on past each cut, and stops past the trim.
        assert_eq!(e.kept_from(0.2), Some(1.0));
        assert_eq!(e.kept_from(3.5), Some(4.0));
        assert_eq!(e.kept_from(5.0), Some(5.0));
        assert_eq!(e.kept_from(9.5), None);
    }

    #[test]
    fn names_its_copy_beside_it() {
        let scratch = crate::test_dir::new("edit-names-");
        let dir = scratch.path();
        let src = dir.join("Screen Recording.mp4");
        assert_eq!(edited_names(&src, "mp4").take(2).collect::<Vec<_>>(), [dir.join("Screen Recording (edited).mp4"), dir.join("Screen Recording (edited 2).mp4")]);
        assert_eq!(edited_names(&src, "gif").next(), Some(dir.join("Screen Recording (edited).gif")));
        assert_eq!(next_mark_title(&[(1.0, "Mark 1".into())]), "Mark 2");
    }

    /// An edited copy of a video whose name isn't UTF-8 keeps the name's
    /// own bytes. Before, they were read as UTF-8 and “Caf\xe9” became
    /// “Caf\u{fffd}”, another name.
    #[test]
    fn an_edited_name_keeps_its_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let src = Path::new(std::ffi::OsStr::from_bytes(b"/Films/Caf\xe9.mp4"));
        let names: Vec<PathBuf> = edited_names(src, "mp4").take(2).collect();
        assert_eq!(names, [Path::new(std::ffi::OsStr::from_bytes(b"/Films/Caf\xe9 (edited).mp4")), Path::new(std::ffi::OsStr::from_bytes(b"/Films/Caf\xe9 (edited 2).mp4"))]);
    }
}
