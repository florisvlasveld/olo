//! The previews as olo-kit views (the Viewer's and Quick Look's): what
//! [`load`](crate::load) decodes, on its worker, told to the view as it
//! comes. Pictures are drawn exactly (the kit's `ImageView`: resampled to their device size, a texel a
//! device pixel); text and code by the rows in view; documents as a page
//! ([`rich`]); sheets with their search and sorting ([`table`]); sound
//! and video with a transport; fonts with samples set in them.

mod rich;
pub mod slides;
mod table;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use olo_kit::{
    Bounds, Child, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Painter, ParentElement as _,
    PathBuilder, Pixels, Point, RenderImage, ScrollHandle, SharedString, Styled as _, TextRun, TimerId, View, WindowCx, agent, canvas, div, icons, point, px, size,
    style::{self, Align},
    theme,
    widgets::{Cell, Column, ColumnListView, ImageView, ListModel, ScrollView, TextField, TextFieldEvent, image_view, image_view::Rgba, text_field},
};
use olo_kit_base::{files, metrics as m};

use crate::{Bitmap, Body, Item, SLOW, Update, audio, input, load, media, video};

impl Rgba for Bitmap {
    fn size(&self) -> [usize; 2] {
        self.size
    }

    fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    fn gamut(&self) -> olo_kit::Gamut {
        if self.p3 { olo_kit::Gamut::DisplayP3 } else { olo_kit::Gamut::Srgb }
    }
}

/// A text row's height, and the room either side of the line numbers.
const TEXT_ROW: f32 = 16.0;
const GUTTER_PAD: f32 = 10.0;
/// An arrow key's step, a wheel's notch (`image_view`), and the line a
/// page keeps of what was in view where what's shown has no lines of
/// its own (a formatted document, a font's samples).
const ARROW: f32 = 40.0;
const LINE: f32 = 20.0;
/// Below a video: its title and facts, and the transport when it plays.
const VIDEO_INFO: f32 = 2.0 * m::LABEL_ROW + 2.0 * m::SPACING;
const TRANSPORT: f32 = 34.0;
/// Full screen, how long the transport shows after the pointer last moved.
const CONTROLS_FOR: std::time::Duration = std::time::Duration::from_millis(2500);

/// How a video's picture fills its place: at most its own size (a frame
/// pixel a device pixel, smaller to fit), as big as fits, or filling it
/// (what overflows cut off); its proportions kept every way. Full screen,
/// `Actual` is as big as fits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoZoom {
    #[default]
    Actual,
    Fit,
    Fill,
}
/// What's under a video's picture (its transport and what it is), for a
/// window's own controls to go over (the Viewer's trim bar).
pub const UNDER_VIDEO: f32 = VIDEO_INFO + TRANSPORT;
/// A sound's cover, a side at most.
const ART: f32 = 160.0;

/// Told to whoever shows the preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewEvent {
    /// What it shows arrived, or it failed: the window may want another
    /// size (see [`PreviewView::ideal_size`]).
    Shown,
    /// A picture changed scale, or a PDF’s first page arrived.
    Zoom,
    /// The text in its picture was read, or some of it became selected
    /// or none ([`PreviewView::has_picture_text`],
    /// [`PreviewView::has_text_selection`]): a menu saying so is drawn
    /// again.
    Text,
    /// What it shows changed gamut ([`PreviewView::gamut`]): a wide
    /// video's first picture came (or it stopped showing one).
    Gamut,
    /// What decodes its video became known, or changed
    /// ([`PreviewView::decoding`]): a menu saying it is drawn again.
    Decoding,
    /// Its video started playing, or stopped
    /// ([`PreviewView::playing_video`]).
    Playing,
    /// Its video is shown again: another picture of it, or it was moved
    /// to another moment ([`PreviewView::position`]). For what follows
    /// the video's time beside it (the Viewer's editor's playhead, which
    /// passes over what's cut).
    Played,
}

/// What the view is told: by its loader's worker, its timers and the
/// workers that make its pictures.
pub enum Msg {
    /// A reply from this load. An item can have several previews in turn.
    Loaded(u64, Update),
    LoadedText(u64, Arc<TextRows>, String),
    Matches(u64, String, Vec<(usize, usize, usize)>),
    Sharper(u64, u64, Option<load::FilePicture>),
    /// Loading that item has taken a while: say so.
    Slow(u64),
    /// A video's poster, as a picture to draw.
    Poster(u64, Option<Arc<RenderImage>>),
    /// The cover or poster made for a device size.
    Art((u32, u32), Option<Arc<RenderImage>>),
    /// The picture shown has been there a moment: read its text (the
    /// picture's number in its view).
    ReadText(u64),
    /// Its text, read: the picture's number, the lines, and the size of
    /// the picture they were read from.
    Text(u64, Vec<olo_kit::widgets::TextLine>, [f32; 2]),
    /// Nothing has been read for a while: the recogniser's models go
    /// (the reading counted so, if none came since).
    TextIdle(u64),
    /// A row was wider than the character count suggested.
    TextWidth(Arc<TextRows>, f32, f32),
    /// A page of a document whose every page shows, made to draw.
    /// (Its number, and the device pixels it was made for.)
    PageMade(u64, usize, (u32, u32), Option<Arc<RenderImage>>),
    /// The pages in view or their size changed (told by the painting):
    /// those are wanted, and the far ones let go.
    PagesInView(u64),
    /// The pages' size has been the same a moment (the window isn't
    /// being resized any more): those in view are made for it.
    PagesSettled(u64, (u32, u32)),
}

/// Call once as a program that shows previews starts, before it has
/// other threads (`olo_ocr::init`: the threads that read the text in
/// pictures, few, made where that's safe).
pub fn at_start() {
    olo_ocr::init();
}

/// How long a picture has been shown before its text is read (stepping
/// through pictures reads none of those passed), and how long after the
/// last reading the recogniser's models are let go.
const READ_TEXT_AFTER: Duration = Duration::from_millis(350);
const TEXT_IDLE: Duration = Duration::from_secs(10);

/// How many readings this process has asked for (the last one's idle
/// timer lets the models go).
static READINGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A picture's pixels as the recogniser takes them: red, green and blue
/// over white (text on a see-through ground is dark on white, as it's
/// shown on a page).
fn over_white(premultiplied: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(premultiplied.len() / 4 * 3);
    for p in premultiplied.as_chunks::<4>().0 {
        let under = 255 - p[3];
        out.extend_from_slice(&[p[0].saturating_add(under), p[1].saturating_add(under), p[2].saturating_add(under)]);
    }
    out
}

/// A preview of a file, as Quick Look and the Viewer show one.
pub struct PreviewView {
    pub item: Item,
    pub generation: u64,
    /// A replacement body for the same item supersedes the previous load.
    /// Its text can still be on screen and searchable until the new one arrives.
    load_id: u64,
    search_id: u64,
    body: Option<Body>,
    /// A PDF's first page is in the picture's view (`image`): it shows
    /// there, the card until then.
    first_page: bool,
    /// Every page shown (a presentation's slides, `Body::Pages::every`):
    /// those made, by number, each with the device pixels it was made
    /// for (the ones in view and a few either side: the rest are let
    /// go), the size each was last asked at, and what the painting last
    /// saw.
    pages: HashMap<usize, ((u32, u32), Arc<RenderImage>)>,
    pages_asked: HashMap<usize, (u32, u32)>,
    pages_seen: Arc<Mutex<PagesSeen>>,
    /// The page to show first, once the pages are laid out (the one it
    /// was at before an upgrade in place; 0: the first).
    pages_start: usize,
    /// A page's row (`page_row`) where the view is scrolled to was set
    /// for: at another width the same page stays at the top.
    pages_row: f32,
    failed: Option<String>,
    /// What can't be shown offers to be shown in Tracker (Viewer's; not
    /// Quick Look's, which is in Tracker): `offer_reveal`.
    reveal: bool,
    cancel: Arc<AtomicBool>,
    started: Instant,
    want: load::Want,
    image: Child<ImageView>,
    picture_source: Option<load::PictureStamp>,
    picture_format: Option<String>,
    text_size: f32,
    quick_look: bool,
    more_pixels: bool,
    page_pixels: usize,
    player: Option<audio::Player>,
    video: Option<video::Video>,
    video_zoom: VideoZoom,
    /// Full screen, until when the transport shows (the pointer moved),
    /// and the timer that hides it then.
    controls_until: Option<Instant>,
    controls_hide: Option<TimerId>,
    /// The video's frame showing, or its poster until one comes.
    frame: Option<Arc<RenderImage>>,
    /// The video's frame showing as decoded (Y'CbCr, drawn by the GPU:
    /// `Window::paint_yuv`), in `frame`'s place.
    yuv_frame: Option<Arc<olo_kit::YuvFrame>>,
    /// What decodes video here (`set_decode_with`), and what was said to
    /// decode it last (`PreviewEvent::Decoding`).
    decode_with: video::Device,
    decoding_said: Option<&'static str>,
    /// How fast sound and video play (Playback Speed), kept from file to
    /// file: Quick Look stepping through a folder of lectures keeps 1.5×.
    rate: f64,
    /// Its video is known to be HDR (told as `PreviewEvent::Gamut`: its
    /// window may draw in HDR10).
    video_hdr: bool,
    /// The cover or poster as drawn (made for its device size).
    art: Option<((u32, u32), Arc<RenderImage>)>,
    art_making: Option<(u32, u32)>,
    /// A timer that draws it again (a playing sound's transport, the
    /// video's next frame).
    tick: Option<TimerId>,
    /// Whether the video played when last drawn (what keeps the screen
    /// awake follows it).
    video_played: bool,
    /// Trimming (the Viewer's Trim…): the stretch kept (seconds), and
    /// which end is being dragged (true: the end).
    trim: Option<(f64, f64)>,
    trim_drag: Option<bool>,
    /// Where the video's picture was drawn: its bounds, the place it's in
    /// (what of it shows), and its frame's size in pixels (an editor's
    /// crop frame over it).
    video_placed: std::cell::Cell<Option<(Bounds<Pixels>, Bounds<Pixels>, (u32, u32))>>,
    /// Where the transport's parts were last drawn.
    transport_at: std::cell::Cell<TransportAt>,
    /// The window is full screen, and has the keyboard (as `body` last
    /// found them: a drawing can only look).
    fullscreen: bool,
    active: bool,
    text_scroll: ScrollHandle,
    /// Showing a document's pages one at a time (`show_one_page`): which.
    one_page: Option<usize>,
    /// What has the keyboard when a field in the preview lets it go: the
    /// window's (`keyboard_home`).
    home: Option<FocusHandle>,
    list: ListModel,
    sheet: usize,
    table: Child<table::TableView>,
    rich: Child<rich::RichView>,
    /// The font family registered for a font preview.
    font: Option<SharedString>,
    /// What text and listings show, shared with the views that draw them
    /// (taken from the body as it comes, not copied each frame).
    text: Option<Arc<TextRows>>,
    items: Option<Arc<Vec<crate::archive::Item>>>,
    /// The text selected (line, byte), where it began and where it goes.
    text_sel: Option<(TextAt, TextAt)>,
    text_drag: bool,
    /// How far into its rows a text starts (past the line numbers).
    text_left: f32,
    /// Widest line measured so far, in points at this text size.
    text_width: f32,
    /// Find (a text's, a formatted document's): its field, what's looked
    /// for (lower case), and in a text where it is (line, bytes) and
    /// which is shown (a document's are its own).
    find: Option<Child<TextField>>,
    query: String,
    /// (Shared with the drawing, which skips the one shown: not copied
    /// each time the text is laid out.)
    text_matches: Arc<Vec<(usize, usize, usize)>>,
    text_current: Option<usize>,
    /// The file whose body is shown (a different one's starts at its top,
    /// with nothing of the last one's chosen).
    shown_path: Option<PathBuf>,
}

/// A place in a text: its line, a byte in it.
type TextAt = (usize, usize);

/// The lines stay whole for selection, copying and agents. For a long
/// line of fixed-width text, the painter only needs the visible columns.
#[derive(Clone)]
pub struct TextRows {
    lines: Vec<SharedString>,
    spans: Vec<crate::text::Spans>,
    longest: usize,
    columns: HashMap<usize, Columns>,
}

/// ASCII uses byte offsets directly. For other fixed-width characters
/// keep one byte offset per block, so a scroll never walks the line.
#[derive(Clone)]
struct Columns {
    len: usize,
    blocks: Vec<usize>,
    long_words: Vec<(usize, usize)>,
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Columns {
    const LONG: usize = 4096;
    const BLOCK: usize = 128;

    fn for_line(line: &str, len: usize) -> Option<Self> {
        if len < Self::LONG {
            return None;
        }
        let ascii = len == line.len();
        // Noto Sans Mono has no kern or ligature substitutions for these
        // letters. Leave marks, right-to-left scripts and fallback faces
        // to the whole-line shaper.
        let ts = olo_kit::text_system();
        let font = ts.resolve_font(&style::mono_font(FontWeight::NORMAL));
        let size = px(style::MONO_SIZE);
        let advance = ts.ch_advance(font, size).ok()?;
        let mut checked = [false; 0x530];
        let mut blocks = Vec::new();
        let mut long_words = Vec::new();
        let mut word = 0;
        for (i, (byte, ch)) in line.char_indices().enumerate() {
            if ch.is_ascii_control() {
                return None;
            }
            if !ch.is_ascii() {
                if !matches!(ch, '\u{c0}'..='\u{24f}' | '\u{370}'..='\u{482}' | '\u{48a}'..='\u{52f}') {
                    return None;
                }
                let known = &mut checked[ch as usize];
                if !*known && (!ch.is_alphabetic() || ts.advance(font, size, ch).ok()?.width != advance) {
                    return None;
                }
                *known = true;
            }
            if !ascii && i % Self::BLOCK == 0 {
                blocks.push(byte);
            }
            // A double-click can select a single word several MiB long.
            if !in_word(ch) {
                if byte - word >= Self::LONG {
                    long_words.push((word, byte));
                }
                word = byte + ch.len_utf8();
            }
        }
        if line.len() - word >= Self::LONG {
            long_words.push((word, line.len()));
        }
        Some(Self { len, blocks, long_words })
    }

    fn byte(&self, line: &str, column: usize) -> usize {
        if column >= self.len {
            return line.len();
        }
        if self.blocks.is_empty() {
            return column;
        }
        let from = self.blocks[column / Self::BLOCK];
        from + line[from..].char_indices().nth(column % Self::BLOCK).unwrap().0
    }

    fn column(&self, line: &str, byte: usize) -> usize {
        if self.blocks.is_empty() {
            return byte;
        }
        let block = self.blocks.partition_point(|&b| b <= byte) - 1;
        block * Self::BLOCK + line[self.blocks[block]..byte].chars().count()
    }
}

/// Visit each hit of a lowercase query in order, in the original text's
/// bytes. An occurrence inside an expanded letter selects the whole letter.
pub fn find_ranges(text: &str, query: &str, mut hit: impl FnMut(std::ops::Range<usize>)) {
    if query.is_empty() {
        return;
    }
    let lower = text.to_lowercase();
    let matches = lower.match_indices(query);
    if text.is_ascii() {
        for (i, m) in matches {
            hit(i..i + m.len());
        }
        return;
    }
    // Lowercase the string as a whole for contextual forms such as final
    // sigma. Only the byte widths matter when walking back to the source.
    let mut source = text.char_indices();
    let mut through = 0;
    let mut original = 0..0;
    let mut letter = |byte| {
        while byte >= through {
            let (i, c) = source.next()?;
            through += c.to_lowercase().map(char::len_utf8).sum::<usize>();
            original = i..i + c.len_utf8();
        }
        Some(original.clone())
    };
    for (i, m) in matches {
        let Some(a) = letter(i) else { break };
        let Some(z) = letter(i + m.len() - 1) else { break };
        hit(a.start..z.end);
    }
}

fn text_rows(t: &mut crate::text::Text) -> Arc<TextRows> {
    let lines: Vec<SharedString> = std::mem::take(&mut t.lines).into_iter().map(SharedString::from).collect();
    let mut longest = 0;
    let mut columns = HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        let len = line.chars().count();
        longest = longest.max(len);
        if let Some(row) = Columns::for_line(line, len) {
            columns.insert(i, row);
        }
    }
    Arc::new(TextRows { lines, spans: std::mem::take(&mut t.spans), longest, columns })
}

impl TextRows {
    fn visible(&self, row: usize, advance: f32, origin: Pixels, view: Bounds<Pixels>) -> std::ops::Range<usize> {
        let line = &self.lines[row];
        let Some(columns) = self.columns.get(&row) else { return 0..line.len() };
        // Keep one extra cell each side for ink across a cell edge.
        let first = ((f32::from(view.left() - origin) / advance).floor() as usize).saturating_sub(1);
        let end = (f32::from(view.right() - origin) / advance).ceil() as usize + 1;
        columns.byte(line, first)..columns.byte(line, end)
    }

    fn ranges(&self, row: usize, bytes: std::ops::Range<usize>, advance: f32, font_size: f32) -> smallvec::SmallVec<[std::ops::Range<Pixels>; 2]> {
        let line = &self.lines[row];
        if let Some(columns) = self.columns.get(&row) {
            let at = |byte| px(columns.column(line, byte) as f32 * advance);
            return smallvec::smallvec![at(bytes.start)..at(bytes.end)];
        }
        PreviewView::shape_text_line(line, font_size).x_ranges(bytes)
    }
}

impl PreviewView {
    fn init(item: Item, generation: u64, zoomable: bool, cx: &mut Cx<Self>) -> PreviewView {
        let image = image_view(cx, zoomable);
        // (Its text read, or selected: said on, for menus.)
        let me = cx.view_ref();
        image.update(cx, move |v, _| {
            v.on_text_change(move |cx| {
                me.update(cx, |_: &mut PreviewView, cx| cx.emit(PreviewEvent::Text));
            })
        });
        PreviewView {
            item,
            generation,
            load_id: generation,
            search_id: 0,
            body: None,
            failed: None,
            reveal: false,
            cancel: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
            want: load::Want { max_image: if zoomable { load::MAX_ZOOMABLE } else { load::MAX_IMAGE } },
            image,
            picture_source: None,
            picture_format: None,
            text_size: style::MONO_SIZE,
            quick_look: false,
            more_pixels: false,
            page_pixels: 0,
            player: None,
            video: None,
            video_zoom: VideoZoom::default(),
            controls_until: None,
            controls_hide: None,
            frame: None,
            yuv_frame: None,
            first_page: false,
            pages: HashMap::new(),
            pages_asked: HashMap::new(),
            pages_seen: Arc::default(),
            pages_start: 0,
            pages_row: 0.0,
            decode_with: video::Device::default(),
            rate: 1.0,
            decoding_said: None,
            video_hdr: false,
            art: None,
            art_making: None,
            tick: None,
            video_played: false,
            trim: None,
            trim_drag: None,
            video_placed: Default::default(),
            transport_at: Default::default(),
            fullscreen: false,
            active: true,
            text_scroll: ScrollHandle::new(),
            one_page: None,
            home: None,
            list: ListModel::new(false),
            sheet: 0,
            table: cx.new_view(table::TableView::new),
            rich: cx.new_view(|_| rich::RichView::default()),
            font: None,
            text: None,
            items: None,
            text_sel: None,
            text_drag: false,
            find: None,
            query: String::new(),
            text_matches: Arc::default(),
            shown_path: None,
            text_current: None,
            text_left: 0.0,
            text_width: 0.0,
        }
    }

    /// Start loading `item` (`zoomable`: pictures at full size, to zoom
    /// and pan, as the Viewer's; else fitted, as Quick Look's).
    pub fn new(item: Item, generation: u64, zoomable: bool, cx: &mut Cx<Self>) -> PreviewView {
        let mut v = Self::init(item, generation, zoomable, cx);
        v.spawn(cx);
        v
    }

    /// Create a preview waiting for an external source (such as a remote
    /// `rex://` host fetch) without touching local disk; shows the item's
    /// loading card (and a spinner after [`SLOW`]) until [`Self::retarget`],
    /// [`Self::show_body`], or [`Self::show_failed`] arrives.
    pub fn new_pending(item: Item, generation: u64, zoomable: bool, cx: &mut Cx<Self>) -> PreviewView {
        let v = Self::init(item, generation, zoomable, cx);
        cx.after(SLOW, Msg::Slow(generation));
        v
    }

    /// A saved recording. The worker checks the file it opens before
    /// sharing that same descriptor with the poster and the player.
    pub fn recording(item: Item, generation: u64, check: impl FnOnce(&std::fs::Metadata) -> Result<(), String> + Send + 'static, cx: &mut Cx<Self>) -> PreviewView {
        let v = Self::new_pending(item, generation, true, cx);
        let (path, cancel) = (v.item.path.clone(), v.cancel.clone());
        cx.work(move || media::recording(&path, &cancel, check).unwrap_or_else(Update::Failed), move |u| Msg::Loaded(generation, u));
        v
    }

    /// Quick Look starts with the smaller preview and requests more
    /// pixels on the first zoom that needs them.
    pub fn quick_look(&mut self, cx: &mut Cx<Self>) {
        self.quick_look = true;
        self.image.update(cx, |v, _| v.enable_pan_and_zoom());
        cx.subscribe(&self.image, |v, _: &image_view::ZoomChanged, cx| {
            v.sharpen(cx);
            cx.emit(PreviewEvent::Zoom);
        });
    }

    fn sharpen(&mut self, cx: &mut Cx<Self>) {
        let view = self.image.read(cx);
        if view.fitted() || self.more_pixels {
            return;
        }
        let need = view.wanted_pixels(cx.scale_factor()).min(load::MAX_ZOOMABLE as usize);
        match &self.body {
            Some(Body::Image { image, full, .. }) if self.picture_source.is_some() => {
                let drawing = self.item.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"));
                let available = if drawing { (load::MAX_ZOOMABLE / 2) as usize } else { full[0].max(full[1]) as usize };
                if need.min(available) <= image.size[0].max(image.size[1]) {
                    return;
                }
                self.more_pixels = true;
                let (path, generation, picture) = (self.item.path.clone(), self.generation, view.generation());
                cx.work(move || load::sharper(&path, drawing), move |copy| Msg::Sharper(generation, picture, copy));
            }
            Some(Body::Pages { want, px, every: false, .. }) if self.first_page && need > self.page_pixels => {
                // The PDF worker already has the document open. Coalesce
                // pinch events while it draws, then check the latest size.
                self.page_pixels = need.next_power_of_two();
                px.store(self.page_pixels as u64, Ordering::Relaxed);
                self.more_pixels = want.send(0).is_ok();
            }
            _ => {}
        }
    }

    pub fn shows_picture(&self) -> bool {
        self.is_image() || self.first_page
    }

    /// Only plain text and source code use the monospace rows.
    pub fn plain_text_size(&self) -> Option<f32> {
        (self.failed.is_none() && matches!(self.body, Some(Body::Text(_)))).then_some(self.text_size)
    }

    pub fn size_text(&mut self, size: f32, cx: &mut Cx<Self>) {
        let top = self.text_scroll.offset();
        let row = f32::from(top.y) / self.row_height();
        self.text_size = size;
        self.text_width = 0.0;
        self.text_scroll.set_offset(cx, point(top.x, px(row * self.row_height())));
        cx.invalidate();
    }

    fn row_height(&self) -> f32 {
        (TEXT_ROW * self.text_size / style::MONO_SIZE).ceil()
    }

    fn spawn(&mut self, cx: &mut Cx<Self>) {
        let (item, cancel, load_id, want) = (self.item.clone(), self.cancel.clone(), self.load_id, self.want);
        let to = cx.messenger();
        let worker = std::thread::Builder::new().name("quicklook".into()).spawn(move || {
            load::load(&item, want, &cancel, &mut |u| {
                to.send(match u {
                    Update::Body(Body::Text(mut t)) => Msg::LoadedText(load_id, text_rows(&mut t), t.note),
                    _ => Msg::Loaded(load_id, u),
                });
            })
        });
        match worker {
            Ok(_) => {
                cx.after(SLOW, Msg::Slow(self.generation));
            }
            Err(e) => cx.send(Msg::Loaded(load_id, Update::Failed(e.to_string()))),
        }
    }

    fn reset_for(&mut self, item: Item, generation: u64, clear_body: bool, cx: &mut Cx<Self>) {
        // Only preserve `started` when transitioning the SAME generation from
        // pending external fetch into local decode (check BEFORE mutating
        // `generation` and `failed`).
        let same_pending = !clear_body && self.generation == generation && self.body.is_none() && self.failed.is_none();
        // Another file: Find closes, and a field or control in what was
        // shown that had the keyboard gives it back to the window (its
        // keys step through the files).
        if self.field_focused(cx) || self.table.is_focused(cx) {
            self.go_home(cx);
        }
        if self.find.is_some() {
            self.close_find(cx);
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.item = item;
        self.generation = generation;
        self.load_id = self.load_id.wrapping_add(1);
        self.failed = None;
        self.first_page = false;
        self.more_pixels = false;
        self.picture_source = None;
        self.picture_format = None;
        self.page_pixels = 0;
        self.pages.clear();
        self.pages_asked.clear();
        *self.pages_seen.lock().unwrap_or_else(|e| e.into_inner()) = PagesSeen::default();
        self.pages_row = 0.0;
        self.player = None;
        self.video = None;
        self.stop_tick(cx);
        self.sheet = 0;
        if !same_pending {
            self.started = Instant::now();
        }
        self.table.update(cx, |t, _| t.reset());
        if clear_body {
            self.body = None;
            self.forget_pictures();
            self.image.update(cx, |v, cx| v.clear(cx));
            self.font = None;
            self.clear_plain_text();
            self.items = None;
        }
    }

    fn clear_plain_text(&mut self) {
        self.search_id = self.search_id.wrapping_add(1);
        self.text = None;
        self.text_width = 0.0;
        self.text_sel = None;
        self.text_drag = false;
        self.text_matches = Arc::default();
        self.text_current = None;
    }

    /// Show another item in the same window (what's shown stays until it
    /// comes, so stepping through a folder doesn't flash).
    pub fn retarget(&mut self, item: Item, generation: u64, cx: &mut Cx<Self>) {
        self.reset_for(item, generation, false, cx);
        self.spawn(cx);
    }

    /// Switch to an item being fetched externally (e.g. from a remote `rex://`
    /// host): cancels any previous load or playback, clears stale content/errors
    /// so the previous item doesn't linger under the new title, and displays the
    /// new item's loading card + spinner until ready.
    pub fn begin_pending(&mut self, item: Item, generation: u64, cx: &mut Cx<Self>) {
        self.reset_for(item, generation, true, cx);
        cx.after(SLOW, Msg::Slow(generation));
        cx.invalidate();
    }

    /// Supply a pre-built preview body (for example a remote folder listing)
    /// for `generation`, ignoring stale updates.
    pub fn show_body(&mut self, generation: u64, body: Body, cx: &mut Cx<Self>) {
        if generation == self.generation {
            self.load_id = self.load_id.wrapping_add(1);
            match body {
                Body::Text(mut t) if t.lines.iter().any(|line| line.len() >= Columns::LONG) => {
                    let load_id = self.load_id;
                    cx.work(move || (text_rows(&mut t), t.note), move |(rows, note)| Msg::LoadedText(load_id, rows, note));
                }
                _ => self.apply(Update::Body(body), cx),
            }
        }
    }

    /// Report an external fetch failure (such as a disconnected remote host)
    /// for `generation`, stopping any loading spinner and showing the error card.
    pub fn show_failed(&mut self, generation: u64, why: String, cx: &mut Cx<Self>) {
        if generation == self.generation {
            self.load_id = self.load_id.wrapping_add(1);
            self.apply(Update::Failed(why), cx);
        }
    }

    fn apply_body(&mut self, mut b: Body, source: Option<load::PictureStamp>, prepared: Option<Arc<TextRows>>, cx: &mut Cx<Self>) {
        if self.shown_path.as_ref() != Some(&self.item.path) {
            self.start_afresh(cx);
            self.shown_path = Some(self.item.path.clone());
        }
        self.forget_pictures();
        self.font = None;
        self.text_size = style::MONO_SIZE;
        self.more_pixels = false;
        self.clear_plain_text();
        match &mut b {
            Body::Text(t) => self.text = Some(prepared.unwrap_or_else(|| text_rows(t))),
            Body::Listing { items, .. } => self.items = Some(Arc::new(std::mem::take(items))),
            Body::Rich { blocks, .. } => {
                let (blocks, generation, base) = (Arc::new(std::mem::take(blocks)), self.generation, self.item.path.parent().map(Path::to_owned));
                self.rich.update(cx, |r, cx| r.show(blocks, generation, base, cx));
            }
            _ => {}
        }
        if let Body::Media(md) = &b
            && md.playable
            && !md.video
        {
            let player = audio::Player::start(&md.source.clone().unwrap_or_else(|| input::Input::file(&self.item.path)));
            if self.rate != 1.0 {
                player.set_rate(self.rate);
            }
            self.player = Some(player);
        }
        self.video = match &b {
            // (Frames as the kit takes them: BGRA.)
            Body::Media(md) if md.playable && md.video => Some(video::Video::start_with(
                &md.source.clone().unwrap_or_else(|| input::Input::file(&self.item.path)),
                md.duration.unwrap_or(0.0),
                video::Options { playing: true, picture: true, sound: true, bgra: true, yuv: true, device: self.decode_with },
            )),
            _ => None,
        };
        if let Some(v) = &self.video
            && self.rate != 1.0
        {
            v.set_rate(self.rate);
        }
        // A video's poster shows until its first frame comes.
        if let Body::Media(md) = &b
            && md.video
            && let Some(pic) = md.picture.clone()
        {
            let generation = self.generation;
            cx.work(
                move || image::RgbaImage::from_raw(pic.size[0] as u32, pic.size[1] as u32, pic.to_bgra_unmultiplied()).map(|img| Arc::new(RenderImage::new([image::Frame::new(img)]))),
                move |made| Msg::Poster(generation, made),
            );
        }
        if let Body::Image { image, full, note, .. } = &b {
            let (picture, full, note) = (image.clone(), *full, note.clone());
            self.image.update(cx, |v, cx| {
                v.set_name(note);
                v.set_picture(picture, full, cx);
                if self.quick_look && !v.fitted() {
                    v.zoom(None, cx);
                }
            });
            self.read_text_soon(cx);
        }
        self.picture_source = source;
        if source.is_none() {
            self.picture_format = None;
        }
        self.body = Some(b);
        self.failed = None;
        if self.find.is_some() && !self.query.is_empty() && self.text.is_some() {
            self.set_query(self.query.clone(), cx);
        }
        cx.emit(PreviewEvent::Shown);
    }

    fn apply(&mut self, u: Update, cx: &mut Cx<Self>) {
        match u {
            Update::Body(body) => self.apply_body(body, None, None, cx),
            Update::Picture(load::FilePicture { image, full, source, raster, .. }) => {
                let (note, format) = match raster {
                    Some((format, pixels)) => (picture_note(&format, pixels), Some(format)),
                    None => (olo_kit::tr!("SVG drawing, {} × {}", full[0].round(), full[1].round()), None),
                };
                self.picture_format = format;
                self.apply_body(Body::Image { image, full, note }, Some(source), None, cx);
            }
            // A PDF's first page, as a picture (Ben, 2026-11-07: Quick
            // Look showed a PDF as its icon; pages are the Viewer's, its
            // Open with Viewer).
            // Every page shown: each as it's made, turned into what's
            // drawn off the looper.
            Update::Page(i, page) if matches!(self.body, Some(Body::Pages { every: true, .. })) => {
                let (generation, size) = (self.generation, page.size);
                cx.work(
                    move || image::RgbaImage::from_raw(page.size[0] as u32, page.size[1] as u32, page.to_bgra_unmultiplied()).map(|img| Arc::new(RenderImage::new([image::Frame::new(img)]))),
                    move |made| Msg::PageMade(generation, i, (size[0] as u32, size[1] as u32), made),
                );
            }
            Update::Page(0, page) => {
                self.page_pixels = self.page_pixels.max(page.size[0].max(page.size[1]));
                if self.first_page {
                    self.more_pixels = false;
                    self.image.update(cx, |v, cx| v.sharpen(page, cx));
                    self.sharpen(cx);
                } else if let Some(Body::Pages { note, .. }) = &self.body {
                    let (full, note) = ([page.size[0] as f32, page.size[1] as f32], note.clone());
                    self.image.update(cx, |v, cx| {
                        v.set_name(note);
                        v.set_picture(page, full, cx);
                        if self.quick_look && !v.fitted() {
                            v.zoom(None, cx);
                        }
                    });
                    self.first_page = true;
                    cx.emit(PreviewEvent::Zoom);
                    cx.invalidate();
                }
            }
            Update::Page(..) => {}
            Update::Highlighted(t) => {
                if let Some(Body::Text(old)) = &mut self.body
                    && let Some(rows) = &mut self.text
                {
                    Arc::make_mut(rows).spans = t.spans;
                    old.note = t.note;
                }
            }
            Update::Failed(e) => {
                self.clear_plain_text();
                self.body = None;
                self.picture_source = None;
                self.picture_format = None;
                self.shown_path = None;
                self.failed = Some(e);
                cx.emit(PreviewEvent::Shown);
            }
        }
        cx.invalidate();
    }

    /// Another file's body has come: what it shows starts at its top, with
    /// no row chosen and nothing the pointer held (a column's divider, a
    /// band, a press waiting for its release). It is done here, not as
    /// the file is asked for, so the last file stays as it was until the
    /// next one comes; a plain text or list shown again in Quick Look
    /// keeps its scroll. (A text read to its foot opened the next at its
    /// foot, and a row clicked in one folder stayed chosen in the next.) A
    /// presentation goes to the slide it was at later, once its pages are
    /// laid out.
    fn start_afresh(&mut self, cx: &mut Cx<Self>) {
        self.text_scroll.set_offset(cx, point(px(0.0), px(0.0)));
        self.table.update(cx, |t, cx| t.start_afresh(cx));
        for list in [self.list.clone(), self.table.read(cx).list().clone()] {
            list.let_go();
            {
                let mut s = list.state_mut();
                s.selected.clear();
                s.anchor = None;
                s.cursor = None;
                s.roving = false;
            }
            list.scroll().set_offset(cx, point(px(0.0), px(0.0)));
        }
    }

    /// (A picture let go leaves the GPU's atlas by itself.)
    fn forget_pictures(&mut self) {
        self.frame = None;
        self.yuv_frame = None;
        self.art = None;
        self.art_making = None;
    }

    pub fn stop(&mut self, cx: &mut Cx<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.player = None;
        self.video = None;
        self.stop_tick(cx);
    }

    fn stop_tick(&mut self, cx: &mut Cx<Self>) {
        if let Some(timer) = self.tick.take() {
            cx.cancel(timer);
        }
    }

    /// The file the displayed picture or video came from, as it was
    /// when opened. A video may have changed since the initial lookup.
    pub fn shown_file(&self) -> Option<olo_kit_base::files::Identity> {
        match &self.body {
            Some(Body::Media(media)) if media.video => media.source.as_ref()?.identity,
            _ => self.picture_source.map(|source| source.file()),
        }
    }

    /// The directory entry and the file read for this picture, together
    /// from the load that supplied the displayed pixels.
    pub fn shown_picture(&self) -> Option<(crate::edit::Leaf, olo_kit_base::files::Identity)> {
        self.picture_source.map(|source| (source.leaf, source.file()))
    }

    /// What is shown, once loaded.
    pub fn body(&self) -> Option<&Body> {
        self.body.as_ref()
    }

    /// The picture's view (zoom, scale, where it's drawn, dragging out).
    pub fn image_view(&self) -> &Child<ImageView> {
        &self.image
    }

    /// Whether the video it plays is HDR (as far as it has been seen).
    pub fn video_is_hdr(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.is_hdr())
    }

    /// Its video's HDR pictures drawn as HDR10 (a window drawing in it),
    /// or mapped for SDR.
    pub fn draw_video_hdr(&self, on: bool) {
        if let Some(v) = &self.video {
            v.draw_hdr(on);
        }
    }

    /// What its picture's numbers are in: a wide photo's or video's
    /// Display P3 (the window may draw in it, `WindowCx::set_gamut`), else
    /// sRGB.
    pub fn gamut(&self, cx: &WindowCx) -> olo_kit::Gamut {
        match &self.frame {
            _ if self.video.is_some() && self.yuv_frame.is_some() => olo_kit::Gamut::Srgb,
            Some(f) if self.video.is_some() => f.gamut(),
            _ => self.image.read(cx).gamut(),
        }
    }

    /// Whether a picture is shown (so zoom commands apply).
    /// Whether it shows a video that plays.
    pub fn is_video(&self) -> bool {
        self.video.is_some()
    }

    /// The video's chapters (seconds, title), if it has any.
    pub fn chapters(&self) -> Vec<(f64, String)> {
        match &self.body {
            Some(Body::Media(md)) => md.chapters.clone(),
            _ => Vec::new(),
        }
    }

    /// Where the video is (seconds), if it plays.
    pub fn position(&self) -> Option<f64> {
        self.video.as_ref().map(Transport::position)
    }

    /// The video shown from `secs`.
    pub fn seek_to(&mut self, secs: f64, cx: &mut Cx<Self>) {
        if let Some(v) = &self.video {
            Transport::seek(v, secs.max(0.0));
            cx.invalidate();
        }
    }

    /// What decodes video here, as asked (`Device::Default`: the
    /// person's choice in Preferences).
    pub fn decode_with(&self) -> video::Device {
        self.decode_with
    }

    /// What decodes the video showing now ("NVIDIA's GPU (NVDEC)"), once
    /// it has started.
    pub fn decoding(&self) -> Option<&'static str> {
        self.video.as_ref().map(|v| v.decoding()).filter(|d| !d.is_empty())
    }

    /// Which GPUs here decode the video showing (known with
    /// [`PreviewView::decoding`]).
    pub fn decoders(&self) -> video::Decoders {
        self.video.as_ref().map(|v| v.decoders()).unwrap_or_default()
    }

    /// The video decoded by `device` from now on: started again there, at
    /// the moment it's at, playing or not as it was.
    pub fn set_decode_with(&mut self, device: video::Device, cx: &mut Cx<Self>) {
        if device == self.decode_with {
            return;
        }
        self.decode_with = device;
        let Some(old) = self.video.take() else { return };
        let (at, playing) = (Transport::position(&old), Transport::playing(&old));
        let duration = Transport::duration(&old);
        drop(old);
        // (The file its facts were read from, as when it started.)
        let source = match &self.body {
            Some(Body::Media(md)) => md.source.clone(),
            _ => None,
        };
        let source = source.unwrap_or_else(|| input::Input::file(&self.item.path));
        let v = video::Video::start_with(&source, duration, video::Options { playing, picture: true, sound: true, bgra: true, yuv: true, device });
        Transport::seek(&v, at);
        if self.rate != 1.0 {
            v.set_rate(self.rate);
        }
        self.video = Some(v);
        cx.invalidate();
    }

    /// The video's length (seconds), if it plays.
    pub fn duration(&self) -> Option<f64> {
        let v = self.video.as_ref()?;
        Some(self.body.as_ref().and_then(|b| if let Body::Media(md) = b { md.duration } else { None }).unwrap_or_else(|| Transport::duration(v)))
    }

    /// Where the video's picture was last drawn (window points), the
    /// visible area above the playback controls, and its frame size in pixels.
    pub fn video_picture(&self) -> Option<(Bounds<Pixels>, Bounds<Pixels>, (u32, u32))> {
        self.video_placed.get()
    }

    /// The stretch kept while trimming (seconds), if trimming.
    pub fn trimming(&self) -> Option<(f64, f64)> {
        self.trim
    }

    /// Trimming begun (all of it kept, the handles at its ends) or ended.
    pub fn set_trimming(&mut self, on: bool, cx: &mut Cx<Self>) {
        self.trim = match (on, &self.video) {
            (true, Some(v)) => {
                let dur = self.body.as_ref().and_then(|b| if let Body::Media(md) = b { md.duration } else { None }).unwrap_or_else(|| Transport::duration(v));
                Some((0.0, dur.max(0.0)))
            }
            _ => None,
        };
        self.trim_drag = None;
        cx.invalidate();
    }

    pub fn is_image(&self) -> bool {
        self.failed.is_none() && matches!(self.body, Some(Body::Image { .. }))
    }

    /// It couldn't be shown (`Update::Failed`): its card says why.
    pub fn failed(&self) -> bool {
        self.failed.is_some()
    }

    /// A picture that couldn't be shown (the loader's choice, not the
    /// file read again to say: `load::shown_as_picture`).
    pub fn failed_picture(&self) -> bool {
        self.failed.is_some() && load::shown_as_picture(&self.item)
    }

    // ---- the keys of the window that shows it ------------------------------
    //
    // Nothing shown takes the keyboard: the window holding the preview
    // keeps it (Quick Look, a Viewer's document) and asks these what the
    // arrows, the page keys, Home and End do.

    /// What has the keyboard when a field in the preview (Find's, a
    /// table's search) lets it go: the window's own.
    pub fn keyboard_home(&mut self, home: FocusHandle, cx: &mut Cx<Self>) {
        self.table.update(cx, {
            let home = home.clone();
            move |t, _| t.keyboard_home(home)
        });
        self.home = Some(home);
    }

    /// A field in the preview has the keyboard (Find's, a table's search):
    /// its keys are its own. (Not the choice of columns beside a table's
    /// search, which takes Space and Tab and leaves the arrows.)
    pub fn field_focused(&self, cx: &WindowCx) -> bool {
        self.find.as_ref().is_some_and(|f| f.is_focused(cx)) || self.table.read(cx).search_focused(cx)
    }

    /// The keyboard back from Find's field to the window, where it has it
    /// (Find closing). A press in what's shown needs none of this: the
    /// window takes the keyboard back itself, as nothing shown takes it.
    fn leave_find(&mut self, cx: &mut Cx<Self>) {
        if self.find.as_ref().is_some_and(|f| f.is_focused(cx)) {
            self.go_home(cx);
        }
    }

    fn go_home(&self, cx: &mut WindowCx) {
        match &self.home {
            Some(home) => home.focus(cx),
            None => cx.blur(),
        }
    }

    /// What the keys scroll in what's shown: its scroll, and its line (a
    /// page is the view less one) and an arrow's step, in points. None
    /// for what doesn't scroll (a picture pans: `overflow`).
    fn scroller(&self, cx: &WindowCx) -> Option<(ScrollHandle, f32, f32)> {
        if self.failed.is_some() {
            return None;
        }
        // (An arrow is 40 pt, a wheel's notch, in whole lines or rows.)
        match self.body.as_ref()? {
            Body::Text(_) => Some((self.text_scroll.clone(), self.row_height(), 3.0 * self.row_height())),
            Body::Font { .. } | Body::Pages { every: true, .. } => Some((self.text_scroll.clone(), LINE, ARROW)),
            Body::Rich { .. } => Some((self.rich.read(cx).scroll().clone(), LINE, ARROW)),
            Body::Listing { .. } => Some((self.list.scroll(), m::LIST_ROW, 2.0 * m::LIST_ROW)),
            Body::Table { .. } => Some((self.table.read(cx).list().scroll(), m::LIST_ROW, 2.0 * m::LIST_ROW)),
            _ => None,
        }
    }

    /// Whether what's shown is wider than its view, and taller (as last
    /// laid out): where an arrow scrolls it, in a viewer, and else steps
    /// to the next file.
    pub fn overflow(&self, cx: &WindowCx) -> (bool, bool) {
        if self.picture_shown() {
            return self.image.read(cx).overflows();
        }
        self.scroller(cx).map_or((false, false), |(scroll, ..)| {
            let max = scroll.max_offset();
            (max.width > px(0.5), max.height > px(0.5))
        })
    }

    /// An arrow's step in what's shown: sideways (`across`) or down, back
    /// or `forward`. It stops at the ends; a picture pans.
    pub fn scroll_step(&mut self, across: bool, forward: bool, cx: &mut Cx<Self>) {
        let sign = if forward { 1.0 } else { -1.0 };
        if self.picture_shown() {
            let by = if across { point(sign * ARROW, 0.0) } else { point(0.0, sign * ARROW) };
            self.image.update(cx, move |v, cx| v.pan(by, cx));
            return;
        }
        let Some((scroll, _, step)) = self.scroller(cx) else { return };
        // (Across, there are no lines to keep whole. The scroll draws
        // again by itself where it moved, and nothing where it didn't.)
        let by = if across { point(px(-sign * ARROW), px(0.0)) } else { point(px(0.0), px(-sign * step)) };
        scroll.scroll_by(cx, by);
    }

    /// A picture is shown (a PDF's first page in Quick Look is one too):
    /// the keys pan it where it is larger than its view.
    fn picture_shown(&self) -> bool {
        self.failed.is_none() && matches!(self.body, Some(Body::Image { .. } | Body::Pages { every: false, .. }))
    }

    /// Page Down or Page Up on a picture (`page`): down or up by the view
    /// less a line (a line at least); else End or Home: to its foot or its
    /// top. Sideways it stays where it is, and a picture that fits from top
    /// to foot doesn't move.
    fn pan_picture(&mut self, page: bool, forward: bool, cx: &mut Cx<Self>) {
        if !page {
            self.image.update(cx, move |v, cx| v.pan_to_edge(forward, cx));
            return;
        }
        let Some((_, view)) = self.image.read(cx).picture_bounds() else { return };
        let by = (f32::from(view.size.height) - LINE).max(LINE);
        self.image.update(cx, move |v, cx| v.pan(point(0.0, if forward { by } else { -by }), cx));
    }

    /// Page Down (`forward`) or Page Up: the view's height less a line, or
    /// a presentation's next or previous slide. Nothing where it all
    /// shows.
    pub fn scroll_page(&mut self, forward: bool, cx: &mut Cx<Self>) {
        if let Some((n, at)) = self.pages_shown() {
            let to = if forward { (at + 1).min(n.saturating_sub(1)) } else { at.saturating_sub(1) };
            self.go_to_page(to, cx);
            return;
        }
        if self.picture_shown() {
            self.pan_picture(true, forward, cx);
            return;
        }
        let Some((scroll, line, _)) = self.scroller(cx) else { return };
        let page = (f32::from(scroll.bounds().size.height) - line).max(line);
        scroll.scroll_by(cx, point(px(0.0), px(if forward { -page } else { page })));
    }

    /// End (`end`) or Home: the foot or the top, a presentation's last or
    /// first slide.
    pub fn scroll_end(&mut self, end: bool, cx: &mut Cx<Self>) {
        if let Some((n, _)) = self.pages_shown() {
            self.go_to_page(if end { n.saturating_sub(1) } else { 0 }, cx);
            return;
        }
        if self.picture_shown() {
            self.pan_picture(false, end, cx);
            return;
        }
        let Some((scroll, ..)) = self.scroller(cx) else { return };
        let x = scroll.offset().x;
        scroll.set_offset(cx, point(x, if end { -scroll.max_offset().height } else { px(0.0) }));
    }

    /// Show an edited picture in place of the one loaded (see
    /// [`edit`](crate::edit)).
    pub fn show_edited(&mut self, image: load::Image, pixels: [u32; 2], cx: &mut Cx<Self>) {
        self.clear_plain_text();
        let picture = image.clone();
        let full = pixels.map(|n| n as f32);
        let note = match &self.picture_format {
            Some(format) if self.quick_look => picture_note(format, pixels),
            _ => olo_kit::tr!("Edited image, {} × {}", pixels[0], pixels[1]),
        };
        self.image.update(cx, |v, cx| {
            v.set_name(note.clone());
            v.set_picture(picture, full, cx);
        });
        self.body = Some(Body::Image { image, full, note });
        self.picture_source = None;
        self.failed = None;
        self.read_text_soon(cx);
        cx.invalidate();
    }

    /// One line on what is shown ("PDF document, 10 pages").
    pub fn note(&self) -> String {
        match (&self.body, &self.failed) {
            (Some(b), None) => note_of(b),
            _ => load::summary(&self.item),
        }
    }

    /// A video is playing: keep the screen awake.
    pub fn playing_video(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.playing())
    }

    /// A video or a sound is showing: ← and → move its time
    /// (`skip`) rather than go to the next file.
    pub fn has_media_time(&self) -> bool {
        self.failed.is_none() && (self.video.is_some() || self.player.is_some())
    }

    /// How far a press of ← or → moves a video or a sound.
    pub const SKIP_SECS: f64 = 10.0;

    /// How a video's picture fills its place.
    pub fn video_zoom(&self) -> VideoZoom {
        self.video_zoom
    }

    pub fn set_video_zoom(&mut self, zoom: VideoZoom, cx: &mut Cx<Self>) {
        if self.video_zoom != zoom {
            self.video_zoom = zoom;
            cx.invalidate();
        }
    }

    /// Full screen: the transport shown a while (the pointer moved), and
    /// hidden again after, by one timer (re-armed as it fires, if the
    /// pointer moved since).
    fn show_controls(&mut self, cx: &mut Cx<Self>) {
        let was = self.controls_until.is_some_and(|t| t > Instant::now());
        self.controls_until = Some(Instant::now() + CONTROLS_FOR);
        if !was {
            cx.invalidate();
        }
        if self.controls_hide.is_none() {
            self.hide_controls_in(CONTROLS_FOR, cx);
        }
    }

    fn hide_controls_in(&mut self, wait: Duration, cx: &mut Cx<Self>) {
        self.controls_hide = Some(cx.after_do(wait, |v, cx| {
            v.controls_hide = None;
            match v.controls_until.map(|until| until.saturating_duration_since(Instant::now())) {
                // (The pointer moved since: once more, for what's left.)
                Some(left) if !left.is_zero() => v.hide_controls_in(left, cx),
                _ => cx.invalidate(),
            }
        }));
    }

    /// Whether the transport shows full screen: the pointer moved lately,
    /// or the video is paused.
    fn controls_showing(&self) -> bool {
        self.controls_until.is_some_and(|t| t > Instant::now()) || !self.playing_video()
    }

    /// Move the video's or sound's time by `secs` (Ben, 2026-11-05: "the
    /// left and right arrows should skip back and forward 10s in the
    /// video"), held at its start and end; false if nothing plays here.
    pub fn skip(&mut self, secs: f64, cx: &mut Cx<Self>) -> bool {
        let done = if let Some(v) = &self.video {
            v.seek((v.position() + secs).clamp(0.0, v.duration()));
            true
        } else if let Some(p) = &self.player {
            let at = p.state.position_ms.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.0;
            let end = p.state.duration_ms.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.0;
            p.seek((at + secs).clamp(0.0, end.max(0.0)));
            true
        } else {
            false
        };
        cx.invalidate();
        done
    }

    /// The speeds offered (Playback Speed; Ben, 2026-11-09: "the ability
    /// to watch videos at custom speeds from 0.25x up to 2x").
    pub const SPEEDS: [f64; 8] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

    /// The speed chosen here (`set_playback_rate`), whether or not what
    /// it shows now plays: the next file plays at it.
    pub fn chosen_rate(&self) -> f64 {
        self.rate
    }

    /// How fast its sound or video plays (1: as recorded), if it has one.
    pub fn playback_rate(&self) -> Option<f64> {
        (self.video.is_some() || self.player.is_some()).then_some(self.rate)
    }

    /// Play its sound or video at `rate` (0.25 to 2), the sound's pitch
    /// kept, from now on, and the files shown here after it too.
    pub fn set_playback_rate(&mut self, rate: f64, cx: &mut Cx<Self>) {
        let rate = rate.clamp(audio::MIN_RATE, audio::MAX_RATE);
        if rate == self.rate {
            return;
        }
        self.rate = rate;
        // (A video's sound is its own.)
        if let Some(v) = &self.video {
            v.set_rate(rate);
        } else if let Some(p) = &self.player {
            p.set_rate(rate);
        }
        cx.invalidate();
    }

    /// The next speed of [`Self::SPEEDS`] up (`by` 1: `>`) or down (-1:
    /// `<`); false with nothing playing, or at the end.
    pub fn step_playback_rate(&mut self, by: i32, cx: &mut Cx<Self>) -> bool {
        let Some(now) = self.playback_rate() else { return false };
        let next = if by > 0 { Self::SPEEDS.iter().find(|&&r| r > now + 1e-6) } else { Self::SPEEDS.iter().rev().find(|&&r| r < now - 1e-6) };
        let Some(&next) = next else { return false };
        self.set_playback_rate(next, cx);
        true
    }

    /// Toggle sound or video playback (Space or P in a viewer).
    pub fn toggle_playback(&mut self, cx: &mut Cx<Self>) -> bool {
        let done = if let Some(v) = &self.video {
            v.toggle();
            true
        } else if let Some(p) = &self.player {
            p.toggle();
            true
        } else {
            false
        };
        cx.invalidate();
        done
    }

    /// The window size that suits what is shown, within the screen
    /// (`chrome`: the height the caller adds round it), and no taller
    /// than `tallest` (a window that fits what it shows: Quick Look's,
    /// a look's, never taller than `olo_kit::screen_room`, or its Frame
    /// scrolls it).
    pub fn ideal_size(&self, screen: Option<(u32, u32)>, chrome: f32, tallest: Option<f32>) -> (u32, u32) {
        let (sw, sh) = screen.map_or((1440.0, 900.0), |(w, h)| (w as f32, h as f32));
        let (max_w, max_h) = (sw * 0.8, (sh * 0.82).min(tallest.unwrap_or(f32::INFINITY)).floor() - chrome);
        let fit = |w: f32, h: f32| {
            let k = (max_w / w).min(max_h / h).min(1.0);
            ((w * k).round().max(320.0), (h * k).round().max(200.0))
        };
        let (w, h) = match (&self.body, &self.failed) {
            (_, Some(_)) => (420.0, if self.reveal { revealed_height().ceil() } else { 220.0 }),
            (None, None) => (420.0, 260.0),
            (Some(b), _) => match b {
                // ImageView leaves the same margin on all four sides.
                Body::Image { full: [w, h], .. } => {
                    let margin = 2.0 * m::SPACING;
                    let k = ((max_w - margin) / w).min((max_h - margin) / h).clamp(0.0, 1.0);
                    ((w * k + margin).round().max(320.0), (h * k + margin).round().max(200.0))
                }
                // Every page shown: one page fills the window (the
                // next a scroll away), with the room round it and the
                // scroll bar beside.
                Body::Pages { page_size, every: true, .. } => {
                    let (pw, ph) = (page_size.0.max(1.0), page_size.1.max(1.0));
                    let beside = 2.0 * PAGE_GAP + olo_kit::widgets::SCROLL_BAR;
                    let page_w = (max_w.min(960.0) - beside).min((max_h - 2.0 * PAGE_GAP) * pw / ph).max(200.0);
                    ((page_w + beside).round(), ((page_w * ph / pw).round() + 2.0 * PAGE_GAP).max(200.0))
                }
                Body::Pages { page_size, .. } => {
                    let (pw, ph) = (page_size.0.max(1.0), page_size.1.max(1.0));
                    fit(max_h * pw / ph + 2.0 * m::SPACING, max_h)
                }
                Body::Text(_) => {
                    // (Its lines are with the view that draws them.)
                    let lines = self.text.as_ref().map_or(&[][..], |t| t.lines.as_slice());
                    let longest = self.text.as_ref().map_or(40, |t| t.longest);
                    let h = (lines.len() as f32 * TEXT_ROW + 2.0 * m::SPACING).clamp(200.0, max_h);
                    // As `text_view` lays it out: the gutter, the room
                    // either side of a line, and the scroll bar beside
                    // it (drawn whether the lines fill the window or not,
                    // as BeOS's are).
                    let (gutter, advance) = text_columns(lines.len(), self.text_size);
                    ((gutter + GUTTER_PAD + longest.clamp(40, 110) as f32 * advance + GUTTER_PAD + olo_kit::widgets::SCROLL_BAR).ceil().min(max_w), h)
                }
                Body::Rich { .. } => (744.0f32.min(max_w), max_h),
                Body::Table { sheets, .. } => {
                    let rows = sheets.first().map_or(0, |(_, rows)| rows.len() - usize::from(crate::table::looks_like_header(rows)));
                    let tabs = if sheets.len() > 1 { 26.0 } else { 0.0 };
                    (880.0f32.min(max_w), (rows as f32 * m::LIST_ROW + olo_kit::widgets::HEADER_HEIGHT + table::BAR + tabs).clamp(200.0, max_h))
                }
                Body::Listing { .. } => (560.0, (self.items.as_ref().map_or(0, |i| i.len()) as f32 * m::LIST_ROW + olo_kit::widgets::HEADER_HEIGHT).clamp(200.0, max_h)),
                Body::Media(md) => match (&md.picture, md.video) {
                    (Some(p), true) => {
                        // Only the picture scales; the rows beneath keep their height.
                        let extra = if md.playable { VIDEO_INFO + TRANSPORT } else { VIDEO_INFO };
                        let (pw, ph) = (p.size[0] as f32, p.size[1] as f32);
                        let k = (max_w / pw).min((max_h - extra) / ph).min(1.0);
                        ((pw * k).round().max(480.0), (ph * k).round() + extra)
                    }
                    _ => (560.0, 220.0),
                },
                Body::Font { .. } => (760.0f32.min(max_w), 560.0f32.min(max_h)),
                Body::Card { .. } => (420.0, 220.0),
            },
        };
        (w.round() as u32, (h + chrome).round() as u32)
    }

    /// The cover or poster drawn at device size `want`: made on a worker
    /// for that size (a texel a device pixel).
    fn art(&mut self, picture: &load::Image, want: (u32, u32), cx: &mut Cx<Self>) -> Option<Arc<RenderImage>> {
        if let Some((at, img)) = &self.art
            && *at == want
        {
            return Some(img.clone());
        }
        if self.art_making != Some(want) {
            let src = picture.clone();
            self.art_making = Some(want);
            cx.work(move || image_view::resampled(&*src, want), move |made| Msg::Art(want, made));
        }
        // The last one, at whatever size, meanwhile.
        self.art.as_ref().map(|(_, a)| a.clone())
    }

    /// Draw it again in `d` (a playing transport, a video's next frame).
    fn tick_in(&mut self, d: Duration, cx: &mut Cx<Self>) {
        if self.tick.is_some() {
            return;
        }
        self.tick = Some(cx.after_do(d, |v, cx| {
            v.tick = None;
            cx.invalidate();
        }));
    }
}

fn picture_note(format: &str, [w, h]: [u32; 2]) -> String {
    olo_kit::tr!("{} image, {} × {}", format, w, h)
}

fn note_of(b: &Body) -> String {
    match b {
        Body::Image { note, .. } | Body::Pages { note, .. } | Body::Rich { note, .. } | Body::Table { note, .. } | Body::Listing { note, .. } | Body::Font { note, .. } | Body::Card { note } => {
            note.clone()
        }
        Body::Text(t) => t.note.clone(),
        Body::Media(m) => m.note.clone(),
    }
}

/// The icon, name and facts (and why there's no preview, with `error`),
/// in the middle of `r`; a spinner under them while it loads slowly.
/// The icon of an item shown by name (one not shown yet, or one that
/// can't be), its size.
const CARD_ICON: f32 = 96.0;
/// The warning badge on it, for one that can't be shown, its size.
const CARD_BADGE: f32 = 32.0;

/// How tall an item's card is (`card`): its icon, a spacing, its name,
/// what it can't be shown for (with `error`), and its size and date.
fn card_height(error: bool) -> f32 {
    CARD_ICON + m::SPACING + (if error { 3.0 * m::LABEL_ROW + NAME_GAP } else { 2.0 * m::LABEL_ROW })
}

/// Room between the name and what it can't be shown for (the one's
/// descenders all but on the other's capitals: Gemini's look, 2026-11-28).
const NAME_GAP: f32 = 5.0;

/// The room above an item's icon's art in its box at `CARD_ICON` (the
/// picture's, whose card a window shows with Show in Tracker under it:
/// 9.5 of its 96 points).
const CARD_HEADROOM: f32 = 9.5;

/// The room over a window's card, art to its menu bar, and under its
/// button (`revealed_height`).
const CARD_ROOM: f32 = 24.0;
// (Never closer to the foot than a window's inset.)
const _: () = assert!(CARD_ROOM >= m::WINDOW_INSET);

/// How tall a window showing a picture that can't be shown, its card with
/// Show in Tracker under it (`reveal`), is under its menu bar: the card,
/// art to button, with `CARD_ROOM` over and under it (at 220, the art sat
/// 21 points under the menu bar and the button 11 over the window's foot:
/// Opus's and Gemini's looks, 2026-11-28).
fn revealed_height() -> f32 {
    card_height(true) - CARD_HEADROOM + m::SPACING + m::CONTROL_HEIGHT + 2.0 * CARD_ROOM
}

/// An item shown by name, centred in `r`: its icon, its name, and its
/// size and date; one that can't be shown with a warning on its icon and
/// why, in the error's ink, under its name, over its size (said in the
/// size's grey, under it, and the group a half row off centre, it read
/// as a footnote: Opus's look, 2026-11-28).
fn card(g: &mut Painter, r: Bounds<Pixels>, item: &Item, error: Option<&str>, spinning: bool) {
    let p = theme::palette();
    g.paint_quad(olo_kit::fill(r, style::c(p.panel_background)));
    let top = f32::from(r.center().y) - card_height(error.is_some()) / 2.0;
    let ib = style::snap_centred(g, point(r.center().x, px(top + CARD_ICON / 2.0)), CARD_ICON, CARD_ICON);
    icons::paint(g, ib, &item.icon);
    if error.is_some() {
        // (At its foot's right, over it, as a badge is.)
        let badge = style::snap_centred(g, point(ib.right() - px(CARD_BADGE / 2.0 - 4.0), ib.bottom() - px(CARD_BADGE / 2.0 - 2.0)), CARD_BADGE, CARD_BADGE);
        icons::paint(g, badge, "warning");
    }
    let room = r.size.width - px(2.0 * m::WINDOW_INSET);
    let mut y = style::snap_coord(g, px(top + CARD_ICON + m::SPACING + m::LABEL_ROW / 2.0));
    // (A name with a line break in it, and an error that names it, on one
    // line each, as drawn and as agents read them.)
    let shown = style::one_line(&item.name).into_owned();
    let name = style::label_fit(g, r.center().x, y, Align::Center, shown.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), style::c(p.panel_text), room);
    agent::record(g, agent::Node::label(shown, name));
    if let Some(e) = error {
        y += px(m::LABEL_ROW + NAME_GAP);
        let e = style::one_line(e).into_owned();
        let ink = style::failure_ink(&p, p.panel_background);
        let at = style::label_fit(g, r.center().x, style::snap_coord(g, y), Align::Center, e.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, room);
        agent::record(g, agent::Node::label(e, at));
    }
    y += px(m::LABEL_ROW);
    let date = files::format_time(item.modified);
    let facts = if item.is_dir {
        date
    } else if date.is_empty() {
        files::format_size(item.size)
    } else {
        format!("{} · {date}", files::format_size(item.size))
    };
    let dim = style::secondary_text(&p);
    let at = style::label_fit(g, r.center().x, y, Align::Center, facts.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), dim, room);
    agent::record(g, agent::Node::label(facts, at));
    if spinning {
        style::spinner(g, point(r.center().x, r.bottom() - px(40.0)), 9.0, style::disabled_text(&p));
    }
}

impl View for PreviewView {
    type Message = Msg;

    fn message(&mut self, msg: Msg, cx: &mut Cx<Self>) {
        match msg {
            Msg::Loaded(load_id, u) => {
                if load_id == self.load_id {
                    self.apply(u, cx);
                }
            }
            Msg::LoadedText(load_id, rows, note) => {
                if load_id == self.load_id {
                    self.apply_body(Body::Text(crate::text::Text { note, ..Default::default() }), None, Some(rows), cx);
                    cx.invalidate();
                }
            }
            Msg::Matches(search_id, q, found) => {
                if search_id == self.search_id && q == self.query && self.text.is_some() {
                    self.set_matches(found, cx);
                    cx.invalidate();
                }
            }
            Msg::Sharper(generation, picture, copy) => {
                if generation == self.generation
                    && self.image.read(cx).generation() == picture
                    && !self.cancel.load(Ordering::Relaxed)
                    && let Some(source) = self.picture_source
                    && let Some(Body::Image { image, full, .. }) = &mut self.body
                {
                    let Some(copy) = copy else {
                        // Another zoom can try again once the picture is readable.
                        self.more_pixels = false;
                        return;
                    };
                    if source == copy.source && *full == copy.full {
                        *image = copy.image.clone();
                        self.image.update(cx, |v, cx| v.sharpen(copy.image, cx));
                    } else {
                        self.apply(Update::Picture(copy), cx);
                    }
                }
            }
            Msg::Slow(generation) => {
                if generation == self.generation && self.body.is_none() {
                    cx.invalidate();
                }
            }
            // The picture has been shown a moment: its text is read on a
            // worker, once (a picture passed by isn't read).
            Msg::ReadText(picture) => {
                let Some(Body::Image { image, .. }) = &self.body else { return };
                if self.image.read(cx).generation() != picture || image.size[0] < 16 || image.size[1] < 16 {
                    return;
                }
                let image = image.clone();
                let reading = READINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                cx.work(
                    move || {
                        let [w, h] = image.size;
                        let lines = olo_ocr::read(&over_white(&image.rgba), w as u32, h as u32).unwrap_or_else(|e| {
                            tracing::warn!("reading the text in a picture: {e}");
                            Vec::new()
                        });
                        let lines = lines.into_iter().map(|l| olo_kit::widgets::TextLine { chars: l.chars.into_iter().map(|c| (c.ch, c.rect)).collect() }).collect();
                        (lines, [w as f32, h as f32])
                    },
                    move |(lines, of)| Msg::Text(picture, lines, of),
                );
                cx.after(TEXT_IDLE, Msg::TextIdle(reading));
                return;
            }
            Msg::Text(picture, lines, of) => {
                if !lines.is_empty() && self.image.read(cx).generation() == picture {
                    self.image.update(cx, |v, cx| v.set_text(lines, of, cx));
                }
                return;
            }
            Msg::TextWidth(text, size, width) => {
                if size == self.text_size && width > self.text_width && self.text.as_ref().is_some_and(|current| Arc::ptr_eq(current, &text)) {
                    self.text_width = width;
                    cx.invalidate();
                }
            }
            Msg::PageMade(generation, i, px, made) => {
                if generation == self.generation
                    && let Some(made) = made
                {
                    self.pages.insert(i, (px, made));
                    self.keep_pages_near();
                    cx.invalidate();
                }
            }
            Msg::PagesInView(generation) => {
                if generation == self.generation {
                    let size = self.pages_seen.lock().unwrap_or_else(|e| e.into_inner()).px;
                    // Laid out at another width (the window resized):
                    // the page at the top stays there, as far into it.
                    if let Some(row) = self.page_row() {
                        if self.pages_row > 0.0 && (row - self.pages_row).abs() > 0.01 {
                            let y = f32::from(self.text_scroll.offset().y) * row / self.pages_row;
                            self.text_scroll.set_offset(cx, point(px(0.0), px(y.round())));
                        }
                        self.pages_row = row;
                    }
                    // (Laid out for the first time: at the page it was at.)
                    match std::mem::take(&mut self.pages_start) {
                        0 => {}
                        page => self.go_to_page(page, cx),
                    }
                    // Pages there are none of yet come at once; ones
                    // made for another size (the window is being
                    // resized, or the scale changed) once it settles.
                    self.want_pages(false);
                    cx.after(PAGES_SETTLE, Msg::PagesSettled(generation, size));
                    // (Laid out again if the column's width changed.)
                    cx.invalidate();
                }
            }
            Msg::PagesSettled(generation, px) => {
                if generation == self.generation && self.pages_seen.lock().unwrap_or_else(|e| e.into_inner()).px == px {
                    self.want_pages(true);
                }
            }
            Msg::TextIdle(reading) => {
                if READINGS.load(std::sync::atomic::Ordering::Relaxed) == reading {
                    olo_ocr::let_go();
                }
                return;
            }
            Msg::Poster(generation, made) => {
                if generation == self.generation && self.frame.is_none() {
                    self.frame = made;
                    cx.invalidate();
                }
            }
            Msg::Art(want, made) => {
                if self.art_making == Some(want) {
                    self.art_making = None;
                    if let Some(img) = made {
                        self.art = Some((want, img));
                    }
                    cx.invalidate();
                }
            }
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.active = cx.is_window_active();
        let content: Element = match (&self.failed, &self.body) {
            (Some(e), _) if self.reveal => {
                // The card and the button under it, centred together.
                let (item, e, path) = (self.item.clone(), e.clone(), self.item.path.clone());
                let card = canvas(move |g, b| card(g, b, &item, Some(&e), false)).w_full().h(px(card_height(true)));
                // (Asked of Tracker on a worker: a Tracker busy answering
                // held the window still until it did, up to three seconds.)
                let show = olo_kit::widgets::Button::new("Show in Tracker").on_click(move |_, _| {
                    let path = path.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = olo_kit::tracker::open(&path) {
                            tracing::warn!("showing {} in Tracker: {e}", path.display());
                            let mut reason = e.to_string();
                            if e.kind() == std::io::ErrorKind::NotFound && reason == "Tracker isn’t installed" {
                                reason = olo_kit::tr!("{} isn’t installed", "Tracker");
                            }
                            let _ = olo_kit::widgets::open_app_alert(
                                "Show in Tracker",
                                "warning",
                                &olo_kit::tr!("Tracker couldn’t be asked to show “{}”: {}", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), reason),
                                &["OK"],
                                |_| {},
                            );
                        }
                    });
                });
                // (Centred as they're seen, art to button: the icon's
                // headroom under the button too.)
                div()
                    .size_full()
                    .bg(style::c(theme::palette().panel_background))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .pb(px(CARD_HEADROOM))
                    .child(card)
                    .child(div().mt(px(m::SPACING)).child(show))
                    .into_any_element()
            }
            (Some(e), _) => {
                let (item, e) = (self.item.clone(), e.clone());
                canvas(move |g, b| card(g, b, &item, Some(&e), false)).size_full().into_any_element()
            }
            (None, None) => {
                let (item, spinning) = (self.item.clone(), self.started.elapsed() > SLOW);
                canvas(move |g, b| card(g, b, &item, None, spinning)).size_full().into_any_element()
            }
            (None, Some(Body::Image { .. })) => self.image.element(),
            (None, Some(Body::Pages { every: true, .. })) => match self.one_page {
                Some(page) => self.one_page_view(page, cx),
                None => self.pages_view(cx),
            },
            (None, Some(Body::Pages { .. })) if self.first_page => self.image.element(),
            (None, Some(Body::Card { .. } | Body::Pages { .. })) => {
                let item = self.item.clone();
                canvas(move |g, b| card(g, b, &item, None, false)).size_full().into_any_element()
            }
            (None, Some(Body::Text(_))) => {
                let text = self.text_view(cx);
                match self.find_bar(cx) {
                    Some(bar) => div().size_full().flex().flex_col().child(bar).child(div().flex_1().min_h(px(0.0)).child(text)).into_any_element(),
                    None => text,
                }
            }
            (None, Some(Body::Listing { .. })) => self.listing(cx),
            (None, Some(Body::Font { .. })) => self.font_view(cx),
            (None, Some(Body::Media(_))) => self.media_view(cx),
            (None, Some(Body::Rich { .. })) => match self.find_bar(cx) {
                Some(bar) => div().size_full().flex().flex_col().child(bar).child(div().flex_1().min_h(px(0.0)).child(&self.rich)).into_any_element(),
                None => self.rich.element(),
            },
            (None, Some(Body::Table { .. })) => self.table_view(cx),
        };
        div().size_full().relative().child(content).into_any_element()
    }
}

/// A text's gutter (its line numbers, and the room either side of
/// them) and its face's advance, one width for every character, for
/// `lines` lines at `size`.
fn text_columns(lines: usize, size: f32) -> (f32, f32) {
    let digits = lines.max(1).to_string().len();
    let advance = style::text_width_app("0000000000", size, &style::mono_font(FontWeight::NORMAL)) / 10.0;
    ((digits as f32 * advance + 2.0 * GUTTER_PAD).ceil(), advance)
}

/// The room round and between the pages of a document shown whole.
const PAGE_GAP: f32 = 12.0;
/// How long the pages' size stays the same before they are made again
/// for it (a window being resized shows the ones it has, stretched).
const PAGES_SETTLE: Duration = Duration::from_millis(160);

/// What the painting of a document's pages last saw: the pages in view
/// (`first..last`), the column's width in points, and a page's size in
/// device pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct PagesSeen {
    first: usize,
    last: usize,
    width: f32,
    px: (u32, u32),
}
/// Pages kept made either side of those in view.
const PAGES_NEAR: usize = 2;

impl PreviewView {
    // ---- every page of a document (a presentation's slides) ------------------

    /// Asks for the pages in view (and one either side) that aren't made
    /// or asked for yet, at the size they show at; `again`: those made
    /// for another size too.
    fn want_pages(&mut self, again: bool) {
        let Some(Body::Pages { pages, want, px, every: true, .. }) = &self.body else { return };
        let seen = *self.pages_seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.px.0 == 0 || seen.px.1 == 0 {
            return;
        }
        px.store((seen.px.0 as u64) << 32 | seen.px.1 as u64, Ordering::Relaxed);
        for i in seen.first.saturating_sub(1)..(seen.last + 1).min(pages.len()) {
            let have = self.pages.get(&i).map(|p| p.0);
            let asked = self.pages_asked.get(&i).copied();
            let wanted = match (have, asked) {
                (None, None) => true,
                _ => again && have != Some(seen.px) && asked != Some(seen.px),
            };
            if wanted {
                self.pages_asked.insert(i, seen.px);
                let _ = want.send(i);
            }
        }
        self.keep_pages_near();
    }

    /// Lets go of the pages far from those in view (a slide made is
    /// megabytes): asked for again if they come back into view.
    fn keep_pages_near(&mut self) {
        let seen = *self.pages_seen.lock().unwrap_or_else(|e| e.into_inner());
        let near = |i: &usize| *i + PAGES_NEAR >= seen.first && *i <= seen.last + PAGES_NEAR;
        self.pages.retain(|i, _| near(i));
        self.pages_asked.retain(|i, _| near(i));
    }

    /// How tall a page and the gap under it are, in points, in the
    /// column as last painted (`None` before that).
    fn page_row(&self) -> Option<f32> {
        let Some(Body::Pages { page_size, every: true, .. }) = &self.body else { return None };
        let width = self.pages_seen.lock().unwrap_or_else(|e| e.into_inner()).width;
        (width > 1.0).then(|| ((width - 2.0 * PAGE_GAP).max(120.0) * page_size.1.max(1.0) / page_size.0.max(1.0)).round() + PAGE_GAP)
    }

    /// How many pages the document shown whole has, and which is at the
    /// top of the view now (from where it's scrolled to: a page scrolled
    /// to, its gap at the view's top, is that one; offsets are whole
    /// device pixels, the half is for that).
    pub fn pages_shown(&self) -> Option<(usize, usize)> {
        let Some(Body::Pages { pages, every: true, .. }) = &self.body else { return None };
        let at = self.one_page.unwrap_or_else(|| self.page_row().map_or(0, |row| ((-f32::from(self.text_scroll.offset().y) + 0.5) / row).floor().max(0.0) as usize));
        Some((pages.len(), at.min(pages.len().saturating_sub(1))))
    }

    /// What can't be shown has a Show in Tracker button under it, for
    /// what's to be done with it there (Viewer: a damaged picture had
    /// only the menus' way out; Opus's look, 2026-11-28).
    pub fn offer_reveal(&mut self) {
        self.reveal = true;
    }

    /// Shows page `page` first, if what it loads is a document whose
    /// every page shows (where it was before an upgrade in place).
    pub fn start_at_page(&mut self, page: usize) {
        self.pages_start = page;
    }

    /// Scrolls to page `to` (the Viewer's Next Page and Previous Page).
    pub fn go_to_page(&mut self, to: usize, cx: &mut Cx<Self>) {
        let Some(Body::Pages { pages, every: true, .. }) = &self.body else { return };
        let to = to.min(pages.len().saturating_sub(1));
        if let Some(page) = &mut self.one_page {
            *page = to;
            cx.invalidate();
            return;
        }
        let Some(row) = self.page_row() else { return };
        self.text_scroll.set_offset(cx, point(px(0.0), px(-(to as f32 * row))));
        cx.invalidate();
    }

    /// Shows a document's pages one at a time, whole and in the middle of
    /// black, as a slide show does (Viewer's Full Screen and
    /// Presentation), or one under another again, at the same page.
    pub fn show_one_page(&mut self, on: bool, cx: &mut Cx<Self>) {
        if on == self.one_page.is_some() {
            return;
        }
        let at = self.pages_shown().map_or(0, |(_, at)| at);
        self.one_page = on.then_some(at);
        self.go_to_page(at, cx);
        cx.invalidate();
    }

    /// Whether a document's pages show one at a time.
    pub fn one_page(&self) -> bool {
        self.one_page.is_some()
    }

    fn one_page_view(&mut self, i: usize, cx: &mut Cx<Self>) -> Element {
        let Some(Body::Pages { pages, page_size, words, .. }) = &self.body else { return div().into_any_element() };
        let (n, shape) = (pages.len(), (page_size.0.max(1.0), page_size.1.max(1.0)));
        let made = self.pages.get(&i).map(|p| p.1.clone());
        let words = words.get(i).cloned().unwrap_or_default();
        let (seen, tell, generation) = (self.pages_seen.clone(), cx.messenger(), self.generation);
        canvas(move |g, b| {
            style::fill_rect(g, b, olo_kit::black());
            let s = g.scale_factor();
            let k = (f32::from(b.size.width) / shape.0).min(f32::from(b.size.height) / shape.1);
            let to = |v: f32| (v * k * s).round().max(1.0);
            let at = style::snap_centred(g, b.center(), to(shape.0) / s, to(shape.1) / s);
            {
                let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
                let now = PagesSeen { first: i, last: i + 1, px: (to(shape.0) as u32, to(shape.1) as u32), ..*seen };
                if *seen != now {
                    *seen = now;
                    tell.send(Msg::PagesInView(generation));
                }
            }
            if let Some(image) = &made {
                let _ = g.paint_image(at, olo_kit::Corners::default(), image.clone(), 0, false);
            }
            let name = if words.is_empty() { format!("Page {} of {n}", i + 1) } else { format!("Page {} of {n}: {words}", i + 1) };
            agent::record(g, agent::Node { role: "Image", name: Some(name.into()), bounds: at, enabled: true, ..Default::default() });
        })
        .size_full()
        .into_any_element()
    }

    /// Which block of a formatted document is at the top of what shows:
    /// a heading in the upper half, else the one the top edge is in.
    pub fn block_in_view(&self, cx: &WindowCx) -> usize {
        self.rich.read(cx).block_in_view()
    }

    /// Every page, one under another, as wide as the view: those in view
    /// drawn (a page not made yet is its paper, blank), the rest neither
    /// made nor drawn; scrolled through.
    fn pages_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(Body::Pages { pages, page_size, words, .. }) = &self.body else { return div().into_any_element() };
        let (n, (pw, ph)) = (pages.len(), (page_size.0.max(1.0), page_size.1.max(1.0)));
        // (As wide as the column was last painted; a guess from the
        // window's width the first time, put right by that painting.)
        let column = Some(self.pages_seen.lock().unwrap_or_else(|e| e.into_inner()).width).filter(|w| *w > 1.0).unwrap_or_else(|| f32::from(cx.viewport_size().width) - olo_kit::widgets::SCROLL_BAR);
        let page_w = (column - 2.0 * PAGE_GAP).max(120.0);
        let page_h = (page_w * ph / pw).round();
        let row = page_h + PAGE_GAP;
        let made: HashMap<usize, Arc<RenderImage>> = self.pages.iter().map(|(i, p)| (*i, p.1.clone())).collect();
        let (seen, tell, generation) = (self.pages_seen.clone(), cx.messenger(), self.generation);
        let words: Arc<Vec<String>> = Arc::new(words.clone());
        let paint = canvas(move |g, b| {
            let p = theme::palette();
            let view = g.visible_bounds();
            // (What is painted is more than what shows: the scroll
            // view's band round it, painted once and moved as it's
            // scrolled. Its pages are the ones made.)
            let first = (f32::from(view.top() - b.top()) / row).floor().max(0.0) as usize;
            let last = ((f32::from(view.bottom() - b.top()) / row).ceil().max(0.0) as usize).min(n);
            // (What's in view and how big a page is in device pixels,
            // told once each time either changes: the view asks for
            // the pages then.)
            {
                let page = style::snap(g, Bounds::new(point(b.left() + px(PAGE_GAP), b.top() + px(PAGE_GAP)), size(px(page_w), px(page_h))));
                let k = g.scale_factor();
                let now = PagesSeen { first, last, width: f32::from(b.size.width), px: ((f32::from(page.size.width) * k).round() as u32, (f32::from(page.size.height) * k).round() as u32) };
                let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
                if *seen != now {
                    *seen = now;
                    tell.send(Msg::PagesInView(generation));
                }
            }
            for i in first..last {
                let at = style::snap(g, Bounds::new(point(b.left() + px(PAGE_GAP), b.top() + px(PAGE_GAP + i as f32 * row)), size(px(page_w), px(page_h))));
                style::fill_rect(g, at, olo_kit::white());
                if let Some(image) = made.get(&i) {
                    let _ = g.paint_image(at, olo_kit::Corners::default(), image.clone(), 0, false);
                }
                style::frame_rect(g, at, style::c(p.shadow).opacity(0.5));
                let page = olo_kit::tr!("Page {} of {}", i + 1, n);
                let name = match words.get(i).filter(|w| !w.is_empty()) {
                    Some(w) => olo_kit::tr!("{}: {}", page, w),
                    None => page,
                };
                agent::record(g, agent::Node { role: "Image", name: Some(name.into()), bounds: at, enabled: true, ..Default::default() });
            }
        })
        .w_full()
        .h(px(n as f32 * row + PAGE_GAP));
        let p = theme::palette();
        div().size_full().child(ScrollView::new(&self.text_scroll).border(false).background(p.panel_background).child(paint)).into_any_element()
    }

    // ---- the text's selection ----------------------------------------------

    /// Read the text in the picture shown, once it has been there a
    /// moment (where the recogniser's models are installed).
    fn read_text_soon(&mut self, cx: &mut Cx<Self>) {
        if olo_ocr::available() {
            cx.after(READ_TEXT_AFTER, Msg::ReadText(self.image.read(cx).generation()));
        }
    }

    /// It shows text that can be selected (a text, a formatted document).
    pub fn has_text(&self) -> bool {
        matches!(self.body, Some(Body::Text(_) | Body::Rich { .. }))
    }

    /// It shows a picture with text in it that was read (selected with
    /// the pointer and copied as a document's is).
    pub fn has_picture_text(&self, cx: &WindowCx) -> bool {
        matches!(self.body, Some(Body::Image { .. })) && self.image.read(cx).has_text()
    }

    pub fn has_text_selection(&self, cx: &WindowCx) -> bool {
        match &self.body {
            Some(Body::Rich { .. }) => self.rich.read(cx).has_selection(),
            Some(Body::Image { .. }) => self.image.read(cx).has_text_selection(),
            Some(Body::Text(_)) => self.text_sel.is_some_and(|(a, b)| a != b),
            _ => false,
        }
    }

    /// The text selected, as it's copied.
    pub fn selected_text(&self, cx: &WindowCx) -> String {
        match &self.body {
            Some(Body::Rich { .. }) => return self.rich.read(cx).selected_text(),
            Some(Body::Image { .. }) => return self.image.read(cx).selected_text(),
            Some(Body::Text(_)) => {}
            _ => return String::new(),
        }
        let (Some(rows), Some(sel)) = (&self.text, self.text_sel) else { return String::new() };
        let (a, b) = if sel.0 <= sel.1 { sel } else { (sel.1, sel.0) };
        let mut out = String::new();
        // (Only the lines there are: an empty file's first line was read.)
        for (i, line) in rows.lines.iter().enumerate().take(b.0.saturating_add(1)).skip(a.0) {
            let from = if i == a.0 { a.1.min(line.len()) } else { 0 };
            let to = if i == b.0 { b.1.min(line.len()) } else { line.len() };
            out.push_str(line.get(from..to.max(from)).unwrap_or(""));
            if i < b.0 {
                out.push('\n');
            }
        }
        out
    }

    pub fn copy(&self, cx: &WindowCx) {
        let text = self.selected_text(cx);
        if !text.is_empty() {
            olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text));
        }
    }

    pub fn select_all(&mut self, cx: &mut Cx<Self>) {
        match &self.body {
            Some(Body::Rich { .. }) => return self.rich.update(cx, |r, cx| r.select_all(cx)),
            Some(Body::Image { .. }) => return self.image.update(cx, |v, cx| v.select_all_text(cx)),
            Some(Body::Text(_)) => {}
            _ => return,
        }
        let Some(rows) = &self.text else { return };
        // (Nothing to select in a text of no lines.)
        let Some(last) = rows.lines.len().checked_sub(1) else { return };
        self.text_sel = Some(((0, 0), (last, rows.lines[last].len())));
        cx.invalidate();
    }

    // ---- find ----------------------------------------------------------------

    pub fn open_find(&mut self, cx: &mut Cx<Self>) {
        if !self.has_text() {
            return;
        }
        if let Some(f) = &self.find {
            f.update(cx, |f, cx| f.select_all_text(cx));
            f.focus(cx);
            return;
        }
        let field = text_field(cx, |f| f.name("Find in document").hint("Find"));
        cx.subscribe(&field, |v: &mut PreviewView, e: &TextFieldEvent, cx| match e {
            TextFieldEvent::Changed => {
                let Some(q) = v.find.as_ref().map(|f| f.read(cx).text().to_lowercase()) else { return };
                v.set_query(q, cx);
            }
            TextFieldEvent::Entered => v.find_step(cx.modifiers().shift, cx),
            _ => {}
        });
        field.focus(cx);
        self.find = Some(field);
        cx.invalidate();
    }

    pub fn close_find(&mut self, cx: &mut Cx<Self>) {
        // (Its field had the keyboard: it goes back to the window, whose
        // Escape is the next.)
        self.leave_find(cx);
        self.find = None;
        self.query.clear();
        self.text_matches = Arc::default();
        self.text_current = None;
        self.rich.update(cx, |r, cx| r.close_find(cx));
        cx.invalidate();
    }

    /// Something's found (Find Next can go to it).
    pub fn finding(&self, cx: &WindowCx) -> bool {
        match &self.body {
            Some(Body::Rich { .. }) => self.find.is_some() && self.rich.read(cx).found().0 > 0,
            Some(Body::Text(_)) => !self.text_matches.is_empty(),
            _ => false,
        }
    }

    fn set_query(&mut self, q: String, cx: &mut Cx<Self>) {
        if !self.has_text() {
            return;
        }
        self.search_id = self.search_id.wrapping_add(1);
        self.query = q.clone();
        if matches!(self.body, Some(Body::Rich { .. })) {
            self.rich.update(cx, |r, cx| r.set_query(q, cx));
            cx.invalidate();
            return;
        }
        self.text_current = None;
        self.text_matches = Arc::default();
        if let Some(rows) = self.text.clone()
            && !q.is_empty()
        {
            if rows.longest >= Columns::LONG {
                let search_id = self.search_id;
                cx.work(move || (Self::matches(&rows, &q), q), move |(found, q)| Msg::Matches(search_id, q, found));
            } else {
                self.set_matches(Self::matches(&rows, &q), cx);
            }
        }
        cx.invalidate();
    }

    fn matches(rows: &TextRows, q: &str) -> Vec<(usize, usize, usize)> {
        let mut found = Vec::new();
        for (i, line) in rows.lines.iter().enumerate() {
            find_ranges(line, q, |m| found.push((i, m.start, m.end)));
        }
        found
    }

    fn set_matches(&mut self, found: Vec<(usize, usize, usize)>, cx: &mut Cx<Self>) {
        self.text_matches = Arc::new(found);
        self.text_current = (!self.text_matches.is_empty()).then_some(0);
        self.show_text_match(cx);
    }

    pub fn find_step(&mut self, back: bool, cx: &mut Cx<Self>) {
        if !self.has_text() {
            return;
        }
        if matches!(self.body, Some(Body::Rich { .. })) {
            self.rich.update(cx, |r, cx| r.step(back, cx));
            cx.invalidate();
            return;
        }
        let n = self.text_matches.len();
        if n == 0 {
            return;
        }
        self.text_current = Some(match self.text_current {
            Some(c) if back => (c + n - 1) % n,
            Some(c) => (c + 1) % n,
            None => 0,
        });
        self.show_text_match(cx);
        cx.invalidate();
    }

    /// A text's match shown: selected, its line in the middle of the view.
    fn show_text_match(&mut self, cx: &mut Cx<Self>) {
        let Some(&(line, a, b)) = self.text_current.and_then(|c| self.text_matches.get(c)) else { return };
        self.text_sel = Some(((line, a), (line, b)));
        let view = self.text_scroll.bounds().size;
        let x = self.text_scroll.offset().x;
        if let Some(rows) = &self.text
            && let Some(text) = rows.lines.get(line)
        {
            // A match can cross several runs in a mixed-direction line.
            let spans = if let Some(columns) = rows.columns.get(&line) {
                let (_, advance) = text_columns(rows.lines.len(), self.text_size);
                self.text_width = self.text_width.max(columns.len as f32 * advance);
                rows.ranges(line, a..b, advance, self.text_size)
            } else {
                let shaped = Self::shape_text_line(text, self.text_size);
                self.text_width = self.text_width.max(f32::from(shaped.width));
                shaped.x_ranges(a..b)
            };
            if let (Some(first), Some(last)) = (spans.first(), spans.last()) {
                // The scroller includes the fixed gutter. Leave that much
                // room before the match so its first letter stays visible.
                let left = px(GUTTER_PAD) + first.start;
                let right = px(self.text_left) + last.end;
                self.text_scroll.reveal_across(cx, left, right);
            }
        }
        // Centre on a row. An even number of rows would otherwise put
        // half of the first one behind the Find bar.
        let row = self.row_height();
        let visible = (f32::from(view.height) / row).max(1.0);
        let first = (line as f32 - (visible - 1.0) / 2.0).round().max(0.0);
        self.text_scroll.set_offset_once_laid_out(cx, point(x, px(-first * row)));
    }

    fn find_bar(&self, cx: &mut Cx<Self>) -> Option<Element> {
        let field = self.find.as_ref()?;
        let (n, current, more) = match &self.body {
            Some(Body::Rich { .. }) => self.rich.read(cx).found(),
            Some(Body::Text(_)) => (self.text_matches.len(), self.text_current, false),
            _ => return None,
        };
        let said = if more && n == 0 && !self.query.is_empty() { olo_kit::words::tr("Searching…").to_owned() } else { olo_kit::widgets::find_said(&self.query, n, current, more.then(String::new)) };
        let step = cx.listener(|v: &mut PreviewView, back: &bool, cx| v.find_step(*back, cx));
        let close = cx.listener(|v: &mut PreviewView, _: &(), cx| v.close_find(cx));
        Some(olo_kit::widgets::find_bar(cx, field, said, n > 0, step, close))
    }

    /// A line shaped as the text view draws it.
    fn shape_text_line(text: &SharedString, size: f32) -> olo_kit::ShapedLine {
        let run = TextRun { len: text.len(), font: style::mono_font(FontWeight::NORMAL), color: olo_kit::black(), background_color: None, underline: None, strikethrough: None, size: None };
        olo_kit::thread_text_system().shape_line(text.clone(), px(size), &[run], None)
    }

    /// A long line that needs shaping stays whole. Only visit the matches
    /// that can leave a mark in the strip we paint.
    fn mark_shaped(line: &olo_kit::ShapedLine, strip: std::ops::Range<Pixels>, hits: &[(usize, usize, usize)], current: Option<usize>, mut paint: impl FnMut(std::ops::Range<Pixels>)) {
        if let Some(bidi) = line.bidi() {
            // A single visible strip can cover unrelated parts of the text.
            for (bytes, span) in bidi.visible_clusters(strip) {
                let k = hits.partition_point(|&(_, _, end)| end <= bytes.start);
                if Some(k) != current && hits.get(k).is_some_and(|&(_, start, _)| start < bytes.end) {
                    paint(span);
                }
            }
            return;
        }
        let Some(first) = line.index_for_x(strip.start) else { return };
        let last = line.index_for_x(strip.end).unwrap_or(line.len());
        // As in x_for_index, but keep the next glyph across consecutive
        // matches instead of looking for each edge from the start.
        let mut glyphs = line.runs.iter().flat_map(|r| &r.glyphs).peekable();
        let mut x = |byte| {
            while glyphs.peek().is_some_and(|g| g.index < byte) {
                glyphs.next();
            }
            glyphs.peek().map_or(line.width, |g| g.position.x)
        };
        let from = hits.partition_point(|&(_, _, end)| end <= first);
        for (k, &(_, a, z)) in hits.iter().enumerate().skip(from) {
            if a > last {
                break;
            }
            if Some(k) != current {
                paint(x(a)..x(z));
            }
        }
    }

    /// The place in the text under window point `at`, its rows' top
    /// left at `origin` (where they are in the window now).
    fn text_at(&self, origin: Point<Pixels>, at: Point<Pixels>) -> Option<TextAt> {
        if !matches!(self.body, Some(Body::Text(_))) {
            return None;
        }
        let rows = self.text.as_ref()?;
        let n = rows.lines.len();
        if n == 0 {
            return None;
        }
        let left = origin.x + px(self.text_left);
        let row = f32::from(at.y - origin.y) / self.row_height();
        if row < 0.0 {
            return Some((0, 0));
        }
        let row = row as usize;
        if row >= n {
            return Some((n - 1, rows.lines[n - 1].len()));
        }
        if at.x < self.text_scroll.bounds().left() + px(self.text_left - GUTTER_PAD) {
            return Some((row, 0));
        }
        let line = &rows.lines[row];
        let index = if let Some(columns) = rows.columns.get(&row) {
            let (_, advance) = text_columns(n, self.text_size);
            columns.byte(line, (f32::from(at.x - left) / advance - 0.5).ceil() as usize)
        } else {
            Self::shape_text_line(line, self.text_size).closest_index_for_x(at.x - left)
        };
        Some((row, index))
    }

    fn text_press(&mut self, e: &MouseDownEvent, cx: &mut Cx<Self>) {
        let Some(at) = self.text_at(cx.listener_bounds().origin, e.position) else { return };
        let Some(rows) = self.text.clone() else { return };
        let line = &rows.lines[at.0];
        match e.click_count {
            2 => {
                // The word: letters, digits and underscores.
                let indexed = rows.columns.get(&at.0).and_then(|row| row.long_words.iter().copied().find(|&(a, b)| a <= at.1 && at.1 <= b));
                let (a, b) = indexed.unwrap_or_else(|| {
                    let a = line[..at.1].char_indices().rev().take_while(|(_, c)| in_word(*c)).last().map_or(at.1, |(i, _)| i);
                    let b = line[at.1..].char_indices().find(|(_, c)| !in_word(*c)).map_or(line.len(), |(i, _)| at.1 + i);
                    (a, b)
                });
                self.text_sel = Some(((at.0, a), (at.0, b)));
            }
            n if n >= 3 => self.text_sel = Some(((at.0, 0), (at.0, line.len()))),
            _ => {
                self.text_sel = match self.text_sel {
                    Some((anchor, _)) if e.modifiers.shift => Some((anchor, at)),
                    _ => Some((at, at)),
                };
                self.text_drag = true;
            }
        }
        cx.invalidate();
    }

    fn text_moved(&mut self, e: &MouseMoveEvent, cx: &mut Cx<Self>) {
        if !self.text_drag || e.pressed_button != Some(MouseButton::Left) {
            self.text_drag = false;
            return;
        }
        if let (Some(at), Some((anchor, old))) = (self.text_at(cx.listener_bounds().origin, e.position), self.text_sel)
            && at != old
        {
            self.text_sel = Some((anchor, at));
            cx.invalidate();
        }
    }

    fn text_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(rows) = self.text.clone() else { return div().into_any_element() };
        let p = theme::palette();
        let (font_size, row_height) = (self.text_size, self.row_height());
        let longest = rows.longest;
        let (gutter, char_w) = text_columns(rows.lines.len(), font_size);
        // The first layout sets the limit for the first arrow keys.
        // Measure one screen of possible fallback glyphs. Painting uses
        // the same window's cache and measures later rows as they appear.
        if self.text_width == 0.0 {
            self.text_width = longest as f32 * char_w;
            let first = (-f32::from(self.text_scroll.offset().y) / row_height).floor() as usize;
            let count = (f32::from(cx.viewport_size().height) / row_height).ceil() as usize;
            for (i, line) in rows.lines.iter().enumerate().skip(first).take(count.saturating_add(1)) {
                if rows.columns.contains_key(&i) || line.is_ascii() {
                    continue;
                }
                self.text_width = self.text_width.max(f32::from(Self::shape_text_line(line, font_size).width));
            }
        }
        let line_width = (longest as f32 * char_w).max(self.text_width);
        let content_w = gutter + line_width + 2.0 * GUTTER_PAD;
        let tell = cx.messenger();
        let row_count = rows.lines.len();
        self.text_left = gutter + GUTTER_PAD;
        let (active, sel) = (self.active, self.text_sel.map(|s| if s.0 <= s.1 { s } else { (s.1, s.0) }));
        // What Find found, but the one shown (it's the selection).
        let (found, current) = (self.text_matches.clone(), self.text_current);
        let paint = canvas(move |g, b| {
            let p = theme::palette();
            // (Only the rows that show: drawn again as it's scrolled.)
            let view = g.visible_bounds();
            let font = style::mono_font(FontWeight::NORMAL);
            let first = ((f32::from(view.top() - b.top()) / row_height).floor().max(0.0)) as usize;
            let last = (((f32::from(view.bottom() - b.top())) / row_height).ceil().max(0.0) as usize).min(row_count);
            let left = b.left() + px(gutter + GUTTER_PAD);
            // Found, in view, behind its text.
            if !found.is_empty() {
                let ink = style::c(p.hue(olo_theme::Hue::Yellow)).opacity(0.45);
                for row in first..last {
                    let top = b.top() + px(row as f32 * row_height);
                    let mut paint = |span: std::ops::Range<Pixels>| style::fill_rect(g, Bounds::from_corners(point(left + span.start, top), point(left + span.end, top + px(row_height))), ink);
                    let line = &rows.lines[row];
                    if line.len() >= Columns::LONG && !rows.columns.contains_key(&row) {
                        let first = found.partition_point(|&(i, _, _)| i < row);
                        let last = found.partition_point(|&(i, _, _)| i <= row);
                        if first < last {
                            let shaped = Self::shape_text_line(line, font_size);
                            Self::mark_shaped(&shaped, view.left() - left..view.right() - left, &found[first..last], current.and_then(|i| i.checked_sub(first)), paint);
                        }
                        continue;
                    }
                    let visible = rows.visible(row, char_w, left, view);
                    let from = found.partition_point(|&(i, _, end)| (i, end) <= (row, visible.start));
                    for (k, &(i, a, z)) in found.iter().enumerate().skip(from) {
                        if i != row || a >= visible.end {
                            break;
                        }
                        if Some(k) != current {
                            for span in rows.ranges(i, a..z, char_w, font_size) {
                                paint(span);
                            }
                        }
                    }
                }
            }
            // The selection in view, behind its text (past a line's
            // end, a character's width: the line break goes with it).
            if let Some((a, z)) = sel {
                let ink = style::selection_behind(&p, active);
                for i in first.max(a.0)..last.min(z.0 + 1) {
                    let line = &rows.lines[i];
                    let from = if i == a.0 { a.1.min(line.len()) } else { 0 };
                    let to = if i == z.0 { z.1.min(line.len()) } else { line.len() };
                    let top = b.top() + px(i as f32 * row_height);
                    for span in rows.ranges(i, from..to, char_w, font_size) {
                        style::fill_rect(g, Bounds::from_corners(point(left + span.start, top), point(left + span.end, top + px(row_height))), ink);
                    }
                    if i < z.0 {
                        let end = left + rows.columns.get(&i).map_or_else(|| Self::shape_text_line(line, font_size).x_for_index(to), |columns| px(columns.len as f32 * char_w));
                        style::fill_rect(g, Bounds::from_corners(point(end, top), point(end + px(char_w), top + px(row_height))), ink);
                    }
                }
            }
            // The rows' glyphs in one place in the scene's order, not a
            // place found for each (half the time of drawing them).
            let widest = g.paint_layer(view, |g| {
                let mut widest = line_width;
                for i in first..last {
                    let cy = b.top() + px(i as f32 * row_height + row_height / 2.0);
                    let line = &rows.lines[i];
                    if line.is_empty() {
                        continue;
                    }
                    let visible = rows.visible(i, char_w, left, view);
                    if visible.is_empty() {
                        let width = px(rows.columns[&i].len as f32 * char_w);
                        let at = Bounds::new(point(left, cy - px(row_height / 2.0)), size(width, px(row_height)));
                        agent::record(g, agent::Node::label(line.clone(), at));
                        continue;
                    }
                    let text = if visible.len() == line.len() { line.clone() } else { SharedString::new(&line[visible.clone()]) };
                    let start = rows.columns.get(&i).map_or(0, |columns| columns.column(line, visible.start));
                    let runs = code_runs(&text, visible.start, rows.spans.get(i).map_or(&[][..], Vec::as_slice), &p, &font);
                    let mut at = style::label_runs(g, left + px(start as f32 * char_w), cy, Align::Left, text, font_size, &runs);
                    if let Some(columns) = rows.columns.get(&i) {
                        at.origin.x = left;
                        at.size.width = px(columns.len as f32 * char_w);
                    }
                    widest = widest.max(f32::from(at.size.width));
                    agent::record(g, agent::Node::label(line.clone(), at));
                }
                widest
            });
            // A fallback font can have a wider advance. Use rows already
            // shaped for display so a large file needs no extra layout pass.
            if widest > line_width + 0.5 {
                tell.send(Msg::TextWidth(rows.clone(), font_size, widest));
            }
        })
        .w(px(content_w))
        .h(px(row_count as f32 * row_height));
        let scroller = div()
            .id("ql-text-rows")
            .min_w_full()
            .w(px(content_w))
            .h(px(row_count as f32 * row_height))
            .cursor(olo_kit::CursorStyle::IBeam)
            .on_mouse_down(MouseButton::Left, cx.listener(|v: &mut PreviewView, e: &MouseDownEvent, cx| v.text_press(e, cx)))
            .on_mouse_move(cx.listener(|v: &mut PreviewView, e: &MouseMoveEvent, cx| v.text_moved(e, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|v: &mut PreviewView, _: &MouseUpEvent, _| v.text_drag = false))
            .child(paint);
        // The stage slides the rows without repainting them. Paint the
        // numbers above them, following only the vertical movement.
        let scroll = self.text_scroll.clone();
        let numbers = canvas(move |g, b| {
            let p = theme::palette();
            let font = style::mono_font(FontWeight::NORMAL);
            let dim = style::disabled_text(&p);
            let top = b.top() + style::snap_coord(g, scroll.visual_offset().y);
            let first = (f32::from(b.top() - top) / row_height).floor() as usize;
            let last = ((f32::from(b.bottom() - top) / row_height).ceil() as usize).min(row_count);
            let bottom = b.bottom().min(top + px(row_count as f32 * row_height));
            if bottom <= b.top() {
                return;
            }
            g.paint_quad(olo_kit::fill(Bounds::from_corners(b.origin, point(b.right(), bottom)), style::shade(&p, p.document_background, 1.04)));
            g.with_content_mask(Some(olo_kit::ContentMask { bounds: b }), |g| {
                for i in first..last {
                    let cy = top + px(i as f32 * row_height + row_height / 2.0);
                    style::label(g, b.right() - px(GUTTER_PAD), cy, Align::Right, (i + 1).to_string(), font_size, font.clone(), dim);
                }
            });
        })
        .watch_scroll(&self.text_scroll)
        .absolute()
        .top(px(0.0))
        .bottom(px(olo_kit::widgets::SCROLL_BAR))
        .left(px(0.0))
        .w(px(gutter));
        div().relative().size_full().child(ScrollView::new(&self.text_scroll).border(false).horizontal(true).background(p.document_background).child(scroller)).child(numbers).into_any_element()
    }

    fn listing(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(items) = self.items.clone() else { return div().into_any_element() };
        let mut size = Column::new("Size", 90.0).right().fits_title();
        size.min_width = size.width;
        let cols = vec![Column::new("Name", 360.0), size];
        let n = items.len();
        ColumnListView::new(cx, format!("ql-list-{}", self.generation), &self.list, cols, n, move |_: &PreviewView, cell: &mut Cell, g| {
            let it = &items[cell.row];
            match cell.column {
                0 => {
                    let ib = style::snap_centred(g, point(cell.bounds.left() + px(12.0), cell.bounds.center().y), 16.0, 16.0);
                    let kind = files::kind_for_name(&it.name, it.is_dir, it.mode);
                    icons::paint(g, ib, kind.icon());
                    let full = cell.bounds;
                    cell.bounds = Bounds::from_corners(point(full.left() + px(22.0), full.top()), full.bottom_right());
                    // (A name may hold a line break: a space here.)
                    cell.text(g, style::one_line(&it.name).into_owned());
                    cell.bounds = full;
                }
                _ => cell.text(g, if it.is_dir { "—".to_owned() } else { files::format_size(it.size) }),
            }
        })
        .fit_columns()
        // (Edge to edge under the window's title, and the keyboard the
        // window's: its arrows go through the files.)
        .border(false)
        .keyboard(false)
        .into_any_element()
    }

    fn font_view(&mut self, _: &mut Cx<Self>) -> Element {
        let Some(Body::Font { data, .. }) = &self.body else { return div().into_any_element() };
        if self.font.is_none() {
            let family = family_name(data).unwrap_or_else(|| self.item.name.clone());
            let _ = olo_kit::thread_text_system().add_fonts(vec![std::borrow::Cow::Owned(data.to_vec())]);
            self.font = Some(family.into());
        }
        let family = self.font.clone().expect("registered");
        let p = theme::palette();
        let ink = style::c(p.document_text);
        let samples: [(f32, &str); 6] = [
            (72.0, "Aa Bb Gg"),
            (28.0, "ABCDEFGHIJKLMNOPQRSTUVWXYZ"),
            (28.0, "abcdefghijklmnopqrstuvwxyz"),
            (28.0, "0123456789 &@?!%(){}[]"),
            (18.0, "The quick brown fox jumps over the lazy dog."),
            (12.0, "The quick brown fox jumps over the lazy dog. Pack my box with five dozen liquor jugs."),
        ];
        let mut col = div().flex().flex_col().px(px(2.0 * m::SPACING + 4.0)).py(px(m::SPACING * 2.0)).gap(px(10.0));
        let font = olo_kit::Font { family: family.clone(), ..style::ui_font(FontWeight::NORMAL) };
        for (size, text) in samples {
            col = col.child(div().font(font.clone()).text_size(px(size)).line_height(px((size * 1.3).ceil())).text_color(ink).child(text));
        }
        div().size_full().child(ScrollView::new(&self.text_scroll).border(false).background(p.document_background).child(col)).into_any_element()
    }

    fn table_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let Some(Body::Table { sheets, .. }) = &self.body else { return div().into_any_element() };
        // (A sheet named across lines, on one line: a line is shaped whole.)
        let names: Vec<String> = sheets.iter().map(|s| style::one_line(&s.0).into_owned()).collect();
        let rows = sheets.get(self.sheet).map(|s| s.1.clone());
        let (generation, sheet) = (self.generation, self.sheet);
        if let Some(rows) = rows {
            self.table.update(cx, |t, cx| t.show(rows, (generation, sheet), cx));
        }
        let table = self.table.element();
        if names.len() < 2 {
            return table;
        }
        // The sheets as tabs over the table (where each was drawn, for
        // the press that picks one).
        let shown = self.sheet;
        let hits: std::rc::Rc<std::cell::RefCell<Vec<Bounds<Pixels>>>> = Default::default();
        let drawn = hits.clone();
        let tabs = canvas(move |g, b| {
            drawn.borrow_mut().clear();
            let p = theme::palette();
            style::fill_rect(g, b, style::c(p.panel_background));
            let mut x = b.left() + px(m::SPACING);
            for (k, name) in names.iter().enumerate() {
                let w = f32::from(style::text_width(name.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL))) + 24.0;
                let br = Bounds::new(point(x, b.top() + px(3.0)), size(px(w), px(20.0)));
                drawn.borrow_mut().push(br);
                let selected = shown == k;
                if selected {
                    style::raised(g, br, &p);
                }
                let weight = if selected { FontWeight::BOLD } else { FontWeight::NORMAL };
                style::label(g, br.center().x, br.center().y, Align::Center, name.clone(), style::PLAIN_SIZE, style::ui_font(weight), style::c(p.panel_text));
                agent::record(g, agent::Node { role: "Tab", name: Some(name.clone().into()), bounds: br, enabled: true, clickable: true, selected: Some(selected), ..Default::default() });
                x += px(w + m::TIGHT);
            }
        })
        .size_full();
        let tab_bar = div().id("ql-sheets").h(px(26.0)).w_full().child(tabs).on_mouse_down(
            MouseButton::Left,
            cx.listener(move |v: &mut PreviewView, e: &MouseDownEvent, cx| {
                let picked = hits.borrow().iter().position(|b| b.contains(&e.position));
                if let Some(k) = picked
                    && v.sheet != k
                {
                    v.sheet = k;
                    v.table.update(cx, |t, _| t.reset());
                    cx.invalidate();
                }
            }),
        );
        div().size_full().flex().flex_col().child(tab_bar).child(div().flex_1().min_h_0().child(table)).into_any_element()
    }
}

/// A line of code's runs: its token classes' colours (byte ranges), the
/// rest the document's text colour.
fn code_runs(line: &str, start: usize, spans: &[(u32, u32, crate::text::Tok)], p: &olo_theme::Palette, font: &olo_kit::Font) -> Vec<TextRun> {
    let run = |len: usize, tok: crate::text::Tok| TextRun { len, font: font.clone(), color: style::c(p.syntax(tok)), background_color: None, underline: None, strikethrough: None, size: None };
    let mut out = Vec::new();
    let mut at = 0;
    let first = spans.partition_point(|&(_, to, _)| to as usize <= start);
    for &(a, b, tok) in &spans[first..] {
        let a = (a as usize).saturating_sub(start);
        if a >= line.len() {
            break;
        }
        let b = (b as usize).saturating_sub(start).min(line.len());
        if a > at && line.is_char_boundary(at) && line.is_char_boundary(a) {
            out.push(run(a - at, crate::text::Tok::Plain));
            at = a;
        }
        if a >= at && a < b && line.is_char_boundary(a) && line.is_char_boundary(b) {
            out.push(run(b - a, tok));
            at = b;
        }
    }
    if at < line.len() {
        out.push(run(line.len() - at, crate::text::Tok::Plain));
    }
    out
}

/// A font file's family, as the text system will know it.
fn family_name(data: &[u8]) -> Option<String> {
    let face = ttf_parser::Face::parse(data, 0).ok()?;
    let names = face.names();
    let find = |id: u16| names.into_iter().filter(|n| n.name_id == id && n.is_unicode()).find_map(|n| n.to_string());
    find(ttf_parser::name_id::TYPOGRAPHIC_FAMILY).or_else(|| find(ttf_parser::name_id::FAMILY))
}

/// What the transport drives: a sound or a video.
trait Transport {
    fn toggle(&self);
    fn seek(&self, secs: f64);
    fn position(&self) -> f64;
    fn duration(&self) -> f64;
    fn playing(&self) -> bool;
    fn error(&self) -> Option<String>;
    fn rate(&self) -> f64;
}

impl Transport for audio::Player {
    fn toggle(&self) {
        audio::Player::toggle(self)
    }
    fn seek(&self, secs: f64) {
        audio::Player::seek(self, secs)
    }
    fn position(&self) -> f64 {
        self.state.position_ms.load(Ordering::Relaxed) as f64 / 1000.0
    }
    fn duration(&self) -> f64 {
        self.state.duration_ms.load(Ordering::Relaxed) as f64 / 1000.0
    }
    fn playing(&self) -> bool {
        self.state.playing.load(Ordering::Relaxed)
    }
    fn error(&self) -> Option<String> {
        self.state.error.lock().unwrap().clone()
    }
    fn rate(&self) -> f64 {
        audio::Player::rate(self)
    }
}

impl Transport for video::Video {
    fn toggle(&self) {
        video::Video::toggle(self)
    }
    fn seek(&self, secs: f64) {
        video::Video::seek(self, secs)
    }
    fn position(&self) -> f64 {
        video::Video::position(self)
    }
    fn duration(&self) -> f64 {
        video::Video::duration(self)
    }
    fn playing(&self) -> bool {
        video::Video::playing(self)
    }
    fn error(&self) -> Option<String> {
        video::Video::error(self)
    }
    fn rate(&self) -> f64 {
        video::Video::rate(self)
    }
}

/// A speed as said: "1×", "0.25×", "1.5×".
pub fn speed_label(rate: f64) -> String {
    let s = format!("{rate:.2}");
    format!("{}×", s.trim_end_matches('0').trim_end_matches('.'))
}

/// The speeds as menu items (commands "speed-1.5"), `current` checked:
/// the transport's speed button's menu, and the Viewer's View ▸ Playback
/// Speed.
pub fn speed_items(mut menu: olo_kit::Menu, current: f64) -> olo_kit::Menu {
    for r in PreviewView::SPEEDS {
        let label = if r == 1.0 { olo_kit::words::tr("1× (Normal)").to_owned() } else { speed_label(r) };
        menu = menu.item(label, format!("speed-{r}")).checked((current - r).abs() < 1e-6);
    }
    menu
}

/// The speed a command of [`speed_items`]' asks for.
pub fn speed_command(command: &str) -> Option<f64> {
    command.strip_prefix("speed-")?.parse().ok().filter(|r: &f64| (audio::MIN_RATE..=audio::MAX_RATE).contains(r))
}

/// `>` a speed faster (1), `<` slower (-1), as YouTube's keys: Shift
/// and the key only.
pub fn speed_key(k: &olo_kit::Keystroke) -> Option<i32> {
    let m = &k.modifiers;
    if m.control || m.alt || m.platform || m.function {
        return None;
    }
    match k.key.as_str() {
        ">" => Some(1),
        "<" => Some(-1),
        "." if m.shift => Some(1),
        "," if m.shift => Some(-1),
        _ => None,
    }
}

/// Where the transport's parts are, as drawn.
#[derive(Clone, Copy, Default)]
struct TransportAt {
    button: Bounds<Pixels>,
    bar: Bounds<Pixels>,
    /// Its speed's button (Playback Speed).
    speed: Bounds<Pixels>,
}

/// The speed button's width: room for the longest, "0.25×".
const SPEED_W: f32 = 44.0;

/// How long until the time a transport shows changes, playing from
/// `position` (seconds) at `rate`: it's written in whole seconds,
/// rounded, so at the next half second of the media, sooner played
/// faster (and a little after, to be past it when looked at).
fn until_time_changes(position: f64, rate: f64) -> Duration {
    let into = (position + 0.5).rem_euclid(1.0);
    Duration::from_secs_f64(((1.0 - into) / rate.max(0.05)).max(0.0) + 0.01)
}

/// The room the transport's two times take, the gaps beside them
/// included: the time played after the button, and the time left before
/// the speed. By the widest each gets (the whole length, in a face
/// whose digits are one width), and never less than a short one's.
fn time_room(duration: f64, width: impl Fn(String) -> f32) -> (f32, f32) {
    const GAP: f32 = 8.0;
    let whole = media::format_duration(duration);
    let played = (GAP + width(whole.clone()) + GAP).ceil().max(52.0);
    let left = (width(format!("-{whole}")) + GAP).ceil().max(52.0);
    (played, left)
}

/// Play/pause, elapsed time, a seek bar and the time left, centred on
/// `y` between `x` and `right`.
#[allow(clippy::too_many_arguments)]
fn paint_transport(g: &mut Painter, x: Pixels, right: Pixels, y: Pixels, t: &dyn Transport, duration: Option<f64>, pressed: bool, trim: Option<(f64, f64)>, chapters: &[(f64, String)]) -> TransportAt {
    let p = theme::palette();
    let dim = style::disabled_text(&p);
    if let Some(e) = t.error() {
        let e = olo_kit::words::of_said(&e);
        let ink = style::failure_ink(&p, p.panel_background);
        let at = style::label_fit(g, x, y, Align::Left, e.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, right - x);
        agent::record(g, agent::Node::label(e, at));
        return TransportAt::default();
    }
    let br = style::snap_centred(g, point(x + px(13.0), y), 26.0, 22.0);
    let playing = t.playing();
    style::raised(g, br, &p);
    if pressed {
        style::sunken(g, br, &p, false);
    }
    let ink = style::c(p.control_text);
    let c = br.center();
    if playing {
        for dx in [-3.5, 2.5] {
            g.paint_quad(olo_kit::fill(style::snap_centred(g, point(c.x + px(dx), c.y), 3.0, 10.0), ink));
        }
    } else {
        let mut path = PathBuilder::fill();
        path.move_to(point(c.x - px(3.5), c.y - px(5.5)));
        path.line_to(point(c.x + px(5.5), c.y));
        path.line_to(point(c.x - px(3.5), c.y + px(5.5)));
        path.close();
        if let Ok(path) = path.build() {
            g.paint_path(path, ink);
        }
    }
    agent::record(g, agent::Node::button(olo_kit::words::tr(if playing { "Pause" } else { "Play" }), br));
    // Its speed, at the right end: a button showing it, its menu the
    // speeds.
    let rate = t.rate();
    let sr = style::snap_centred(g, point(right - px(SPEED_W / 2.0), y), SPEED_W, 22.0);
    style::raised(g, sr, &p);
    let said = speed_label(rate);
    style::label(g, sr.center().x, y, Align::Center, said.clone(), 11.0, style::ui_font(FontWeight::NORMAL), ink);
    agent::record(
        g,
        agent::Node { role: "Button", name: Some(olo_kit::words::tr("Playback Speed").into()), value: Some(said.into()), bounds: sr, enabled: true, clickable: true, ..Default::default() },
    );
    let right = sr.left() - px(8.0);
    let pos = t.position();
    let dur = duration.unwrap_or_else(|| t.duration()).max(0.001);
    let font = style::mono_font(FontWeight::NORMAL);
    style::label(g, br.right() + px(8.0), y, Align::Left, media::format_duration(pos), 11.0, font.clone(), dim);
    style::label(g, right, y, Align::Right, format!("-{}", media::format_duration((dur - pos).max(0.0))), 11.0, font.clone(), dim);
    // The bar between the two times, each given the room of its widest:
    // the whole length's digits (the time left has a minus too), so the
    // bar keeps its place as they count. (At a fixed 52 points an hour's
    // "2:21:59" ran under the bar's start: Ben's 2:45:18 video.)
    let (played, left) = time_room(dur, |text| f32::from(style::text_width(text, 11.0, font.clone())));
    let bar = style::snap(g, Bounds::from_corners(point(br.right() + px(played), y - px(3.0)), point(right - px(left), y + px(3.0))));
    style::sunken(g, Bounds::from_corners(bar.origin - point(px(1.0), px(1.0)), bar.bottom_right() + point(px(1.0), px(1.0))), &p, false);
    g.paint_quad(olo_kit::fill(bar, style::c(p.document_background)));
    let frac = (pos / dur).clamp(0.0, 1.0) as f32;
    g.paint_quad(olo_kit::fill(Bounds::new(bar.origin, size(bar.size.width * frac, bar.size.height)), style::c(p.keyboard_navigation)));
    // Chapters: a tick where each starts, a little past the bar's edges
    // (agents have them in the Go menu, and the one playing in the
    // position's value).
    for (at, _) in chapters {
        let x = bar.left() + bar.size.width * (*at / dur).clamp(0.0, 1.0) as f32;
        g.paint_quad(olo_kit::fill(style::snap_centred(g, point(x, bar.center().y), 1.0, 12.0), style::c(p.control_text)));
    }
    // Trimming: what's cut dimmed, a handle at each end of what's kept.
    if let Some((from, to)) = trim {
        let at = |s: f64| bar.left() + bar.size.width * (s / dur).clamp(0.0, 1.0) as f32;
        let (a, b) = (at(from), at(to));
        let scrim = style::c(p.scrim);
        g.paint_quad(olo_kit::fill(Bounds::from_corners(bar.origin, point(a, bar.bottom())), scrim));
        g.paint_quad(olo_kit::fill(Bounds::from_corners(point(b, bar.top()), bar.bottom_right()), scrim));
        for (x, name, s) in [(a, "Trim Start", from), (b, "Trim End", to)] {
            let h = style::snap_centred(g, point(x, bar.center().y), 6.0, 18.0);
            g.paint_quad(olo_kit::fill(h, style::c(p.frame_focused[0])));
            g.paint_quad(olo_kit::fill(h.dilate(px(-1.0)), style::c(p.tab_focused)));
            agent::record(
                g,
                agent::Node {
                    role: "Slider",
                    name: Some(olo_kit::words::tr(name).into()),
                    value: Some(media::format_duration(s).into()),
                    bounds: h,
                    enabled: true,
                    clickable: true,
                    ..Default::default()
                },
            );
        }
    }
    // (While trimming, the bar is the trim's: its two handles say it.)
    if trim.is_none() {
        agent::record(
            g,
            agent::Node {
                role: "Slider",
                name: Some(olo_kit::words::tr("Position").into()),
                value: Some(match chapters.iter().rev().find(|(at, _)| *at <= pos + 0.05) {
                    Some((_, title)) => format!("{} — {title}", media::format_duration(pos)).into(),
                    None => media::format_duration(pos).into(),
                }),
                bounds: bar,
                enabled: true,
                clickable: true,
                ..Default::default()
            },
        );
    }
    TransportAt { button: br, bar, speed: sr }
}

impl PreviewView {
    fn media_view(&mut self, cx: &mut Cx<Self>) -> Element {
        let md = match &self.body {
            Some(Body::Media(md)) => md.clone(),
            _ => return div().into_any_element(),
        };
        let s = cx.scale_factor();
        self.fullscreen = cx.is_fullscreen();
        // The video's next frame, and when the one after is due.
        let mut next_due = None;
        if let Some(v) = &self.video {
            // What decodes it, once the worker says (or after a change).
            let decoding = Some(v.decoding()).filter(|d| !d.is_empty());
            if decoding != self.decoding_said {
                self.decoding_said = decoding;
                cx.emit(PreviewEvent::Decoding);
            }
            let (frame, next) = v.tick_picture();
            if v.is_hdr() != self.video_hdr {
                self.video_hdr = !self.video_hdr;
                cx.emit(PreviewEvent::Gamut);
            }
            // As decoded: the GPU makes RGB of it (no picture made here).
            let frame = match frame {
                Some(video::Picture::Yuv(f)) => {
                    let was = if self.yuv_frame.is_some() { Some(olo_kit::Gamut::Srgb) } else { self.frame.as_ref().map(|f| f.gamut()) };
                    self.frame = None;
                    self.yuv_frame = Some(f);
                    if was != Some(olo_kit::Gamut::Srgb) {
                        cx.emit(PreviewEvent::Gamut);
                    }
                    None
                }
                other => other,
            };
            if let Some(pic) = frame {
                self.yuv_frame = None;
                let gamut = if pic.p3() { olo_kit::Gamut::DisplayP3 } else { olo_kit::Gamut::Srgb };
                let img = match pic {
                    video::Picture::Bgra { size: [w, h], data, .. } => {
                        image::RgbaImage::from_raw(w as u32, h as u32, (*data).clone()).map(|img| RenderImage::new([image::Frame::new(img)]).with_gamut(gamut))
                    }
                    video::Picture::Rgba(b) => {
                        image::RgbaImage::from_raw(b.size[0] as u32, b.size[1] as u32, b.to_bgra_unmultiplied()).map(|img| RenderImage::new([image::Frame::new(img)]).with_gamut(gamut))
                    }
                    // (HDR10's, for a window drawing in it.)
                    video::Picture::Deep { size: [w, h], data } => Some(RenderImage::deep(w as u32, h as u32, &data, olo_kit::Gamut::Hdr10)),
                    video::Picture::Yuv(_) => None,
                };
                if let Some(img) = img {
                    let was = self.frame.as_ref().map(|f| f.gamut());
                    let now = img.gamut();
                    self.frame = Some(Arc::new(img));
                    if was != Some(now) {
                        cx.emit(PreviewEvent::Gamut);
                    }
                }
            }
            next_due = next;
            cx.emit(PreviewEvent::Played);
        }
        if let Some(d) = next_due {
            // Drawn again when the next picture is due, and when the time
            // shown changes, whichever is first: a screen recording's
            // still stretch is one picture many seconds long, and drawn
            // only at its pictures the time and the bar stood still
            // through it and then jumped (Ben's 2:45:18 recording: "the
            // timeline has just gone nuts"). The time is written in
            // whole seconds, rounded: it changes at each half.
            let d = match &self.video {
                Some(v) if Transport::playing(v) => d.min(until_time_changes(Transport::position(v), Transport::rate(v))),
                _ => d,
            };
            self.tick_in(d, cx);
        }
        // Stopped (played to its end) or started as the clock ticked here:
        // whoever shows it is told (its window keeps the screen awake
        // while it plays).
        if self.playing_video() != self.video_played {
            self.video_played = !self.video_played;
            cx.emit(PreviewEvent::Playing);
        }
        // (A sound still opening is drawn again too: it says it's playing
        // only once its first sound is sent, after this was drawn.)
        let playing = self.player.as_ref().is_some_and(|p| Transport::playing(p) || p.opening()) || self.video.as_ref().is_some_and(Transport::playing);
        if playing && self.video.is_none() {
            self.tick_in(Duration::from_millis(100), cx);
        }
        // Cover art (audio) at its device size.
        let art = match (&md.picture, md.video) {
            (Some(pic), false) => {
                let side = ART * s;
                let want = (side.round() as u32, (side * pic.size[1] as f32 / pic.size[0].max(1) as f32).round() as u32);
                let pic = pic.clone();
                self.art(&pic, want, cx)
            }
            _ => None,
        };
        let paint = cx.canvas(move |v: &PreviewView, g, r| v.transport_at.set(v.paint_media(r, &md, art.as_ref(), g))).size_full();
        div()
            .id("ql-media")
            .size_full()
            .child(paint)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v: &mut PreviewView, e: &MouseDownEvent, cx| {
                    let t = v.transport_at.get();
                    // Its speed: the speeds, the one playing over the
                    // button (a menu field's way).
                    if t.speed.contains(&e.position) {
                        let current = PreviewView::SPEEDS.iter().position(|&r| (r - v.rate).abs() < 1e-6).unwrap_or(3);
                        let me = cx.view_ref();
                        olo_kit::menu::popup_over(cx, speed_items(olo_kit::Menu::new("Playback Speed"), v.rate), t.speed, current, move |command, cx| {
                            if let Some(rate) = speed_command(command) {
                                me.update(cx, move |v, cx| v.set_playback_rate(rate, cx));
                            }
                        });
                        cx.stop_propagation();
                        return;
                    }
                    let transport: Option<&dyn Transport> = match (&v.video, &v.player) {
                        (Some(vid), _) => Some(vid),
                        (None, Some(p)) => Some(p),
                        _ => None,
                    };
                    let Some(transport) = transport else { return };
                    // Trimming: a press on (or by) a handle takes it.
                    if let Some((from, to)) = v.trim {
                        let dur = v.body.as_ref().and_then(|b| if let Body::Media(md) = b { md.duration } else { None }).unwrap_or_else(|| transport.duration()).max(0.001);
                        let x = |s: f64| t.bar.left() + t.bar.size.width * (s / dur).clamp(0.0, 1.0) as f32;
                        let near = |s: f64| (e.position.x - x(s)).abs() < px(8.0) && (e.position.y - t.bar.center().y).abs() < px(14.0);
                        if near(to) || near(from) {
                            v.trim_drag = Some(near(to) && (!near(from) || (e.position.x - x(to)).abs() < (e.position.x - x(from)).abs()));
                            cx.invalidate();
                            return;
                        }
                    }
                    if t.button.contains(&e.position) {
                        transport.toggle();
                    } else if Bounds::from_corners(t.bar.origin - point(px(0.0), px(6.0)), t.bar.bottom_right() + point(px(0.0), px(6.0))).contains(&e.position) {
                        let f = (f32::from(e.position.x - t.bar.left()) / f32::from(t.bar.size.width).max(1.0)).clamp(0.0, 1.0) as f64;
                        let dur = v.body.as_ref().and_then(|b| if let Body::Media(md) = b { md.duration } else { None }).unwrap_or_else(|| transport.duration());
                        transport.seek(f * dur);
                    } else if v.video.is_some() && (t.button.size.width == px(0.0) || e.position.y < t.button.top()) {
                        // A click on the picture plays or pauses (full
                        // screen, with the transport hidden, anywhere).
                        transport.toggle();
                    } else {
                        return;
                    }
                    cx.invalidate();
                }),
            )
            .on_mouse_move(cx.listener(move |v: &mut PreviewView, e: &MouseMoveEvent, cx| {
                // Full screen, a video's transport shows as the pointer moves.
                if cx.is_fullscreen() && v.video.is_some() {
                    v.show_controls(cx);
                }
                if e.pressed_button != Some(MouseButton::Left) {
                    v.trim_drag = None;
                    return;
                }
                let t = v.transport_at.get();
                // A handle dragged: that end of what's kept, the picture
                // there shown.
                if let (Some(end), Some((from, to)), Some(vid)) = (v.trim_drag, v.trim, &v.video) {
                    let dur = v.duration().unwrap_or_default().max(0.0);
                    let f = (f32::from(e.position.x - t.bar.left()) / f32::from(t.bar.size.width).max(1.0)).clamp(0.0, 1.0) as f64;
                    let s = f * dur;
                    let at = if end { s.max(from + 0.1).min(dur) } else { s.min(to - 0.1).max(0.0) };
                    v.trim = Some(if end { (from, at) } else { (at, to) });
                    Transport::seek(vid, at);
                    cx.invalidate();
                    return;
                }
                if t.bar.size.width > px(0.0) && t.bar.left() <= e.position.x && e.position.x <= t.bar.right() && (e.position.y - t.bar.center().y).abs() < px(12.0) {
                    let transport: Option<&dyn Transport> = match (&v.video, &v.player) {
                        (Some(vid), _) => Some(vid),
                        (None, Some(p)) => Some(p),
                        _ => None,
                    };
                    if let Some(transport) = transport {
                        let f = (f32::from(e.position.x - t.bar.left()) / f32::from(t.bar.size.width).max(1.0)).clamp(0.0, 1.0) as f64;
                        transport.seek(f * transport.duration());
                        cx.invalidate();
                    }
                }
            }))
            .into_any_element()
    }
}

impl PreviewView {
    /// Draws sound or video in `r`: where its transport went.
    fn paint_media(&self, r: Bounds<Pixels>, md: &media::Media, art: Option<&Arc<RenderImage>>, g: &mut Painter) -> TransportAt {
        let p = theme::palette();
        g.paint_quad(olo_kit::fill(r, style::c(p.panel_background)));
        let ink = style::c(p.panel_text);
        let dim = style::disabled_text(&p);
        let mut placed = TransportAt::default();
        if md.video {
            // Full screen: the picture is all there is, the transport over
            // it while the pointer moves (or it's paused).
            let full = self.fullscreen;
            let info_h = if full { 0.0 } else { VIDEO_INFO + if self.video.is_some() { TRANSPORT } else { 0.0 } };
            let area = Bounds::from_corners(r.origin, point(r.right(), r.bottom() - px(info_h)));
            let strip = (full && self.video.is_some() && self.controls_showing()).then(|| Bounds::from_corners(point(r.left(), r.bottom() - px(TRANSPORT + 2.0 * m::SPACING)), r.bottom_right()));
            g.paint_quad(olo_kit::fill(area, olo_kit::black()));
            // The frame showing: as decoded (the GPU makes RGB of it), or
            // a picture; its size in pixels either way.
            enum Shown {
                Yuv(Arc<olo_kit::YuvFrame>),
                Image(Arc<RenderImage>),
            }
            let shown = match (&self.yuv_frame, &self.frame) {
                (Some(f), _) => Some((Shown::Yuv(f.clone()), (f.width, f.height))),
                (None, Some(img)) => {
                    let sz = img.size(0);
                    Some((Shown::Image(img.clone()), (sz.width.0 as u32, sz.height.0 as u32)))
                }
                (None, None) => None,
            };
            match shown {
                Some((shown, (pw, ph))) => {
                    let s = g.scale_factor();
                    let (iw, ih) = (pw as f32 / s, ph as f32 / s);
                    let (kw, kh) = (f32::from(area.size.width) / iw, f32::from(area.size.height) / ih);
                    let k = match self.video_zoom {
                        // At most a frame pixel a device pixel (full
                        // screen: as big as fits).
                        VideoZoom::Actual if !full => kw.min(kh).min(1.0),
                        VideoZoom::Actual | VideoZoom::Fit => kw.min(kh),
                        VideoZoom::Fill => kw.max(kh),
                    };
                    let ib = style::snap(g, Bounds::centered_at(area.center(), size(px(iw * k), px(ih * k))));
                    // A crop drag belongs to the picture. Leave the controls
                    // over it available for playback.
                    let visible = strip.map_or(area, |b| Bounds::from_corners(area.origin, b.top_right()));
                    self.video_placed.set(Some((ib, visible, (pw, ph))));
                    // (Filling, what overflows its place is cut off.)
                    g.with_content_mask(Some(olo_kit::ContentMask { bounds: area }), |g| match shown {
                        Shown::Yuv(f) => g.paint_yuv(ib, f),
                        Shown::Image(img) => {
                            let _ = g.paint_image(ib, olo_kit::Corners::default(), img, 0, false);
                        }
                    });
                    agent::record(
                        g,
                        agent::Node { role: "Image", name: Some(md.title.clone().into()), bounds: ib.intersect(&area), enabled: true, clickable: self.video.is_some(), ..Default::default() },
                    );
                }
                None => {
                    let b = style::snap_centred(g, area.center(), 96.0, 96.0);
                    icons::paint(g, b, "video");
                }
            }
            if full {
                if let (Some(t), Some(strip)) = (&self.video, strip) {
                    let p = theme::palette();
                    g.paint_quad(olo_kit::fill(strip, style::c(p.panel_background).opacity(0.92)));
                    placed = paint_transport(g, r.left() + px(m::WINDOW_INSET), r.right() - px(m::WINDOW_INSET), strip.center().y, t, md.duration, false, self.trim, &md.chapters);
                }
                return placed;
            }
            let mut y = area.bottom();
            if let Some(t) = &self.video {
                y += px(TRANSPORT / 2.0 + 2.0);
                placed = paint_transport(g, r.left() + px(m::WINDOW_INSET), r.right() - px(m::WINDOW_INSET), y, t, md.duration, false, self.trim, &md.chapters);
                y += px(TRANSPORT / 2.0 - 2.0);
            }
            y += px(m::SPACING + m::LABEL_ROW / 2.0);
            let w = r.size.width - px(2.0 * m::WINDOW_INSET);
            // (A title with a line break in it, from the file's name or
            // its tags, on one line.)
            let title = style::one_line(&md.title).into_owned();
            let at = style::label_fit(g, r.left() + px(m::WINDOW_INSET), y, Align::Left, title.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD), ink, w);
            agent::record(g, agent::Node::label(title, at));
            y += px(m::LABEL_ROW);
            let facts = md.rows.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join("  ·  ");
            let at = style::label_fit(g, r.left() + px(m::WINDOW_INSET), y, Align::Left, facts.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), dim, w);
            agent::record(g, agent::Node::label(facts, at));
            return placed;
        }
        // Sound: the cover on the left, its title, facts and the
        // transport as one block beside it.
        let pad = px(m::WINDOW_INSET + 4.0);
        let inner = Bounds::from_corners(point(r.left() + pad, r.top() + pad), point(r.right() - pad, r.bottom() - pad));
        let side = f32::from(inner.size.height).min(ART);
        let ar = style::snap(g, Bounds::new(point(inner.left(), inner.center().y - px(side / 2.0)), size(px(side), px(side))));
        match art {
            Some(img) => {
                let sz = img.size(0);
                let s = g.scale_factor();
                let (w, h) = (sz.width.0 as f32 / s, sz.height.0 as f32 / s);
                let ib = style::snap(g, Bounds::new(ar.origin, size(px(w.min(side)), px(h.min(side)))));
                g.paint_quad(olo_kit::fill(Bounds::new(point(ib.left() + px(1.0), ib.top() + px(2.0)), ib.size), style::c(p.drop_shadow)));
                let _ = g.paint_image(ib, olo_kit::Corners::default(), img.clone(), 0, false);
                agent::record(g, agent::Node { role: "Image", name: Some(olo_kit::tr!("Album cover").into()), bounds: ib, enabled: true, ..Default::default() });
            }
            None => {
                let b = style::snap_centred(g, ar.center(), side * 0.7, side * 0.7);
                icons::paint(g, b, "audio");
            }
        }
        let x = ar.right() + pad;
        let right = inner.right();
        let facts: Vec<&(String, String)> = md.rows.iter().filter(|(k, _)| k != "Length").collect();
        let block = 22.0 + if md.subtitle.is_empty() { 0.0 } else { m::LABEL_ROW } + facts.len() as f32 * m::LABEL_ROW + if self.player.is_some() { m::SPACING * 2.0 + 22.0 } else { 0.0 };
        let mut y = ar.center().y - px(block / 2.0 - 11.0);
        let w = right - x;
        let title = style::one_line(&md.title).into_owned();
        let at = style::label_fit(g, x, y, Align::Left, title.clone(), 16.0, style::ui_font(FontWeight::BOLD), ink, w);
        agent::record(g, agent::Node::label(title, at));
        y += px(22.0);
        if !md.subtitle.is_empty() {
            let subtitle = style::one_line(&md.subtitle).into_owned();
            let at = style::label_fit(g, x, y, Align::Left, subtitle.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, w);
            agent::record(g, agent::Node::label(subtitle, at));
            y += px(m::LABEL_ROW);
        }
        for (k, val) in facts {
            let name = match k.as_str() {
                "Year" => olo_kit::words::tr("Year"),
                "Genre" => olo_kit::words::tr("Genre"),
                "Format" => olo_kit::words::tr("Format"),
                _ => k.as_str(),
            };
            let text = olo_kit::tr!("{}: {}", name, val);
            let at = style::label_fit(g, x, y, Align::Left, text.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, w);
            agent::record(g, agent::Node::label(text, at));
            y += px(m::LABEL_ROW);
        }
        if let Some(player) = &self.player {
            let ty = y - px(m::LABEL_ROW / 2.0) + px(m::SPACING * 2.0 + 11.0);
            placed = paint_transport(g, x, right, ty, player, md.duration, false, None, &md.chapters);
        }
        placed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The time shown changes at each half second of the media: looked
    /// at again then, sooner played faster.
    #[test]
    fn the_time_is_drawn_as_it_changes() {
        let ms = |p: f64, r: f64| (until_time_changes(p, r).as_secs_f64() * 1000.0).round() as u64;
        // 10.0 shows 0:10 until 10.5.
        assert_eq!(ms(10.0, 1.0), 510);
        assert_eq!(ms(10.0, 2.0), 260);
        // Just before it changes, and just after.
        assert_eq!(ms(10.49, 1.0), 20);
        assert_eq!(ms(10.5, 1.0), 1010);
        assert_eq!(ms(8522.25, 0.25), 1010);
    }

    /// The transport's times have the room of their widest: a short
    /// video's as before, an hour's more (in a face 6.6 points a digit).
    #[test]
    fn the_times_have_room_for_hours() {
        let width = |text: String| text.chars().count() as f32 * 6.6;
        // 4:05 of a 12:34 video: as it was.
        assert_eq!(time_room(754.0, width), (52.0, 52.0));
        // 2:45:18 (Ben's): "2:45:18" is 46.2 points and "-2:45:18" 52.8,
        // each with its gaps: the bar starts after the one and ends
        // before the other.
        let (played, left) = time_room(9918.0, width);
        assert!(played >= 8.0 + 46.2 + 8.0 && left >= 52.8 + 8.0, "{played} {left}");
        // Ten hours and more.
        let (played, left) = time_room(40_000.0, width);
        assert!(played >= 8.0 + 8.0 * 6.6 + 8.0 && left > played - 8.0, "{played} {left}");
    }

    /// A window showing a picture that can't be shown, its card and Show
    /// in Tracker under it, is as tall as they need with 24 points over the
    /// card's art and under the button: centred as they're seen (its
    /// icon's headroom under the button too), not as boxes. At 220 the art
    /// was 21 points under the menu bar and the button 11 over the foot.
    #[test]
    fn a_card_that_cant_be_shown_has_room_over_and_under() {
        let h = revealed_height();
        assert_eq!(h.ceil(), 236.0);
        // Centred, with the headroom as room under it too: the room over
        // the box and under the button.
        let boxes = card_height(true) + m::SPACING + m::CONTROL_HEIGHT;
        let over = (h - boxes - CARD_HEADROOM) / 2.0;
        assert_eq!(over + CARD_HEADROOM, CARD_ROOM, "over the art");
        assert_eq!(h - over - boxes, CARD_ROOM, "under the button");
    }

    /// A made-up file, shown from what the test gives the preview.
    fn made_up(name: &str) -> crate::Item {
        crate::Item {
            path: std::path::PathBuf::from("/made/up").join(name),
            name: name.into(),
            is_dir: false,
            size: 1,
            modified: None,
            kind: files::kind_for_name(name, false, 0o644),
            icon: String::new(),
        }
    }

    #[test]
    fn a_preview_without_a_date_shows_the_size_alone() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480., 320.), |cx| {
            let mut preview = PreviewView::new_pending(made_up("Sketch.png"), 1, false, cx);
            preview.show_failed(1, "The picture is incomplete.".into(), cx);
            preview
        });
        let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
        window.close();
        let size = files::format_size(1);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some(size.as_str())), "{nodes:?}");
    }

    fn text(lines: impl Iterator<Item = String>) -> Body {
        Body::Text(crate::text::Text { lines: lines.collect(), spans: Vec::new(), note: String::new() })
    }

    /// What `f` makes of the window's preview, on its looper, once it has
    /// drawn what it was given last.
    fn ask<R: Send + 'static>(window: &olo_kit::WindowHandle<PreviewView>, f: impl FnOnce(&mut PreviewView, &mut Cx<PreviewView>) -> R + Send + 'static) -> R {
        olo_kit::lint::drawn(window, |_| ());
        let (tx, rx) = std::sync::mpsc::channel();
        window.update(move |v, cx| {
            let _ = tx.send(f(v, cx));
        });
        rx.recv_timeout(olo_kit::lint::DRAWN_GUARD).expect("hit the hang guard asking the preview")
    }

    #[test]
    fn repeating_actual_size_retries_after_an_image_was_unavailable() {
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let away = dir.path().join("away");
        std::fs::create_dir(&here).unwrap();
        let path = here.join("picture.bmp");
        image::RgbImage::from_pixel(32, 24, image::Rgb([30, 140, 230])).save(&path).unwrap();
        let item = Item::stat(&path).unwrap();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480., 320.), move |cx| {
            let mut preview = PreviewView::new_pending(item, 1, false, cx);
            preview.want.max_image = 8;
            preview.quick_look(cx);
            preview.spawn(cx);
            preview
        });
        let width = |v: &PreviewView| match PreviewView::body(v) {
            Some(Body::Image { image, .. }) => image.size[0],
            _ => 0,
        };
        olo_kit::lint::until_drawn(&window, "the fitted decode", move |v, _| width(v) == 8);
        let picture = ask(&window, |v, cx| v.image.read(cx).generation());

        std::fs::rename(&here, &away).unwrap();
        let actual = |v: &mut PreviewView, cx: &mut Cx<PreviewView>| v.image.update(cx, |image, cx| image.zoom_command("zoom-100", cx));
        ask(&window, actual);
        olo_kit::lint::until_drawn(&window, "the failed sharper decode to release the request", |v, cx| v.image.read(cx).actual_size() && !v.more_pixels);
        assert_eq!(ask(&window, move |v, _| width(v)), 8);

        std::fs::rename(&away, &here).unwrap();
        assert_eq!(ask(&window, move |v, _| width(v)), 8);
        ask(&window, actual);
        olo_kit::lint::until_drawn(&window, "the sharper decode after repeating Actual Size", move |v, _| width(v) == 32);
        assert_eq!(ask(&window, |v, cx| v.image.read(cx).generation()), picture);
        window.close();
    }

    #[test]
    fn a_sharper_load_only_keeps_the_text_of_the_same_picture() {
        use std::{
            fs,
            os::unix::fs::MetadataExt,
            time::{Duration, UNIX_EPOCH},
        };

        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("picture.bmp");
        let other = scratch.path().join("other.bmp");
        let recognized = || vec![olo_kit::widgets::TextLine { chars: vec![('A', [0., 0., 1., 1.])] }];
        let save = |path: &Path, [w, h]: [u32; 2], rgb| image::RgbImage::from_pixel(w, h, image::Rgb(rgb)).save(path).unwrap();
        let stamp_time = |path: &Path, seconds| fs::File::open(path).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
        let mut observed = Vec::new();
        for (replace, rename, dims) in [(false, false, [12, 8]), (true, false, [12, 8]), (true, true, [8, 12]), (true, true, [12, 8])] {
            save(&path, [12, 8], [220, 0, 0]);
            stamp_time(&path, 1_700_000_000);
            let item = Item::stat(&path).unwrap();
            let original = fs::metadata(&path).unwrap();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480., 320.), move |cx| {
                let mut preview = PreviewView::new_pending(item, 1, false, cx);
                preview.want.max_image = 4;
                preview.quick_look(cx);
                preview.spawn(cx);
                preview
            });
            olo_kit::lint::until_drawn(&window, "the initial fitted picture", |v, _| v.is_image());
            let generation = ask(&window, move |v, cx| {
                v.image.update(cx, |view, cx| {
                    view.set_text(recognized(), [4., 3.], cx);
                    view.select_all_text(cx);
                    assert_eq!(view.selected_text(), "A");
                    view.generation()
                })
            });
            if replace {
                save(&other, dims, [0, 220, 0]);
                stamp_time(&other, 1_700_000_000);
                if rename {
                    fs::rename(&other, &path).unwrap();
                } else {
                    fs::write(&path, fs::read(&other).unwrap()).unwrap();
                    stamp_time(&path, 1_700_000_100);
                }
                let current = fs::metadata(&path).unwrap();
                assert_eq!(current.len(), original.len());
                if rename {
                    assert_eq!(current.modified().unwrap(), original.modified().unwrap());
                    assert_ne!(current.ino(), original.ino());
                }
            }
            ask(&window, |v, cx| v.image.update(cx, |view, cx| view.set_scale(1., cx)));
            olo_kit::lint::until_drawn(&window, "the sharper decode", |v, _| matches!(PreviewView::body(v), Some(Body::Image { image, .. }) if image.size[0].max(image.size[1]) > 4));
            let shown = ask(&window, move |v, cx| {
                if replace {
                    v.message(Msg::Text(generation, recognized(), [4., 3.]), cx);
                }
                let Body::Image { full, image, .. } = PreviewView::body(v).unwrap() else { unreachable!() };
                let view = v.image.read(cx);
                (*full, v.note(), image.rgba[..4].to_vec(), view.generation() == generation, view.fitted(), view.selected_text(), view.has_text())
            });
            window.close();
            observed.push(shown);
        }

        assert_eq!(observed[0], ([12., 8.], "BMP image, 12 × 8".into(), vec![220, 0, 0, 255], true, false, "A".into(), true));
        assert_eq!(observed[1], ([12., 8.], "BMP image, 12 × 8".into(), vec![0, 220, 0, 255], false, true, String::new(), false));
        assert_eq!(observed[2], ([8., 12.], "BMP image, 8 × 12".into(), vec![0, 220, 0, 255], false, true, String::new(), false));
        assert_eq!(observed[3], ([12., 8.], "BMP image, 12 × 8".into(), vec![0, 220, 0, 255], false, true, String::new(), false));
    }

    #[test]
    fn a_sharper_drawing_retires_the_text_when_a_linked_image_changes() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let drawing = scratch.path().join("drawing.svg");
        std::fs::write(
            &drawing,
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="32" height="16">
                 <image xlink:href="page.png" width="32" height="16"/>
               </svg>"#,
        )
        .unwrap();
        let linked = scratch.path().join("page.png");
        let save = |rgb| image::RgbImage::from_pixel(32, 16, image::Rgb(rgb)).save(&linked).unwrap();
        let red = [220, 0, 0];
        let green = [0, 220, 0];
        let pixel = |bitmap: &Bitmap| -> [u8; 3] {
            let [w, h] = bitmap.size;
            let at = (w * (h / 2) + w / 2) * 4;
            bitmap.rgba[at..at + 3].try_into().unwrap()
        };
        for (replace, expected) in [(false, red), (true, green)] {
            save(red);
            let item = Item::stat(&drawing).unwrap();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480., 320.), move |cx| {
                let mut preview = PreviewView::new_pending(item, 1, false, cx);
                preview.want.max_image = 16;
                preview.quick_look(cx);
                preview.spawn(cx);
                preview
            });
            olo_kit::lint::until_drawn(&window, "the fitted drawing", |v, _| v.is_image());
            let generation = ask(&window, move |v, cx| {
                let Some(Body::Image { image, .. }) = PreviewView::body(v) else { panic!("the drawing was not loaded") };
                assert_eq!(pixel(image), red);
                v.image.update(cx, |view, cx| {
                    view.set_text(vec![olo_kit::widgets::TextLine { chars: vec![('A', [0., 0., 1., 1.])] }], [8., 4.], cx);
                    view.select_all_text(cx);
                    assert_eq!(view.selected_text(), "A");
                    view.generation()
                })
            });
            if replace {
                save(green);
            }
            ask(&window, |v, cx| v.image.update(cx, |view, cx| view.set_scale(1., cx)));
            olo_kit::lint::until_drawn(&window, "the sharper drawing", |v, _| matches!(PreviewView::body(v), Some(Body::Image { image, .. }) if image.size[0] > 8));
            let (rgb, same, selected, text) = ask(&window, move |v, cx| {
                let Some(Body::Image { image, .. }) = PreviewView::body(v) else { panic!("the sharper drawing was not loaded") };
                let view = v.image.read(cx);
                (pixel(image), view.generation() == generation, view.selected_text(), view.has_text())
            });
            window.close();
            assert_eq!(rgb, expected);
            assert_eq!((same, selected.as_str(), text), if replace { (false, "", false) } else { (true, "A", true) });
        }
    }

    #[test]
    fn sharpening_a_changed_lighting_input_retires_the_drawing_text() {
        let _lint = olo_kit::lint::Lint::new();
        let scratch = tempfile::tempdir().unwrap();
        let drawing = scratch.path().join("drawing.svg");
        std::fs::write(
            &drawing,
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="64" height="32">
                 <image xlink:href="page.svg" width="64" height="32"/>
               </svg>"#,
        )
        .unwrap();
        let linked = scratch.path().join("page.svg");
        let save = |input| std::fs::write(&linked, load::lighting_drawing(input)).unwrap();
        for replace in [false, true] {
            save("SourceGraphic");
            let original = load::sharper(&drawing, true).unwrap().image;
            let item = Item::stat(&drawing).unwrap();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480., 320.), move |cx| {
                let mut preview = PreviewView::new_pending(item, 1, false, cx);
                preview.want.max_image = 16;
                preview.quick_look(cx);
                preview.spawn(cx);
                preview
            });
            olo_kit::lint::until_drawn(&window, "the fitted drawing", |v, _| v.is_image());
            let generation = ask(&window, |v, cx| {
                v.image.update(cx, |view, cx| {
                    view.set_text(vec![olo_kit::widgets::TextLine { chars: vec![('F', [0., 0., 1., 1.])] }], [8., 4.], cx);
                    view.select_all_text(cx);
                    assert_eq!(view.selected_text(), "F");
                    view.generation()
                })
            });
            let expected = if replace {
                save("flat");
                let expected = load::sharper(&drawing, true).unwrap().image;
                assert_eq!(original.size, expected.size);
                assert!(original.rgba != expected.rgba, "the lighting input must affect the rendered pixels");
                expected
            } else {
                original
            };
            ask(&window, |v, cx| v.image.update(cx, |view, cx| view.set_scale(1., cx)));
            olo_kit::lint::until_drawn(&window, "the sharper drawing", |v, _| matches!(PreviewView::body(v), Some(Body::Image { image, .. }) if image.size[0] > 8));
            let (image, same, selected, text) = ask(&window, move |v, cx| {
                let Some(Body::Image { image, .. }) = PreviewView::body(v) else { panic!("the sharper drawing was not loaded") };
                let view = v.image.read(cx);
                (image.clone(), view.generation() == generation, view.selected_text(), view.has_text())
            });
            window.close();
            assert_eq!(image.size, expected.size);
            assert!(image.rgba == expected.rgba, "the sharper drawing must show the resolved lighting input");
            assert_eq!((same, selected.as_str(), text), if replace { (false, "", false) } else { (true, "F", true) });
        }
    }

    /// The keys of the window that shows a preview (Quick Look's, a
    /// Viewer's) move what's shown in whole lines and rows: a page is
    /// the view less one line, an arrow three lines or two rows, End the
    /// foot and Home the top, and nothing goes past an end. What fits
    /// doesn't move.
    #[test]
    fn the_keys_move_what_is_shown_by_whole_lines_and_stop_at_its_ends() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), |cx| {
            let mut v = PreviewView::new_pending(made_up("long.txt"), 1, false, cx);
            v.show_body(1, text((1..=120).map(|i| format!("line {i}"))), cx);
            v
        });
        // Where it's scrolled to after each key, and what it should be.
        let keys = |scroll: fn(&PreviewView, &WindowCx) -> ScrollHandle, line: f32, step: f32| {
            move |v: &mut PreviewView, cx: &mut Cx<PreviewView>| {
                let handle = scroll(v, cx);
                let (view, max) = (f32::from(handle.bounds().size.height), f32::from(handle.max_offset().height));
                let at = |v: &PreviewView, cx: &WindowCx| -f32::from(scroll(v, cx).offset().y);
                let overflow = v.overflow(cx);
                v.scroll_page(true, cx);
                let page = at(v, cx);
                v.scroll_step(false, true, cx);
                let arrow = at(v, cx);
                v.scroll_end(true, cx);
                v.scroll_step(false, true, cx);
                let past = at(v, cx);
                v.scroll_step(false, false, cx);
                let back = at(v, cx);
                v.scroll_end(false, cx);
                (overflow, [page, arrow, past, back, at(v, cx)], [view - line, view - line + step, max, max - step, 0.0])
            }
        };
        let text_scroll: fn(&PreviewView, &WindowCx) -> ScrollHandle = |v, _| v.text_scroll.clone();
        let (overflow, moved, wanted) = ask(&window, keys(text_scroll, 16.0, 48.0));
        assert_eq!(overflow, (false, true), "120 lines in a window 320 tall");
        assert_eq!(moved, wanted, "a text: Page Down, Down, End then Down, Up, Home");

        // Read the first drawing after each jump. A later redraw could
        // hide a frame of old lines at the new scroll position.
        for (end, shown, hidden) in [(true, "line 120", "line 1"), (false, "line 1", "line 120")] {
            let (tx, rx) = std::sync::mpsc::channel();
            window.update(move |v, cx| {
                v.scroll_end(end, cx);
                cx.after_flush(move |cx| {
                    let lines = olo_kit::agent::tree(cx).nodes.into_iter().filter(|n| !n.offscreen && n.role == "Label").filter_map(|n| n.name).collect::<Vec<_>>();
                    let _ = tx.send(lines);
                });
            });
            let lines = rx.recv_timeout(olo_kit::lint::DRAWN_GUARD).expect("the first drawing after Home or End");
            assert!(lines.iter().any(|s| s == shown) && !lines.iter().any(|s| s == hidden), "expected {shown} in {lines:?}");
        }

        // A text that fits: nothing to scroll, and the keys leave it.
        ask(&window, |v, cx| {
            v.begin_pending(made_up("short.txt"), 2, cx);
            v.show_body(2, text((1..=12).map(|i| format!("line {i}"))), cx);
        });
        let (overflow, moved, _) = ask(&window, keys(text_scroll, 16.0, 48.0));
        assert_eq!((overflow, moved), ((false, false), [0.0; 5]), "12 lines in a window 320 tall");

        // A folder's listing: 20 pt rows.
        ask(&window, |v, cx| {
            v.begin_pending(made_up("folder"), 3, cx);
            let items = (1..=40).map(|i| crate::archive::Item { name: format!("file {i}"), is_dir: false, size: 10, mode: 0o644 }).collect();
            v.show_body(3, Body::Listing { items, note: String::new() }, cx);
        });
        let listing: fn(&PreviewView, &WindowCx) -> ScrollHandle = |v, _| v.list.scroll();
        let (overflow, moved, wanted) = ask(&window, keys(listing, m::LIST_ROW, 2.0 * m::LIST_ROW));
        window.close();
        assert_eq!(overflow, (false, true), "40 rows in a window 320 tall");
        assert_eq!(moved, wanted, "a listing: Page Down, Down, End then Down, Up, Home");
    }

    /// Click the word where the row places it on screen. A hidden match
    /// can still be copied, so checking the selection alone misses it.
    fn click_text_edge(window: &olo_kit::WindowHandle<PreviewView>, end: bool) {
        use olo_kit::lint::drawn;
        let row = drawn(window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.starts_with("start ")))).expect("the first line");
        let clip = row.clip.expect("the text viewport");
        let x = if end {
            assert!(row.bounds.right() <= clip.right() + px(0.5), "end of line at {:?}, viewport {clip:?}", row.bounds);
            row.bounds.right() - px(12.0)
        } else {
            assert!(row.bounds.left() >= clip.left() - px(0.5), "start of line at {:?}, viewport {clip:?}", row.bounds);
            row.bounds.left() + px(12.0)
        };
        double_click(window, point(x, row.bounds.center().y));
        assert_eq!(ask(window, |v, cx| v.selected_text(cx)), if end { "endword" } else { "start" });
    }

    fn double_click(window: &olo_kit::WindowHandle<PreviewView>, at: Point<Pixels>) {
        use olo_kit::lint::{DRAWN_GUARD, drawn};
        for clicks in [1, 2] {
            for down in [true, false] {
                drawn(window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), clicks)).recv_timeout(DRAWN_GUARD).unwrap();
            }
        }
    }

    #[test]
    fn find_keeps_the_first_visible_line_whole_above_its_match() {
        let _lint = olo_kit::lint::Lint::new();
        // An even number of rows leaves the middle of the view between two lines.
        let height = m::TOOLBAR_HEIGHT + 16.0 * TEXT_ROW + olo_kit::widgets::SCROLL_BAR;
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, height), |cx| {
            let mut v = PreviewView::new_pending(made_up("long.txt"), 1, false, cx);
            v.quick_look(cx);
            v.show_body(1, text((1..100).map(|n| format!("Äpfel {n}"))), cx);
            v
        });
        ask(&window, |v, cx| v.open_find(cx));
        let check_line = || {
            let nodes = olo_kit::lint::nodes(&window);
            let first = nodes.iter().filter(|n| !n.offscreen && n.role == "Label" && n.name.as_ref().is_some_and(|s| s.starts_with("Äpfel "))).min_by(|a, b| a.y.total_cmp(&b.y)).unwrap();
            let ts = olo_kit::thread_text_system();
            let ink = ts.typographic_bounds(ts.resolve_font(&style::mono_font(FontWeight::NORMAL)), px(style::MONO_SIZE), 'Ä').unwrap();
            assert!(first.height >= f32::from(ink.size.height), "{:?} shows {} points for {:?} of ink", first.name, first.height, ink.size.height);
        };
        olo_kit::lint::settle(&window);
        check_line();
        ask(&window, |v, cx| v.find.as_ref().unwrap().update(cx, |f, cx| f.replace_all("45", cx)));
        olo_kit::lint::until_drawn(&window, "Find to select line 45", |v, cx| v.selected_text(cx) == "45");
        check_line();
        window.close();
    }

    #[test]
    fn document_links_open_single_slash_file_urls_at_the_absolute_path() {
        use olo_kit::lint::{DRAWN_GUARD, drawn};
        use olo_xdg::open::Target;
        use std::path::Path;

        let _lint = olo_kit::lint::Lint::new();
        let (send, opened) = std::sync::mpsc::channel();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 580., 400.), move |cx| {
            let mut preview = PreviewView::new_pending(made_up("Report.md"), 1, false, cx);
            preview.rich.update(cx, |page, _| page.opened = Some(send));
            let blocks = crate::doc::parse_markdown(concat!(
                "# Report\n\n",
                "[Single](file:/fixtures/April%20notes.txt)\n\n",
                "[Triple](file:///fixtures/April%20notes.txt)\n\n",
                "[Escaped](FiLe:/fixtures/May%23one%3F.txt?view=1#section)\n\n",
                "[Relative](next.txt#section)\n\n",
                "[Other](file://elsewhere.invalid/fixtures/June.txt)\n\n",
                "[Invalid](file:/fixtures/July%2G.txt)\n\n",
                "[Heading](#report)",
            ));
            preview.show_body(1, Body::Rich { blocks, note: String::new() }, cx);
            preview
        });
        olo_kit::lint::until_drawn(&window, "the last document link", |_, cx| cx.agent_nodes().iter().any(|n| n.role == "Link" && n.name.as_ref().map(SharedString::as_str) == Some("Heading")));
        let click = |label: &'static str| {
            let link = drawn(&window, move |cx| cx.agent_nodes().into_iter().find(|n| n.role == "Link" && n.name.as_ref().map(SharedString::as_str) == Some(label))).expect(label);
            let at = link.bounds.center();
            for down in [true, false] {
                drawn(&window, move |cx| cx.headless_clicks(at, MouseButton::Left, down, Default::default(), 1)).recv_timeout(DRAWN_GUARD).unwrap();
            }
        };
        for (label, path) in [("Single", "/fixtures/April notes.txt"), ("Triple", "/fixtures/April notes.txt"), ("Escaped", "/fixtures/May#one?.txt"), ("Relative", "/made/up/next.txt")] {
            click(label);
            let target = opened.recv_timeout(DRAWN_GUARD).unwrap();
            assert!(matches!(&target, Target::Path(p) if p == Path::new(path)), "{label} opened {target:?}");
        }
        // The desktop opener rejects these URLs before choosing a handler.
        for (label, url) in [("Other", "file://elsewhere.invalid/fixtures/June.txt"), ("Invalid", "file:/fixtures/July%2G.txt")] {
            click(label);
            let target = opened.recv_timeout(DRAWN_GUARD).unwrap();
            assert!(matches!(&target, Target::Url(u) if u == url), "{label} opened {target:?}");
        }
        click("Heading");
        assert!(opened.try_recv().is_err());
        window.close();
    }

    #[test]
    fn find_selects_the_original_letters_in_plain_text() {
        check_case_changes(false);
    }

    #[test]
    fn find_selects_the_original_letters_in_a_document() {
        check_case_changes(true);
    }

    fn check_case_changes(document: bool) {
        use crate::doc::{Block, Span};

        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, 320.0), move |cx| {
            let mut v = PreviewView::new_pending(made_up("words.txt"), 1, false, cx);
            // The lowercase İ takes one more byte and ẞ takes one less.
            // The total length stays the same but both hits shift.
            let words = "İÄäẞ";
            let body =
                if document { Body::Rich { blocks: vec![Block::Para(vec![Span { text: words.into(), ..Default::default() }])], note: String::new() } } else { text(std::iter::once(words.to_owned())) };
            v.show_body(1, body, cx);
            v
        });
        let look = |query: &'static str| {
            ask(&window, move |v, cx| {
                v.open_find(cx);
                v.find.as_ref().unwrap().update(cx, |f, cx| f.replace_all(query, cx));
            });
            ask(&window, |v, cx| v.selected_text(cx))
        };
        assert_eq!(look("ä"), "Ä");
        for (back, expected) in [(false, "ä"), (false, "Ä"), (true, "ä")] {
            assert_eq!(
                ask(&window, move |v, cx| {
                    v.find_step(back, cx);
                    v.selected_text(cx)
                }),
                expected
            );
        }
        assert_eq!(look("ß"), "ẞ");
        assert_eq!(look("i"), "İ");
        window.close();
    }

    #[test]
    fn a_late_search_cannot_select_a_different_word_in_a_replacement_body() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, 320.0), |cx| {
            let mut v = PreviewView::new_pending(made_up("words.txt"), 1, false, cx);
            v.show_body(1, text(std::iter::once("old".into())), cx);
            v
        });
        ask(&window, |v, cx| {
            v.open_find(cx);
            v.find.as_ref().unwrap().update(cx, |f, cx| f.replace_all("old", cx));
        });
        let selected = ask(&window, |v, cx| {
            let pending = Msg::Matches(v.search_id, "old".into(), vec![(0, 0, 3)]);
            v.show_body(1, text(std::iter::once("new".into())), cx);
            v.message(pending, cx);
            v.selected_text(cx)
        });
        window.close();
        assert_eq!(selected, "");
    }

    #[test]
    fn a_late_index_cannot_replace_a_newer_preview_for_the_same_item() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, 320.0), |cx| PreviewView::new_pending(made_up("words.txt"), 1, false, cx));
        let copy = ask(&window, |v, cx| {
            let mut old = crate::text::Text { lines: vec!["x".repeat(8192)], ..Default::default() };
            let pending = Msg::LoadedText(v.load_id, text_rows(&mut old), old.note);
            v.show_body(1, text(std::iter::once("new".into())), cx);
            v.message(pending, cx);
            v.select_all(cx);
            v.selected_text(cx)
        });
        window.close();
        assert!(copy == "new", "an older preview replaced the new one");
    }

    #[test]
    fn a_resized_single_line_reaches_its_last_word() {
        let _lint = olo_kit::lint::Lint::new();
        for glyph in ["x", "Ä"] {
            let word = glyph.repeat(100_000);
            let source = format!("start {word} endword");
            let line = source.clone();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 720.0, 560.0), move |cx| {
                let mut v = PreviewView::new_pending(made_up("row.txt"), 1, false, cx);
                v.show_body(1, text(std::iter::once(line)), cx);
                v
            });
            olo_kit::lint::until_drawn(&window, "the single line", |v, _| v.has_text());
            ask(&window, |_, cx| cx.resize_window(size(px(573.0), px(240.0))));
            olo_kit::lint::settle(&window);
            ask(&window, |v, cx| {
                v.text_scroll.set_offset(cx, point(-v.text_scroll.max_offset().width, px(0.0)));
            });
            let row = olo_kit::lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.starts_with("start ")))).unwrap();
            assert!(row.name.as_ref().map(SharedString::as_str) == Some(source.as_str()), "the agent lost part of the line");
            let right = row.clip.unwrap().right();
            assert!((right - row.bounds.right() - px(GUTTER_PAD)).abs() < px(2.0), "the line ends at {:?}, the view at {right:?}", row.bounds.right());
            let check_word = || {
                let middle = olo_kit::lint::drawn(&window, |cx| {
                    let row = cx.agent_nodes().into_iter().find(|n| n.role == "Label" && n.name.as_ref().is_some_and(|s| s.starts_with("start "))).unwrap();
                    point(row.clip.unwrap().center().x, row.bounds.center().y)
                });
                double_click(&window, middle);
                assert!(ask(&window, |v, cx| v.selected_text(cx)) == word, "double-click lost part of the word");
            };
            check_word();
            click_text_edge(&window, true);
            ask(&window, |v, cx| {
                v.open_find(cx);
                v.find.as_ref().unwrap().update(cx, |f, cx| f.replace_all("start", cx));
            });
            olo_kit::lint::until_drawn(&window, "the match at the beginning", |v, cx| v.selected_text(cx) == "start");
            click_text_edge(&window, false);
            check_word();
            let copy = ask(&window, |v, cx| {
                v.select_all(cx);
                v.selected_text(cx)
            });
            assert!(copy == source, "the selection omitted part of the line");
            window.close();
        }
    }

    #[test]
    fn find_shows_matches_at_either_end_of_a_wide_first_line() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, 320.0), |cx| {
            let mut v = PreviewView::new_pending(made_up("wide.txt"), 1, false, cx);
            v.quick_look(cx);
            v.show_body(1, text(std::iter::once(format!("start {} endword", "x".repeat(180))).chain((2..100).map(|i| format!("line {i}")))), cx);
            v
        });
        let number = || olo_kit::lint::drawn(&window, |cx| olo_kit::review::drawn_text(cx).into_iter().find(|t| t.label == "2").map(|t| t.left));
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            ask(&window, move |_, cx| cx.set_headless_scale(scale));
            olo_kit::lint::until_drawn(&window, "the scale of the line numbers", move |_, cx| cx.scale_factor() == scale);
            let left = number().expect("the second line's number");
            for word in ["endword", "start"] {
                ask(&window, move |v, cx| {
                    if word == "start" {
                        // The first letter is in the window but behind the gutter.
                        v.text_scroll.set_offset(cx, point(px(-30.0), px(0.0)));
                    }
                    v.open_find(cx);
                    v.find.as_ref().unwrap().update(cx, |f, cx| f.replace_all(word, cx));
                });
                olo_kit::lint::until_drawn(&window, "Find to select its match", move |v, cx| v.selected_text(cx) == word);
                assert_eq!(number(), Some(left), "line numbers moved while finding {word} at {scale}×");
                click_text_edge(&window, word == "endword");
                let row = olo_kit::lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|s| s.starts_with("start "))).unwrap());
                if word == "start" {
                    assert!(f32::from(row.bounds.left()) > left + GUTTER_PAD, "the match stayed behind its line number");
                } else {
                    double_click(&window, point(px(left), row.bounds.center().y));
                    assert_eq!(ask(&window, |v, cx| v.selected_text(cx)), "start", "the gutter mapped to hidden text");
                }
            }
        }
        window.close();
    }

    #[test]
    fn find_wraps_and_highlights_the_last_letter_of_a_long_run() {
        use olo_kit::{
            lint::{drawn, until_drawn},
            review::drawn_fills,
        };

        let _lint = olo_kit::lint::Lint::new();
        for prefix in ["", "界 ", "אב "] {
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, 320.0), move |cx| {
                let mut v = PreviewView::new_pending(made_up("wide.txt"), 1, false, cx);
                let line = format!("start {prefix}{}X", "x".repeat(4096));
                v.show_body(1, text(std::iter::once(line)), cx);
                v
            });
            until_drawn(&window, "the long line", |v, _| v.has_text());
            ask(&window, |v, cx| {
                v.open_find(cx);
                v.find.as_ref().unwrap().update(cx, |f, cx| f.replace_all("x", cx));
            });
            until_drawn(&window, "the first match", |v, cx| v.selected_text(cx) == "x");
            let step = |back| {
                ask(&window, move |v, cx| {
                    v.find_step(back, cx);
                    v.selected_text(cx)
                })
            };
            assert_eq!(step(true), "X");
            assert_eq!(step(true), "x");
            // The penultimate letter is selected. The last remains marked.
            drawn(&window, |cx| {
                let row = cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|s| s.starts_with("start "))).unwrap();
                assert!(row.bounds.right() <= row.clip.unwrap().right() + px(0.5));
                let end = f32::from(row.bounds.right());
                let y = f32::from(row.bounds.center().y);
                let yellow = style::c(theme::palette().hue(olo_theme::Hue::Yellow));
                assert!(drawn_fills(cx).iter().any(|f| { f.color[0] == yellow.h && f.rect.min.y < y && f.rect.max.y > y && (f.rect.max.x - end).abs() < 1.0 }), "the last match lost its highlight");
            });
            assert_eq!(step(false), "X");
            assert_eq!(step(false), "x");
            window.close();
        }
    }

    #[test]
    fn scrolling_reaches_the_last_word_after_wide_characters() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, 320.0), |cx| {
            let mut v = PreviewView::new_pending(made_up("wide.txt"), 1, false, cx);
            v.show_body(1, text(std::iter::once(format!("start {} endword", "界".repeat(110)))), cx);
            v
        });
        ask(&window, |v, cx| {
            for _ in 0..100 {
                v.scroll_step(true, true, cx);
            }
        });
        click_text_edge(&window, true);

        // A line first seen after scrolling down, past the initial layout.
        ask(&window, |v, cx| {
            v.begin_pending(made_up("later.txt"), 2, cx);
            let last = format!("start {} endword", "界".repeat(110));
            v.show_body(2, text((1..100).map(|i| format!("line {i}")).chain(std::iter::once(last))), cx);
        });
        ask(&window, |v, cx| v.scroll_end(true, cx));
        for _ in 0..40 {
            ask(&window, |v, cx| v.scroll_step(true, true, cx));
        }
        click_text_edge(&window, true);
        window.close();
    }

    /// A picture taller than its view, at Actual Size: End shows its foot,
    /// chosen with Actual Size before a frame at that size is drawn too;
    /// Home shows its top, Page Down moves it up by the view's height less
    /// a line, and sideways it stays where → left it. One that fits from
    /// top to foot moves on none of the four, wider than its view or not.
    /// (End moved it by the height it was last drawn at: from fitted, it
    /// stopped short of its foot.)
    #[test]
    fn a_narrow_find_bar_names_the_field_and_shows_the_german_result() {
        if olo_kit::lint::own_program_with(std::thread::current().name().unwrap(), |child| {
            child.env("OLO_LANGUAGE", "de");
        })
        .is_some()
        {
            return;
        }
        olo_kit::words::set("de");
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 573.0, 320.0), |cx| {
            let mut v = PreviewView::new_pending(made_up("Brief.txt"), 1, false, cx);
            v.show_body(1, text(std::iter::once("Sommer".to_owned())), cx);
            v
        });
        window.update(|v, cx| {
            v.open_find(cx);
            v.find.as_ref().unwrap().update(cx, |f, cx| f.replace_all("Winter", cx));
        });
        olo_kit::lint::until_drawn(&window, "Find to search for Winter", |v, _| v.query == "winter");
        let lines = olo_kit::lint::drawn(&window, olo_kit::review::drawn_lines);
        let nodes = olo_kit::lint::nodes(&window);
        window.close();
        assert!(lines.iter().any(|(line, ..)| line == "Nicht gefunden"), "{lines:?}");
        assert!(nodes.iter().any(|n| n.role == "TextInput" && n.name.as_deref() == Some("Im Dokument suchen")));
    }

    fn open_at_ideal_size(window: &olo_kit::WindowHandle<PreviewView>) {
        let target = ask(window, |v, cx| {
            let (w, h) = v.ideal_size(Some((1280, 800)), 0.0, None);
            let target = size(px(w as f32), px(h as f32));
            cx.resize_window(target);
            target
        });
        olo_kit::lint::until_drawn(window, "the preview's opening size", move |_, cx| cx.viewport_size() == target);
    }

    #[test]
    fn a_picture_that_fits_opens_at_full_size_inside_its_margin() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), |cx| {
            let mut v = PreviewView::new_pending(made_up("lake.png"), 1, true, cx);
            let image = Arc::new(Bitmap { size: [600, 400], rgba: vec![128; 600 * 400 * 4], p3: false });
            v.show_body(1, Body::Image { image, full: [600.0, 400.0], note: String::new() }, cx);
            v
        });
        open_at_ideal_size(&window);
        let (picture, view) = ask(&window, |v, cx| v.image.read(cx).picture_bounds().unwrap());
        window.close();
        assert_eq!(picture.size, size(px(600.0), px(400.0)));
        assert_eq!((picture.left() - view.left(), picture.top() - view.top()), (px(m::SPACING), px(m::SPACING)));
    }

    #[test]
    fn the_page_keys_move_a_picture_taller_than_its_view() {
        let _lint = olo_kit::lint::Lint::new();
        let picture = |w: usize, h: usize| Body::Image { image: Arc::new(Bitmap { size: [w, h], rgba: vec![128; w * h * 4], p3: false }), full: [w as f32, h as f32], note: String::new() };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), move |cx| {
            let mut v = PreviewView::new_pending(made_up("tall.png"), 1, true, cx);
            v.show_body(1, picture(600, 2000), cx);
            v
        });
        // Where the picture is drawn, and its view, after a key.
        let key = |f: fn(&mut PreviewView, &mut Cx<PreviewView>)| {
            ask(&window, f);
            ask(&window, |v, cx| v.image.read(cx).picture_bounds().expect("the picture drawn"))
        };
        olo_kit::lint::drawn(&window, |_| ());
        assert!(ask(&window, |v, cx| v.image.read(cx).fitted()), "drawn fitted first");
        let (at_once, view) = key(|v, cx| {
            v.image.update(cx, |p, cx| p.set_scale(1.0, cx));
            v.scroll_end(true, cx);
        });
        let start = key(|v, cx| v.scroll_end(false, cx)).0;
        let across = key(|v, cx| v.scroll_step(true, true, cx)).0;
        let paged = key(|v, cx| v.scroll_page(true, cx)).0;
        let foot = key(|v, cx| v.scroll_end(true, cx)).0;
        let top = key(|v, cx| v.scroll_end(false, cx)).0;
        let from = |b: Bounds<Pixels>| (f32::from(b.top() - view.top()).round(), f32::from(b.bottom() - view.bottom()).round(), f32::from(b.left()).round());
        let height = f32::from(view.size.height).round();
        assert_eq!(from(at_once).1, 0.0, "Actual Size and End at once, from fitted");
        assert_eq!(from(start).0, 0.0, "Home on a picture 2000 tall");
        assert_eq!(
            [from(paged).0, from(foot).1, from(top).0, from(paged).2, from(foot).2, from(top).2],
            [LINE - height, 0.0, 0.0, from(across).2, from(across).2, from(across).2],
            "Page Down, End and Home on a picture 2000 tall"
        );

        // As tall as fits (and wider than the view): the keys leave it.
        ask(&window, move |v, cx| {
            v.begin_pending(made_up("wide.png"), 2, cx);
            v.show_body(2, picture(2000, 100), cx);
            v.image.update(cx, |p, cx| p.set_scale(1.0, cx));
        });
        let (before, _) = key(|_, _| {});
        let after = key(|v, cx| {
            v.scroll_page(true, cx);
            v.scroll_end(true, cx);
            v.scroll_page(false, cx);
            v.scroll_end(false, cx);
        })
        .0;
        window.close();
        assert_eq!(after, before, "the four keys on a picture 100 tall");
    }

    /// A table shown after another of as many rows shows every row of its
    /// own, though the last one stayed shown, and was drawn again, while
    /// it came: one whose first line is a row shows that row, after one
    /// whose first line was names. (The order made for the last table,
    /// drawn again under the next one's number, was kept for the next,
    /// and left out its first row.)
    #[test]
    fn a_table_shows_its_own_rows_after_another_of_as_many() {
        let _lint = olo_kit::lint::Lint::new();
        let table =
            |lines: &[&str]| Body::Table { sheets: vec![(String::new(), Arc::new(lines.iter().map(|l| l.split(',').map(str::to_owned).collect()).collect()))], limited: false, note: String::new() };
        let first = table(&["Crop,Weight", "beans,4", "kale,2", "peas,3"]);
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), move |cx| {
            let mut v = PreviewView::new_pending(made_up("crops.csv"), 1, false, cx);
            v.show_body(1, first, cx);
            v
        });
        let rows = || olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|n| n.role == "Row").filter_map(|n| n.name).collect::<Vec<_>>();
        assert_eq!(rows().len(), 3, "crops.csv, its first line the columns' names");
        // The next file asked for, the last one shown and drawn again
        // while it comes (as its "Loading" is, a while in).
        ask(&window, |v, cx| {
            v.reset_for(made_up("beds.csv"), 2, false, cx);
            let _ = v.table_view(cx);
        });
        let second = table(&["north,east", "south,west", "upper,lower", "left,right"]);
        ask(&window, move |v, cx| v.show_body(2, second, cx));
        let shown = rows();
        window.close();
        assert!(shown.len() == 4 && shown[0].starts_with("north"), "beds.csv, every line a row: {shown:?}");
    }

    #[test]
    fn a_short_table_opens_with_its_last_row_below_the_search_bar() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), |cx| {
            let mut v = PreviewView::new_pending(made_up("totals.csv"), 1, false, cx);
            let rows = Arc::new((1..=15).map(|n| vec![n.to_string()]).collect());
            v.show_body(1, Body::Table { sheets: vec![(String::new(), rows)], limited: false, note: String::new() }, cx);
            v
        });
        open_at_ideal_size(&window);
        let (_, scrolls) = ask(&window, |v, cx| v.overflow(cx));
        window.close();
        assert!(!scrolls, "the last row needs scrolling");
    }

    #[test]
    fn slide_images_name_the_page_in_german_and_keep_the_slide_text() {
        crate::test_language::in_language("de", || {
            let _lint = olo_kit::lint::Lint::new();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 360.0, 520.0), |cx| {
                let mut preview = PreviewView::new_pending(made_up("Notes.pptx"), 1, false, cx);
                let slides = Body::Pages {
                    pages: vec![None, None],
                    page_size: (16.0, 9.0),
                    note: String::new(),
                    want: std::sync::mpsc::channel().0,
                    every: true,
                    words: vec!["Open {1}".into(), String::new()],
                    px: Default::default(),
                };
                preview.show_body(1, slides, cx);
                preview
            });
            let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
            window.close();
            let names = nodes.into_iter().filter(|n| n.role == "Image").filter_map(|n| n.name).collect::<Vec<_>>();
            assert_eq!(names, ["Seite 1 von 2: Open {1}", "Seite 2 von 2"]);
        });
    }

    /// A sheet whose name has a line break in it (a workbook can name one
    /// so) has its tab drawn on one line, a space for the break, and
    /// agents read it so. The tabs panicked drawing it.
    #[test]
    fn a_sheet_named_across_lines_has_its_tab_on_one_line() {
        let mut lint = olo_kit::lint::Lint::new();
        let options = olo_kit::WindowOptions::new("Preview", 480.0, 320.0);
        let build = |cx: &mut Cx<PreviewView>| {
            let sheet = |name: &str| (name.to_owned(), Arc::new(vec![vec!["a".to_owned()]]));
            let book = Body::Table { sheets: vec![sheet("Q1\nsales"), sheet("Q2")], limited: false, note: String::new() };
            let mut v = PreviewView::new_pending(made_up("book.xlsx"), 1, false, cx);
            v.show_body(1, book, cx);
            v
        };
        let window = olo_kit::open_window(options.clone(), build);
        let tabs = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|n| n.role == "Tab").filter_map(|n| n.name).collect::<Vec<_>>();
        window.close();
        assert_eq!(tabs, ["Q1 sales", "Q2"]);

        // Both captions sit inside the sheet strip, which sets its own top inset.
        let findings = lint.window(&options, build);
        assert!(findings.iter().all(|f| !matches!(f.kind.as_str(), "window-edge" | "tab")), "{findings:?}");
    }

    /// A video plays the file its facts and poster were read from, though
    /// another file takes its name before it starts or before its decoder
    /// is changed. It played whatever file the name held then.
    #[test]
    fn a_video_plays_the_file_its_facts_were_read_from() {
        use olo_video::{H264, Mp4, Order};
        let _lint = olo_kit::lint::Lint::new();
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, (w, h): (u32, u32)| {
            let path = dir.path().join(name);
            let mut enc = H264::new(w, h, 30).unwrap();
            let mut mp4 = Mp4::create(&path, w, h, 1000).unwrap();
            for shade in [60u8, 180] {
                let (bits, key) = enc.encode(&vec![shade; (w * h * 4) as usize], w as usize * 4, Order::Bgra).unwrap();
                mp4.add(&bits, key, 1000).unwrap();
            }
            mp4.finish().unwrap();
            path
        };
        let film = make("film.mp4", (64, 48));
        let (second, third) = (make("second.mp4", (32, 24)), make("third.mp4", (48, 32)));
        // (What the loader reads on its worker, before the name changes.)
        let Ok(crate::load::Update::Body(Body::Media(mut facts))) = crate::media::video(&film, &Arc::new(std::sync::atomic::AtomicBool::new(false))) else { panic!("the film wasn't read") };
        // (No poster, so each picture measured is one the player decoded.)
        facts.picture = None;
        let body = Body::Media(facts);
        std::fs::rename(&second, &film).unwrap();
        let item = crate::Item { path: film.clone(), ..made_up("film.mp4") };
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), move |cx| {
            let mut v = PreviewView::new_pending(item, 1, false, cx);
            v.set_decode_with(video::Device::Processor, cx);
            v.show_body(1, body, cx);
            v
        });
        let size = |window: &olo_kit::WindowHandle<PreviewView>| {
            olo_kit::lint::until_drawn(window, "a picture of the film", |v: &mut PreviewView, _| v.video_picture().is_some());
            ask(window, |v, _| v.video_picture().map(|(_, _, size)| size))
        };
        let first = size(&window);
        std::fs::rename(&third, &film).unwrap();
        ask(&window, |v, cx| {
            v.set_decode_with(video::Device::Automatic, cx);
            (v.frame, v.yuv_frame) = (None, None);
            v.video_placed.set(None);
        });
        let after = size(&window);
        window.close();
        assert_eq!((first, after), (Some((64, 48)), Some((64, 48))), "the pictures' sizes, as it started and after its decoder changed");
    }

    /// A name with a line break in it, in a folder's or an archive's
    /// list, is drawn on one line, a space for the break, and agents read
    /// it so. The list panicked drawing it.
    #[test]
    fn a_listed_name_across_lines_is_on_one_line() {
        let _lint = olo_kit::lint::Lint::new();
        let items = vec![crate::archive::Item { name: "a\nb".into(), is_dir: false, size: 1, mode: 0o644 }];
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 400.0, 320.0), move |cx| {
            let mut v = PreviewView::new_pending(made_up("notes.tar"), 1, false, cx);
            v.show_body(1, Body::Listing { items, note: String::new() }, cx);
            v
        });
        let rows = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes).into_iter().filter(|n| n.role == "Row").filter_map(|n| n.name).collect::<Vec<_>>();
        let (scrolls, _) = ask(&window, |v, cx| v.overflow(cx));
        window.close();
        assert!(!scrolls, "the Size column needs sideways scrolling in a vertical third");
        assert!(rows.len() == 1 && rows[0].starts_with("a b"), "{rows:?}");
    }

    /// Select All in a text of no lines selects nothing, and what's
    /// copied after it is nothing. It read an empty file's first line,
    /// and Viewer's ⌘A then ⌘C on an empty text file crashed.
    #[test]
    fn select_all_in_an_empty_text_selects_nothing() {
        let _lint = olo_kit::lint::Lint::new();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), move |cx| {
            let mut v = PreviewView::new_pending(made_up("empty.txt"), 1, false, cx);
            v.show_body(1, text(std::iter::empty()), cx);
            v
        });
        let (copied, selected) = ask(&window, |v, cx| {
            v.select_all(cx);
            (v.selected_text(cx), v.has_text_selection(cx))
        });
        window.close();
        assert_eq!((copied.as_str(), selected), ("", false));
    }

    /// A text's window is as wide as its longest line needs (up to 110
    /// characters) in the face's own advance, so the line ends 10 points
    /// before the scroll bar at every scale, whether the lines fill the
    /// window or not (the bar is there either way). Measured at 7.3 points
    /// a character, a line of 92 ran under the bar's edge.
    #[test]
    fn a_text_ends_ten_points_before_its_scroll_bar() {
        let _lint = olo_kit::lint::Lint::new();
        for lines in [120, 12] {
            text_ends_ten_points_before_its_scroll_bar(lines);
        }
    }

    fn text_ends_ten_points_before_its_scroll_bar(lines: usize) {
        let line = |i: usize| format!("{i:03} {}", "abcdefghij".repeat(9))[..92].to_owned();
        let window = olo_kit::open_window(olo_kit::WindowOptions::new("Preview", 480.0, 320.0), move |cx| {
            let mut v = PreviewView::new_pending(made_up("wide.txt"), 1, false, cx);
            v.show_body(1, text((1..=lines).map(line)), cx);
            v
        });
        for scale in [1.0, 1.5, 2.0] {
            ask(&window, move |v, cx| {
                cx.set_headless_scale(scale);
                let (w, h) = v.ideal_size(Some((1440, 900)), 0.0, None);
                cx.resize_window(size(px(w as f32), px(h as f32)));
            });
            olo_kit::lint::settle(&window);
            let nodes = olo_kit::lint::nodes(&window);
            let bar = nodes.iter().find(|n| n.role == "ScrollBar" && n.height > n.width).expect("the text's scroll bar");
            let end = nodes.iter().filter(|n| n.name.as_ref().is_some_and(|t| t.len() == 92)).map(|n| n.x + n.width).fold(0.0, f32::max);
            let gap = bar.x - end;
            assert!(end > 0.0 && (10.0..11.0).contains(&gap), "{lines} lines at {scale}×: they end at {end}, {gap} points from the bar at {}", bar.x);
        }
        window.close();
    }
}
