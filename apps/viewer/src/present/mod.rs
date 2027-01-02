//! Present (⌥⌘P): a talk given from the file a window shows. A Markdown
//! document is shown as slides (`olo_preview::slides`), a PDF or a
//! PowerPoint deck a page at a time: full screen on the room's display,
//! with a presenter view (the slide, the next one, the notes, the time)
//! on the speaker's.
//!
//! The document's window owns the talk ([`Talk`]) and stays as it is. The
//! slides and the presenter view are two windows on its looper that share
//! what is shown ([`Show`]). Each keeps to its own job for the whole
//! talk, so a window a call or a receiver is showing never turns into the
//! notes; Swap Displays moves them. For a call given from one display both
//! can be ordinary windows ([`Talk::windowed`]): the slides' is shared.
//! Every key and menu item of either becomes a command the document's
//! window runs ([`Doc::talk_command`]).
//!
//! Slides can turn by themselves ([`Show::advance`]) and start over after
//! the last. An unattended talk ([`Show::unattended`]) has nobody there to
//! give it, as on a sign in a hall: the slides alone, turning, and nothing
//! asked once it has begun ([`ask`]).
//!
//! What a talk is given with has one order ([`Chosen`]): what is chosen
//! in its menus, for that talk, over what the file says, over Olo's own.
//! Fonts have the speaker's own between the last two ([`fonts::Own`]).

mod ask;
mod export;
mod fonts;
mod pages;
mod places;
mod receiver;
mod windows;

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use olo_kit::{Cx, LocalWindow, Menu, TimerId, WindowCx, WindowOptions, families, theme, watch, widgets::open_alert};
use olo_preview::{
    kit::slides::{Page, lay_out},
    slides::{self, Deck, Look, Pictures},
};
use olo_sync::Mutex;
use serde::{Deserialize, Serialize};

pub use export::json;
use pages::{Pages, Told};
use places::{Display, Displays, Places};
use receiver::Receiver;
use windows::{PresenterView, SlidesView};

use super::{Content, Doc, DocMsg};

/// The notes' type, in points: what it starts at, and how far ⌘+ and ⌘−
/// take it.
const NOTES: f32 = 22.0;
const NOTES_SIZES: (f32, f32) = (14.0, 48.0);

/// How many seconds an unattended talk shows a slide its file gives no
/// time.
const UNATTENDED_ADVANCE: u32 = 15;
/// The times to choose from for each slide, in seconds.
const EVERY: [u32; 8] = [5, 10, 15, 20, 30, 60, 120, 300];
/// How long its list of keys stays up: nobody may be there to put it away.
const UNATTENDED_KEYS: Duration = Duration::from_secs(8);

/// Where a talk starts.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum At {
    #[default]
    First,
    /// A slide, from 0.
    Slide(usize),
    /// The slide this line of a Markdown document (from 1) is on.
    Line(usize),
    /// The slide this block of a Markdown document (as its reading view
    /// counts them) is on.
    Block(usize),
}

/// What is chosen for a talk while it is given or asked for, over what
/// its file says. None of it is kept after the talk: what belongs to the
/// document is in its front matter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Chosen {
    pub dark: Option<bool>,
    /// The heading level that starts a slide.
    pub level: Option<u8>,
    /// Its length in minutes, 0 for none.
    pub minutes: Option<u32>,
    /// How many seconds each slide shows, 0 for as long as nobody turns it.
    pub advance: Option<u32>,
    /// The first slide follows the last.
    pub repeats: Option<bool>,
}

/// An unattended talk whose file isn't read yet.
pub struct Waiting {
    start: Start,
    /// It is being read, and it changed meanwhile.
    reading: bool,
    missed: bool,
    _watch: Option<watch::Watch>,
}

/// How a talk is asked for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Start {
    pub at: At,
    pub chosen: Chosen,
    /// The display the slides go on, by its connector or its name.
    pub on: Option<String>,
    /// In windows, not full screen ([`Talk::windowed`]).
    pub windowed: bool,
    /// [`Show::unattended`].
    pub unattended: bool,
    /// Whoever chose an unattended one is asked how it is to go first.
    pub asks: bool,
    /// The talk an upgrade in place interrupted.
    pub back: Option<Saved>,
}

/// A talk, kept over an upgrade in place.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub slide: usize,
    pub blank: Option<Blank>,
    pub spent_ms: u64,
    pub paused: bool,
    #[serde(default)]
    pub chosen: Chosen,
    pub notes: f32,
    pub on: Option<String>,
    /// The display the document's window was on.
    pub here: Option<String>,
    pub swapped: bool,
    pub flipped: bool,
    #[serde(default)]
    pub windowed: bool,
    #[serde(default)]
    pub unattended: bool,
    /// [`Talk::key`].
    #[serde(default)]
    pub key: u64,
    /// The display switched out of mirroring for the talk, and what it
    /// mirrored.
    pub mirror: Option<(String, String)>,
}

/// What the room sees in place of the slide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Blank {
    Black,
    White,
}

/// The time spent, from the first slide shown.
#[derive(Debug, Clone, Copy)]
pub struct Timer {
    before: Duration,
    since: Option<Instant>,
}

impl Timer {
    fn from(before: Duration, paused: bool) -> Timer {
        Timer { before, since: (!paused).then(Instant::now) }
    }

    pub fn spent(&self) -> Duration {
        self.before + self.since.map_or(Duration::ZERO, |s| s.elapsed())
    }

    pub fn paused(&self) -> bool {
        self.since.is_none()
    }

    fn toggle(&mut self) {
        *self = Timer { before: self.spent(), since: self.paused().then(Instant::now) };
    }

    fn reset(&mut self) {
        *self = Timer { before: Duration::ZERO, since: self.since.map(|_| Instant::now()) };
    }
}

/// What a talk shows.
pub enum Slides {
    Markdown {
        deck: Deck,
        pages: Vec<Page>,
        /// It names its fonts, so that the speaker's own don't count.
        names_fonts: bool,
        /// The fonts it is to have that this computer hasn't.
        missing: Vec<String>,
    },
    Pages(Pages),
}

/// What both windows draw from.
pub struct Show {
    /// The file's name.
    pub name: String,
    pub slides: Slides,
    /// The slide shown, from 0.
    pub at: usize,
    pub blank: Option<Blank>,
    pub chosen: Chosen,
    /// The notes' size, in points.
    pub notes: f32,
    pub timer: Timer,
    /// How long the slide has been shown.
    pub slide: Timer,
    /// Nobody gives it: the slides show alone and turn by themselves, keys
    /// and clicks do no more than turn them, and nothing is ever asked.
    pub unattended: bool,
    /// A slide's number being typed.
    pub typed: String,
    /// The list of keys is up.
    pub keys: bool,
    /// Where the slides can be shown: each display's name in a command,
    /// what people call it, and whether they are on it.
    pub screens: Vec<(String, String, bool)>,
    /// They are in a window, not on all of a display.
    pub windowed: bool,
    /// The font families there are, as Title Font's and Text Font's
    /// submenus: empty until they have been read.
    pub families: [Vec<Menu>; 2],
    /// The receiver they are on.
    pub receiver: Option<String>,
    /// A display showing the same picture as the speaker's.
    pub mirrored: Option<String>,
    /// Only the slides show: there is no speaker's view to say anything.
    pub alone: bool,
    /// Counted up with each change to what is drawn.
    pub turn: u64,
}

impl Show {
    pub fn count(&self) -> usize {
        match &self.slides {
            Slides::Markdown { deck, .. } => deck.slides.len(),
            Slides::Pages(pages) => pages.infos.len(),
        }
    }

    pub fn title(&self, i: usize) -> &str {
        match &self.slides {
            Slides::Markdown { deck, .. } => deck.slides.get(i).map_or("", |s| &s.title),
            Slides::Pages(pages) => pages.infos.get(i).map_or("", |p| &p.title),
        }
    }

    pub fn words(&self, i: usize) -> String {
        match &self.slides {
            Slides::Markdown { deck, .. } => deck.slides.get(i).map(|s| slides::words(&s.blocks)).unwrap_or_default(),
            Slides::Pages(pages) => pages.infos.get(i).map(|p| p.words.clone()).unwrap_or_default(),
        }
    }

    pub fn notes_of(&self, i: usize) -> &[olo_preview::doc::Block] {
        match &self.slides {
            Slides::Markdown { deck, .. } => deck.slides.get(i).map_or(&[], |s| &s.notes),
            Slides::Pages(pages) => pages.infos.get(i).map_or(&[], |p| &p.notes),
        }
    }

    /// Whether all of slide `i` shows (a page always does).
    pub fn fits(&self, i: usize) -> bool {
        match &self.slides {
            Slides::Markdown { pages, .. } => pages.get(i).is_none_or(|p| p.fits),
            Slides::Pages(_) => true,
        }
    }

    /// Whether something on slide `i` would move in PowerPoint.
    pub fn animated(&self, i: usize) -> bool {
        matches!(&self.slides, Slides::Pages(pages) if pages.infos.get(i).is_some_and(|p| p.animated))
    }

    /// Slide `i`'s size in units of its own.
    pub fn size(&self, i: usize) -> (f32, f32) {
        match &self.slides {
            Slides::Markdown { deck, .. } => (deck.settings.width(), slides::HEIGHT),
            Slides::Pages(pages) => pages.infos.get(i).map_or((16.0, 9.0), |p| p.size),
        }
    }

    /// A Markdown document's slides: a PDF's or a PowerPoint deck's pages
    /// have a look and an order of their own.
    pub fn deck(&self) -> Option<&Deck> {
        self.slides.deck()
    }

    /// The look its slides have: the one chosen, the document's, or the
    /// desktop's.
    pub fn look(&self) -> Look {
        let dark = |dark: bool| if dark { Look::Dark } else { Look::Light };
        self.chosen.dark.map(dark).or(self.deck().and_then(|d| d.settings.look)).unwrap_or_else(|| dark(theme::palette().is_dark()))
    }

    /// How long the talk is to take.
    pub fn length(&self) -> Option<Duration> {
        let minutes = self.chosen.minutes.or(self.deck().and_then(|d| d.settings.minutes)).filter(|m| *m > 0)?;
        Some(Duration::from_secs(u64::from(minutes) * 60))
    }

    /// How many seconds slide `i` shows before the next one does by
    /// itself.
    pub fn advance(&self, i: usize) -> Option<u32> {
        let said = || self.deck().and_then(|d| d.slides.get(i).and_then(|s| s.advance).or(d.settings.advance));
        self.chosen.advance.or_else(said).or(self.unattended.then_some(UNATTENDED_ADVANCE)).filter(|s| *s > 0)
    }

    /// Whether the first slide follows the last.
    pub fn repeats(&self) -> bool {
        self.chosen.repeats.or(self.deck().and_then(|d| d.settings.repeats)).unwrap_or(self.unattended)
    }

    /// The slide after the one shown.
    pub fn next(&self) -> Option<usize> {
        Some(self.at + 1).filter(|i| *i < self.count()).or((self.repeats() && self.count() > 1).then_some(0))
    }

    pub fn previous(&self) -> Option<usize> {
        self.at.checked_sub(1).or((self.repeats() && self.count() > 1).then(|| self.count() - 1))
    }

    /// How long until the next slide shows by itself, if it does: not
    /// while the timer is paused or the screen is blank.
    pub fn turns_in(&self) -> Option<Duration> {
        let turns = !self.timer.paused() && self.blank.is_none() && self.next().is_some();
        let advance = self.advance(self.at).filter(|_| turns)?;
        Some(Duration::from_secs(advance.into()).saturating_sub(self.slide.spent()))
    }

    /// The fonts the slides are to have that this computer hasn't.
    pub fn missing_fonts(&self) -> &[String] {
        match &self.slides {
            Slides::Markdown { missing, .. } => missing,
            Slides::Pages(_) => &[],
        }
    }

    /// What an assistant asked a question from the talk is told of it.
    fn about(&self) -> String {
        let minutes = self.timer.spent().as_secs() / 60;
        let title = self.title(self.at);
        let titled = if title.is_empty() { String::new() } else { format!(", “{title}”") };
        format!("Presenting “{}”, slide {} of {}{titled}, {minutes} minute{} in.", self.name, self.at + 1, self.count(), if minutes == 1 { "" } else { "s" })
    }

    /// Slide `at` shows from now on. (A slide turned to is a slide seen:
    /// the screen is blank no more.)
    fn turn_to(&mut self, at: usize) {
        self.at = at;
        self.typed.clear();
        self.blank = None;
        self.slide = Timer::from(Duration::ZERO, self.timer.paused());
    }

    /// Counts the slide's time while it shows and the timer runs.
    fn count_slide(&mut self) {
        let counts = !self.timer.paused() && self.blank.is_none();
        if counts == self.slide.paused() {
            self.slide.toggle();
        }
    }

    /// Where the talk is, as the speaker and agents read it: “Slide 4 of 18”.
    pub fn place(&self) -> String {
        olo_kit::tr!("Slide {} of {}", self.at + 1, self.count())
    }
}

/// Has a window of the talk say what is presented for as long as it is
/// (`Show::about`).
fn say_about(cx: &mut WindowCx, show: &Rc<RefCell<Show>>) {
    let show = Rc::downgrade(show);
    olo_kit::agent::about_from(cx, move |_| Some(show.upgrade()?.borrow().about()));
}

/// The document's slides laid out, on a worker: every line broken before
/// the first one shows. Pictures were as `before` says, if it shows
/// already.
fn open(path: &Path, level: Option<u8>, unattended: bool, before: &Pictures, tell: olo_kit::Messenger<DocMsg>, talk: u64) -> Result<Slides, String> {
    if slides::presents(path) {
        let mut deck = slides::read_again(path, level, before)?;
        // (A talk asks: `ask_level`.)
        if let Some(sections) = deck.sections.filter(|_| unattended && level.is_none()) {
            deck = slides::read_again(path, Some(sections), before)?;
        }
        if deck.slides.is_empty() {
            return Err(olo_kit::words::tr("This document has nothing in it to show.").into());
        }
        let names_fonts = deck.settings.names_fonts();
        let missing = fonts::settle(&mut deck.settings);
        let pages = deck.slides.iter().map(|s| lay_out(s, &deck.settings)).collect();
        return Ok(Slides::Markdown { deck, pages, names_fonts, missing });
    }
    pages::open(path, move |of, told| {
        tell.send(DocMsg::Talk(talk, Word::Page(of, told)));
    })
    .map(Slides::Pages)
}

/// What a talk's workers say, with the talk's number.
pub enum Word {
    /// The document read, the displays there are and which the document's
    /// window is on.
    Ready(Result<Slides, String>, Displays, Box<Start>),
    /// The document read again ([`Talk::read`]), this many times now.
    Again(Result<Slides, String>, u64),
    /// The file an unattended talk waits for changed.
    File,
    /// A picture on the slides changed.
    Picture,
    /// Every font family there is, for the menus.
    Families(Vec<String>),
    /// Of the pages opened with this number.
    Page(u64, Told),
    /// The displays there are now, one having come, gone or changed.
    Displays(Displays),
    /// A receiver's screen is this many pixels, or it stopped (None).
    Receiver(Option<(u32, u32)>),
    /// What was asked of AirPlay is done.
    Shown,
    /// Another document's talk has taken this one's place.
    Over,
}

/// A talk under way, the document's window's.
pub struct Talk {
    id: u64,
    pub show: Rc<RefCell<Show>>,
    slides: LocalWindow<SlidesView>,
    /// None while only the slides show.
    presenter: Option<LocalWindow<PresenterView>>,
    displays: Displays,
    /// Every display the talk has had: one that comes back takes its place
    /// again, a new one is asked about.
    had: Vec<Display>,
    /// The display chosen for the slides.
    on: Option<String>,
    swapped: bool,
    /// On one display: the presenter view is in front.
    flipped: bool,
    /// The slides and the presenter view are windows like any other: a
    /// call shares the slides' while the call itself stays in sight. They
    /// stay where they are put, whatever displays come and go.
    windowed: bool,
    /// What app_server knows its windows by when they come back after an
    /// upgrade (`WindowOptions::restore_key`). A number of its own: by
    /// title they could be put where those of an earlier talk were.
    key: u64,
    /// How many times the document was read again, and the line whose slide
    /// shows once the last of them is there. (None: the slide's number.)
    read: u64,
    line: Option<usize>,
    /// It is being read, and it or a picture changed meanwhile.
    reading: bool,
    missed: bool,
    /// The pictures on the slides, followed. (The document's window
    /// follows the document.)
    pictures: Option<watch::Watch>,
    /// When the next slide shows by itself.
    due: Option<TimerId>,
    /// When an unattended talk's list of keys goes.
    keys_over: Option<TimerId>,
    receiver: Option<Receiver>,
}

/// The presenter view's size in a window, and the least it can be.
const PRESENTER: (f32, f32) = (1100.0, 700.0);
const PRESENTER_LEAST: (f32, f32) = (880.0, 500.0);

/// The most a talk's windows take of the display `cx`'s window is on: a
/// call has to stay in sight beside them.
fn window_room(cx: &WindowCx) -> (f32, f32) {
    const PART: f32 = 0.7;
    cx.display_bounds().map_or((1280.0 * PART, 800.0 * PART), |b| (f32::from(b.size.width) * PART, f32::from(b.size.height) * PART))
}

/// How large slides of the shape `of` are in a window: 1920 pixels wide
/// where there is room, about as many as a call sends on.
fn slides_size(of: (f32, f32), cx: &WindowCx) -> (f32, f32) {
    let (most, shape) = (window_room(cx), of.0.max(1.0) / of.1.max(1.0));
    let width = (1920.0 / cx.scale_factor()).min(most.0).min(most.1 * shape).floor();
    (width, (width / shape).round())
}

fn presenter_size(cx: &WindowCx) -> (f32, f32) {
    let most = window_room(cx);
    (most.0.clamp(PRESENTER_LEAST.0, PRESENTER.0).floor(), most.1.clamp(PRESENTER_LEAST.1, PRESENTER.1).floor())
}

/// The talk under way. There is one at a time, whichever window gives it:
/// two would fight over the same displays.
struct UnderWay {
    id: u64,
    tell: olo_kit::Messenger<DocMsg>,
    /// The display taken out of mirroring for it, and what it mirrored.
    mirror: Option<(String, String)>,
}

static UNDER_WAY: Mutex<Option<UnderWay>> = Mutex::new(None);

/// Talk `id` begins, and the one before it, if any, ends. A display that
/// one took out of mirroring is the new talk's to put back.
fn under_way(id: u64, name: &str, tell: olo_kit::Messenger<DocMsg>, mirror: Option<(String, String)>) {
    let mut now = UNDER_WAY.lock().unwrap();
    let before = now.take();
    let mirror = mirror.or_else(|| before.as_ref().and_then(|b| b.mirror.clone()));
    *now = Some(UnderWay { id, tell, mirror });
    drop(now);
    if let Some(before) = before {
        before.tell.send(DocMsg::Talk(before.id, Word::Over));
    }
    if let Err(e) = olo_protocol::presenting::begin(name) {
        tracing::warn!("couldn't say a talk is under way: {e}");
    }
}

/// The display talk `id` took out of mirroring.
fn mirrored_before(id: u64) -> Option<(String, String)> {
    UNDER_WAY.lock().unwrap().as_ref().filter(|t| t.id == id)?.mirror.clone()
}

/// A number no other talk of this program has.
fn next_talk() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Drop for Talk {
    fn drop(&mut self) {
        let mut now = UNDER_WAY.lock().unwrap();
        if now.as_ref().is_some_and(|t| t.id == self.id) {
            *now = None;
            olo_protocol::presenting::end();
        }
    }
}

impl Talk {
    fn slides_title(name: &str) -> String {
        olo_kit::tr!("Slides: {}", name)
    }

    fn presenter_title(name: &str) -> String {
        olo_kit::tr!("Presenter View: {}", name)
    }

    fn places(&self) -> Places {
        self.displays.places(self.on.as_deref(), self.swapped)
    }

    /// Both windows draw what is shown now.
    fn changed(&self, cx: &mut WindowCx) {
        self.show.borrow_mut().turn += 1;
        self.slides.update(cx, |_, cx| cx.invalidate());
        if let Some(presenter) = &self.presenter {
            presenter.update(cx, |_, cx| cx.invalidate());
        }
    }

    fn saved(&self) -> Saved {
        let show = self.show.borrow();
        Saved {
            slide: show.at,
            blank: show.blank,
            spent_ms: show.timer.spent().as_millis() as u64,
            paused: show.timer.paused(),
            chosen: show.chosen,
            notes: show.notes,
            on: self.on.clone(),
            here: self.displays.here.clone(),
            swapped: self.swapped,
            flipped: self.flipped,
            windowed: self.windowed,
            unattended: show.unattended,
            key: self.key,
            mirror: mirrored_before(self.id),
        }
    }
}

/// The files a command line names, and the talk it asks for from them:
/// `--present [--slide N | --at-line N] [--on DISPLAY] [--window | --unattended]
/// [--slide-level N] [--minutes N] [--advance SECONDS] [--light | --dark]`.
pub fn asked_for(args: &[String]) -> (Vec<&String>, Option<Start>) {
    let (mut files, mut start, mut present) = (Vec::new(), Start::default(), false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--present" => present = true,
            "--slide" => start.at = args.next().and_then(|n| n.parse::<usize>().ok()).map_or(start.at, |n| At::Slide(n.saturating_sub(1))),
            "--at-line" => start.at = args.next().and_then(|n| n.parse().ok()).map_or(start.at, At::Line),
            "--on" => start.on = args.next().cloned(),
            "--window" => start.windowed = true,
            "--unattended" => start.unattended = true,
            "--slide-level" => start.chosen.level = args.next().and_then(|n| level(n)),
            "--minutes" => start.chosen.minutes = args.next().and_then(|n| n.parse().ok()),
            "--advance" => start.chosen.advance = args.next().and_then(|n| slides::seconds(n)),
            "--light" => start.chosen.dark = Some(false),
            "--dark" => start.chosen.dark = Some(true),
            a if a.starts_with("--") => {}
            _ => files.push(arg),
        }
    }
    (files, present.then_some(start))
}

/// A heading level that can start slides.
pub fn level(said: &str) -> Option<u8> {
    said.parse().ok().filter(|l| (1..=6).contains(l))
}

/// A PDF of the slides written, or why not.
pub struct Written {
    to: PathBuf,
    notes: bool,
    /// Where slides start and where its sections are, with nothing
    /// written: the person is asked first ([`ask_level`]).
    end: Result<Option<(u8, u8)>, String>,
}

/// Writes the slides of the Markdown document at `of` to `to`, as a PDF.
fn write_pdf(of: &Path, to: PathBuf, notes: bool, level: Option<u8>) -> Written {
    let end = slides::read(of, level).and_then(|deck| {
        if level.is_none()
            && let Some(sections) = deck.sections
        {
            return Ok(Some((deck.level, sections)));
        }
        olo_preview::edit::publish_bytes(&export::pdf(deck, notes)?, &to, &olo_preview::edit::Put::Over, None).map_err(|e| e.to_string())?;
        Ok(None)
    });
    Written { to, notes, end }
}

/// Asks, over `cx`'s window, where slides start in a document whose
/// sections would all be on one ([`Deck::sections`]), before anyone else
/// sees it. `then` gets the level chosen, unless it was cancelled.
fn ask_level(name: &str, now: u8, sections: u8, cx: &mut WindowCx, then: impl Fn(u8, &mut WindowCx) + 'static) {
    let mark = |level: u8| "#".repeat(level.into());
    let message = format!(
        "{}\n\n{}",
        olo_kit::tr!("The “{}” sections of “{}” are all on one slide, because only “{}” starts a new one.", mark(sections), name, mark(now)),
        olo_kit::tr!("To always start one at “{}”, put “slide-level: {}” in the document’s front matter.", mark(sections), sections)
    );
    let split = olo_kit::tr!("Start a Slide at Each “{}”", mark(sections));
    open_alert(cx, "Present", "info", &message, &["Cancel", "Keep on One Slide", &split], move |choice, cx| match choice {
        Some(1) => then(now, cx),
        Some(2) => then(sections, cx),
        _ => {}
    });
}

impl Doc {
    /// Whether the file is one Present makes slides of (Markdown).
    pub fn path_presents(&self) -> bool {
        slides::presents(&self.path)
    }

    /// Present's items for the View menu; in a talk, the talk's.
    pub fn present_items(&self, menu: Menu, cx: &WindowCx) -> Menu {
        if self.shared.look {
            return menu;
        }
        match &self.talk {
            Some(talk) => view_items(menu.item("Stop Presenting", "end-talk").separator(), &talk.show.borrow()),
            None => menu
                .item("Present", "present")
                .enabled(self.presents(cx))
                .item("Present from Current Slide", "present-here")
                .enabled(self.presents(cx))
                .item("Present in a Window", "present-in-window")
                .enabled(self.presents(cx))
                .item("Present Unattended…", "present-unattended")
                .enabled(self.presents(cx)),
        }
    }

    /// Whether what the window shows can be presented.
    pub fn presents(&self, cx: &WindowCx) -> bool {
        match &self.content {
            Content::Pdf(v) => v.read(cx).loaded(),
            Content::Other(p) => p.read(cx).pages_shown().is_some() || (slides::presents(&self.path) && p.read(cx).has_text()),
            _ => false,
        }
    }

    /// The slide the window is at, for Present from Current Slide.
    pub fn at_now(&self, cx: &WindowCx) -> At {
        match &self.content {
            Content::Pdf(v) => At::Slide(v.read(cx).current_page),
            Content::Other(p) => match p.read(cx).pages_shown() {
                Some((_, page)) => At::Slide(page),
                None => At::Block(p.read(cx).block_in_view(cx)),
            },
            _ => At::First,
        }
    }

    /// Presents the file (from `start`), or, in a talk already, goes to
    /// the slide asked for.
    pub fn present(&mut self, start: Start, cx: &mut Cx<Self>) {
        self.waits_for_file = None;
        // (One with somebody there to give it and one without are started
        // differently: it begins anew.)
        if self.talk.as_ref().is_some_and(|t| t.show.borrow().unattended != start.unattended) {
            self.finish_talk(cx);
        }
        if let Some(talk) = &mut self.talk {
            if start.on.is_some() {
                (talk.on, talk.windowed) = (start.on, false);
            }
            talk.windowed |= start.windowed;
            // (Present again, a clicker's F5 say: it goes on where it is.)
            if start.at != At::First {
                let at = talk.show.borrow().slides.at(start.at);
                self.go_to_slide(at, cx);
            }
            return self.place_talk(cx);
        }
        self.next_talk = next_talk();
        if start.unattended && !start.asks {
            // (Followed from before it is read, so that a file put there
            // meanwhile is seen.)
            let (id, tell) = (self.next_talk, cx.messenger());
            let watch = watch::watch(vec![self.path.clone()], move |_| {
                tell.send(DocMsg::Talk(id, Word::File));
            });
            self.waits_for_file = Some(Waiting { start: start.clone(), reading: true, missed: false, _watch: watch });
        }
        self.read_slides(self.next_talk, start, 0, cx);
    }

    /// The file an unattended talk waits for may be there: read, or once
    /// more after the reading under way.
    fn look_for_file(&mut self, cx: &mut Cx<Self>) {
        let Some(waiting) = &mut self.waits_for_file else { return };
        waiting.missed = waiting.reading;
        if !std::mem::replace(&mut waiting.reading, true) {
            let start = waiting.start.clone();
            self.read_slides(self.next_talk, start, 0, cx);
        }
    }

    /// Reads the file and the displays for talk `id`. Which display the
    /// window is on decides where the notes go, and a window that opened
    /// just now is on none until it has drawn: that is waited for, a few
    /// frames at most.
    fn read_slides(&mut self, id: u64, start: Start, waited: u32, cx: &mut Cx<Self>) {
        const FRAMES: u32 = 30;
        if id != self.next_talk {
            return;
        }
        let here = start.back.as_ref().and_then(|b| b.here.clone()).or_else(|| places::display_of(cx));
        if here.is_none() && waited < FRAMES {
            let doc = cx.view_ref();
            cx.on_next_frame(move |cx| doc.update(cx, move |d, cx| d.read_slides(id, start, waited + 1, cx)));
            return;
        }
        let (path, tell) = (self.path.clone(), cx.messenger());
        let level = start.back.as_ref().map_or(start.chosen, |b| b.chosen).level;
        let unattended = start.unattended;
        cx.work(move || Word::Ready(open(&path, level, unattended, &Pictures::default(), tell, id), Displays::read(here), Box::new(start)), move |word| DocMsg::Talk(id, word));
    }

    pub fn talk_word(&mut self, id: u64, word: Word, cx: &mut Cx<Self>) {
        if id != self.next_talk {
            return;
        }
        match word {
            // (Nobody is there to be told: it shows once the file can be.)
            Word::Ready(Err(why), _, start) if start.unattended && !start.asks => {
                tracing::warn!("the unattended talk waits for {}: {why}", self.path.display());
                if let Some(waiting) = &mut self.waits_for_file {
                    waiting.reading = false;
                    if waiting.missed {
                        self.look_for_file(cx);
                    }
                }
            }
            Word::Ready(Err(why), ..) => self.error(olo_kit::tr!("“{}” can’t be presented. {}", super::file_name(&self.path), why), cx),
            Word::Ready(Ok(slides), displays, start) => {
                let missed = self.waits_for_file.take().is_some_and(|w| w.missed);
                self.begin_talk(id, slides, displays, *start, cx);
                if missed {
                    self.changed_on_disk(cx);
                }
            }
            Word::File => self.look_for_file(cx),
            // (A save that can't be read, half written say: what was read
            // before stays up.)
            Word::Again(Err(why), read) => {
                tracing::warn!("the slides stay as they were: {why}");
                if let Some(talk) = self.talk.as_mut().filter(|t| t.read == read) {
                    talk.line = None;
                    self.was_read(cx);
                }
            }
            Word::Again(Ok(slides), read) => {
                // (Only the last asked for: an earlier one is of a level or
                // a font chosen before.)
                let Some(talk) = self.talk.as_mut().filter(|t| t.read == read) else { return };
                {
                    let mut show = talk.show.borrow_mut();
                    if let Some(line) = talk.line.take() {
                        show.at = slides.at(At::Line(line));
                    }
                    let before = std::mem::replace(&mut show.slides, slides);
                    if let (Slides::Pages(now), Slides::Pages(before)) = (&mut show.slides, before) {
                        now.after(before);
                    }
                    let last = show.count().saturating_sub(1);
                    if show.at > last {
                        show.turn_to(last);
                    }
                }
                self.follow_pictures(cx);
                self.talk_changed(cx);
                self.was_read(cx);
            }
            Word::Picture => self.changed_on_disk(cx),
            Word::Families(families) => {
                let Some(talk) = &self.talk else { return };
                talk.show.borrow_mut().families = [TITLE_FONT, TEXT_FONT].map(|command| families::menus(&families, command));
                cx.invalidate();
            }
            Word::Page(of, told) => {
                let Some(talk) = &self.talk else { return };
                match &mut talk.show.borrow_mut().slides {
                    Slides::Pages(pages) if pages.number == of => pages.told(told),
                    // (Of the file as it was before a change.)
                    _ => return,
                }
                self.talk_changed(cx);
            }
            Word::Displays(displays) => self.displays_are(displays, cx),
            Word::Receiver(Some(screen)) => self.receiver_screen(screen, cx),
            Word::Receiver(None) => self.receiver_gone(cx),
            Word::Shown => {}
            Word::Over => self.finish_talk(cx),
        }
    }

    fn begin_talk(&mut self, id: u64, slides: Slides, displays: Displays, start: Start, cx: &mut Cx<Self>) {
        if start.asks {
            return ask::ask(cx.view_ref(), start, slides.deck(), displays, cx);
        }
        if start.back.is_some() || start.unattended {
            return self.open_talk(id, slides, displays, start, cx);
        }
        if start.chosen.level.is_none()
            && let Slides::Markdown { deck, .. } = &slides
            && let Some(sections) = deck.sections
        {
            let doc = cx.view_ref();
            return ask_level(&super::file_name(&self.path), deck.level, sections, cx, move |level, cx| {
                let mut start = start.clone();
                start.chosen.level = Some(level);
                doc.update(cx, move |d, cx| d.read_slides(id, start, 0, cx));
            });
        }
        // Mirrored, the room would see the notes: asked first.
        if let Some(mirror) = displays.mirrors.first().cloned() {
            let doc = cx.view_ref();
            let pending = RefCell::new(Some((slides, displays, start)));
            let message = format!(
                "{}\n\n{}",
                olo_kit::tr!("“{}” shows the same picture as this display, so the audience would see your notes.", mirror.label),
                olo_kit::words::tr("Viewer can use it as a separate display for this talk and mirror it again when the talk ends.")
            );
            open_alert(cx, "Present", "warning", &message, &["Cancel", "Keep Mirroring", "Use Separate Displays"], move |choice, cx| {
                let Some((slides, displays, start)) = pending.borrow_mut().take() else { return };
                let (choice, mirror) = (*choice, mirror.clone());
                doc.update(cx, move |d, cx| match choice {
                    Some(1) => d.open_talk(id, slides, displays, start, cx),
                    Some(2) => {
                        d.open_talk(id, slides, displays, start, cx);
                        d.separate(mirror, cx);
                    }
                    _ => {}
                });
            });
            return;
        }
        self.open_talk(id, slides, displays, start, cx);
    }

    /// The talk's windows.
    fn open_talk(&mut self, id: u64, slides: Slides, displays: Displays, start: Start, cx: &mut Cx<Self>) {
        if self.talk.is_some() || id != self.next_talk {
            return;
        }
        let name = super::file_name(&self.path);
        let chosen = start.back.as_ref().map_or(start.chosen, |b| b.chosen);
        let back = start.back.unwrap_or_default();
        let mut show = Show {
            name: name.clone(),
            at: 0,
            blank: back.blank,
            chosen,
            notes: if back.notes > 0.0 { back.notes.clamp(NOTES_SIZES.0, NOTES_SIZES.1) } else { NOTES },
            timer: Timer::from(Duration::from_millis(back.spent_ms), back.paused),
            slide: Timer::from(Duration::ZERO, back.paused),
            unattended: start.unattended,
            typed: String::new(),
            keys: false,
            screens: Vec::new(),
            windowed: false,
            families: Default::default(),
            receiver: None,
            mirrored: None,
            alone: true,
            turn: 0,
            slides,
        };
        show.at = show.slides.at(start.at).max(back.slide).min(show.count().saturating_sub(1));
        let show = Rc::new(RefCell::new(show));
        let on = start.on.or(back.on);
        let places = displays.places(on.as_deref(), back.swapped);
        let doc = cx.view_ref();
        say_about(cx, &show);
        let (shown, of) = (show.clone(), doc);
        // (Floating: a talk's windows are no tab beside the document's, which
        // would give them its size once they leave full screen.)
        let windowed = (start.windowed || back.windowed) && !start.unattended;
        let key = Some(back.key).filter(|key| *key != 0).unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64);
        let (width, height) = { slides_size(show.borrow().size(0), cx) };
        let mut options = WindowOptions::new(Talk::slides_title(&name), width, height).no_parent().floating().restore_key(format!("slides-{key}"));
        if !windowed {
            options = options.fullscreen_on(places.slides.clone());
        }
        let Some(slides) = olo_kit::open_window_here(cx, options, move |cx| SlidesView::new(shown, of, cx)) else { return };
        under_way(id, &name, cx.messenger(), back.mirror);
        let markdown = show.borrow().deck().is_some();
        self.talk = Some(Talk {
            id,
            show,
            slides,
            presenter: None,
            had: displays.shown.clone(),
            displays,
            on,
            swapped: back.swapped,
            flipped: back.flipped,
            windowed,
            key,
            read: 0,
            line: None,
            reading: false,
            missed: false,
            pictures: None,
            due: None,
            keys_over: None,
            receiver: None,
        });
        self.follow_pictures(cx);
        if places.presenter.is_some() || back.flipped || windowed {
            self.open_presenter(places.presenter.or(places.slides), cx);
        }
        self.say_places(cx);
        if markdown {
            let text = olo_kit::text_system();
            cx.work(move || Word::Families(families::installed(&text)), move |word| DocMsg::Talk(id, word));
        }
    }

    /// Brings the presenter view forward, on all of the display `on`
    /// unless the talk is in windows. (An unattended one has none.)
    fn open_presenter(&mut self, on: Option<String>, cx: &mut Cx<Self>) {
        let doc = cx.view_ref();
        let Some(talk) = self.talk.as_mut().filter(|t| !t.show.borrow().unattended) else { return };
        let (windowed, key) = (talk.windowed, talk.key);
        match &talk.presenter {
            Some(window) => drop(window.with(cx, |cx| {
                if windowed {
                    cx.leave_full_screen();
                } else {
                    cx.fill_display(on);
                }
                cx.activate_window();
            })),
            None => {
                let show = talk.show.clone();
                let title = Talk::presenter_title(&show.borrow().name);
                let (width, height) = presenter_size(cx);
                let mut options = WindowOptions::new(title, width, height).min_size(PRESENTER_LEAST.0, PRESENTER_LEAST.1).no_parent().floating().restore_key(format!("presenter-{key}"));
                if !windowed {
                    options = options.fullscreen_on(on);
                }
                talk.presenter = olo_kit::open_window_here(cx, options, move |cx| PresenterView::new(show, doc, cx));
            }
        }
    }

    /// Puts the talk's windows on the displays they belong on now.
    fn place_talk(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &self.talk else { return };
        let places = talk.places();
        let (slides, receiver, flipped) = (talk.slides, talk.receiver.is_some(), talk.flipped);
        if talk.windowed {
            slides.with(cx, |cx| cx.leave_full_screen());
            self.open_presenter(None, cx);
        } else if receiver {
            // The slides are a window of the receiver's size, the
            // presenter view all the speaker sees.
            let on = places.presenter.or(places.slides);
            self.open_presenter(on, cx);
        } else {
            match places.presenter {
                Some(presenter) => {
                    slides.with(cx, |cx| cx.fill_display(places.slides));
                    self.open_presenter(Some(presenter), cx);
                }
                // One display: the one in front.
                None if flipped => self.open_presenter(places.slides, cx),
                None => {
                    slides.with(cx, |cx| {
                        cx.fill_display(places.slides);
                        cx.activate_window();
                    });
                    self.close_presenter(cx);
                }
            }
        }
        self.say_places(cx);
    }

    /// The windows shown fill their displays again, whichever is in front.
    fn fill_again(&self, cx: &mut Cx<Self>) {
        let Some(talk) = self.talk.as_ref().filter(|t| !t.windowed) else { return };
        let places = talk.places();
        let alone = places.presenter.is_none();
        if talk.receiver.is_none() && !(alone && talk.flipped) {
            talk.slides.with(cx, |cx| cx.fill_display(places.slides.clone()));
        }
        if let Some(presenter) = &talk.presenter {
            presenter.with(cx, |cx| cx.fill_display(places.presenter.or(places.slides)));
        }
    }

    /// Has the windows and the menus know where everything is now.
    fn say_places(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &self.talk else { return };
        {
            let slides = talk.places().slides;
            let displays = &talk.displays;
            let mut show = talk.show.borrow_mut();
            show.screens = displays.shown.iter().map(|d| (d.name.clone(), displays.listed(d), talk.receiver.is_none() && !talk.windowed && slides.as_deref() == Some(&d.name))).collect();
            show.windowed = talk.windowed;
            show.receiver = talk.receiver.as_ref().map(|r| r.key.clone());
            show.mirrored = talk.displays.mirrors.first().map(|m| m.label.clone());
            show.alone = talk.presenter.is_none();
        }
        self.talk_changed(cx);
        cx.invalidate();
    }

    /// What the talk shows, or how, is another: both windows draw it, and
    /// the time until the next slide is counted from what holds now.
    fn talk_changed(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        talk.changed(cx);
        if let Some(due) = talk.due.take() {
            cx.cancel(due);
        }
        let turns_in = {
            let mut show = talk.show.borrow_mut();
            show.count_slide();
            show.turns_in()
        };
        talk.due = turns_in.map(|left| cx.after_do(left, Self::turn_by_itself));
    }

    /// The slide's time is over.
    fn turn_by_itself(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        talk.due = None;
        let show = talk.show.clone();
        let (next, typed) = (show.borrow().next(), show.borrow().typed.clone());
        if let Some(next) = next {
            self.go_to_slide(next, cx);
            // (A number half typed is the speaker's still.)
            show.borrow_mut().typed = typed;
        }
    }

    /// An unattended talk's list of keys, brought up now, goes by itself.
    fn put_keys_away(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        if let Some(over) = talk.keys_over.take() {
            cx.cancel(over);
        }
        if talk.show.borrow().keys {
            talk.keys_over = Some(cx.after_do(UNATTENDED_KEYS, |d, cx| {
                if let Some(talk) = &mut d.talk {
                    talk.keys_over = None;
                    talk.show.borrow_mut().keys = false;
                    d.talk_changed(cx);
                }
            }));
        }
    }

    /// Follows the pictures the slides name now.
    fn follow_pictures(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        let named: Vec<PathBuf> = talk.show.borrow().deck().map(|d| d.pictures.keys().cloned().collect()).unwrap_or_default();
        match &talk.pictures {
            Some(watch) => watch.set(named),
            None if named.is_empty() => {}
            None => {
                let (id, tell) = (talk.id, cx.messenger());
                talk.pictures = watch::watch(named, move |_| {
                    tell.send(DocMsg::Talk(id, Word::Picture));
                });
            }
        }
    }

    fn close_presenter(&mut self, cx: &mut Cx<Self>) {
        if let Some(window) = self.talk.as_mut().and_then(|t| t.presenter.take()) {
            window.close(cx);
        }
    }

    /// A display came, went or changed: which there are is asked on a
    /// worker.
    pub fn talk_displays_changed(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &self.talk else { return };
        let (id, here) = (talk.id, talk.displays.here.clone());
        cx.work(move || Word::Displays(Displays::read(here)), move |word| DocMsg::Talk(id, word));
    }

    fn displays_are(&mut self, displays: Displays, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        if displays == talk.displays {
            // (One that went and was back before it could be asked about
            // took its window out of full screen all the same.)
            return self.fill_again(cx);
        }
        let before = std::mem::replace(&mut talk.displays, displays);
        let come = talk.displays.shown.iter().find(|d| !before.shown.contains(d)).cloned();
        let new = come.as_ref().is_some_and(|d| !talk.had.contains(d));
        talk.had.extend(come.clone().filter(|_| new));
        if talk.windowed {
            return self.say_places(cx);
        }
        let one = talk.displays.shown.len() < 2;
        if one {
            // Only the slides on what is left: it may be the room's.
            (talk.swapped, talk.flipped) = (false, false);
        }
        let asked = mirrored_before(talk.id).is_some_and(|(name, _)| come.as_ref().is_some_and(|c| c.name == *name));
        match come {
            // The one the talk itself took out of mirroring.
            Some(_) if asked => self.place_talk(cx),
            Some(display) if new && before.shown.len() == 1 && talk.receiver.is_none() && !talk.show.borrow().unattended => {
                let (doc, slides, name) = (cx.view_ref(), talk.slides, display.name);
                let message = olo_kit::tr!("“{}” is connected. Show the slides on it, with your notes on this display?", display.label);
                let front = talk.presenter;
                let choose = move |choice: &Option<usize>, cx: &mut WindowCx| {
                    let (yes, name) = (*choice == Some(1), name.clone());
                    doc.update(cx, move |d, cx| {
                        if yes {
                            d.show_on(name, cx);
                        }
                    });
                };
                let ask = |cx: &mut WindowCx| open_alert(cx, "Present", "info", &message, &["Not Now", "Show Slides There"], choose);
                match front {
                    Some(window) => window.with(cx, ask),
                    None => slides.with(cx, ask),
                };
            }
            _ => self.place_talk(cx),
        }
    }

    fn show_on(&mut self, name: String, cx: &mut Cx<Self>) {
        self.stop_receiver();
        if let Some(talk) = &mut self.talk {
            (talk.on, talk.swapped, talk.windowed) = (Some(name), false, false);
        }
        self.place_talk(cx);
    }

    /// Takes a mirrored display out of mirroring for the talk.
    fn separate(&mut self, mirror: places::Mirror, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        let id = talk.id;
        if let Some(now) = UNDER_WAY.lock().unwrap().as_mut().filter(|t| t.id == id) {
            now.mirror = Some((mirror.name.clone(), mirror.of));
        }
        let here = talk.displays.here.clone();
        cx.work(
            move || {
                places::mirror(&mirror.name, "");
                Word::Displays(Displays::read(here))
            },
            move |word| DocMsg::Talk(id, word),
        );
    }

    fn go_to_slide(&mut self, at: usize, cx: &mut Cx<Self>) {
        let Some(talk) = &self.talk else { return };
        {
            let mut show = talk.show.borrow_mut();
            let last = show.count().saturating_sub(1);
            show.turn_to(at.min(last));
        }
        self.talk_changed(cx);
        cx.invalidate();
    }

    /// Does what a key, a menu or an agent asks of the talk. False if
    /// `command` is none of the talk's.
    pub fn talk_command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "present" => {
                self.present(Start::default(), cx);
                return true;
            }
            "present-here" => {
                let at = self.at_now(cx);
                if self.talk.is_none() {
                    self.present(Start { at, ..Default::default() }, cx);
                }
                return true;
            }
            "present-in-window" => {
                self.present(Start { windowed: true, ..Default::default() }, cx);
                return true;
            }
            "present-unattended" => {
                self.present(Start { unattended: true, asks: self.talk.is_none(), ..Default::default() }, cx);
                return true;
            }
            _ => {}
        }
        let Some(talk) = &self.talk else { return false };
        let show = talk.show.clone();
        let (at, next, previous, last, unattended) = {
            let show = show.borrow();
            (show.at, show.next(), show.previous(), show.count().saturating_sub(1), show.unattended)
        };
        match command {
            "next-slide" => self.go_to_slide(next.unwrap_or(at), cx),
            "previous-slide" => self.go_to_slide(previous.unwrap_or(at), cx),
            "first-slide" => self.go_to_slide(0, cx),
            "last-slide" => self.go_to_slide(last, cx),
            "end-talk" => self.end_talk(cx),
            // (There is no presenter view to swap with, or to stand beside.)
            "swap-displays" | "slides-in-window" if unattended => {}
            "swap-displays" => {
                let Some(talk) = &mut self.talk else { return true };
                if talk.receiver.is_some() {
                    return true;
                }
                // (In windows: the one that isn't in front comes there.)
                if talk.windowed {
                    if let Some(presenter) = talk.presenter {
                        let front = presenter.with(cx, |cx| cx.is_window_active()).unwrap_or(false);
                        let activate = |cx: &mut WindowCx| cx.activate_window();
                        let _ = if front { talk.slides.with(cx, activate) } else { presenter.with(cx, activate) };
                    }
                    return true;
                }
                if talk.displays.shown.len() > 1 {
                    talk.swapped = !talk.swapped
                } else {
                    talk.flipped = !talk.flipped
                }
                self.place_talk(cx);
            }
            "slides-in-window" => {
                let windowed = !talk.windowed;
                self.stop_receiver();
                if let Some(talk) = &mut self.talk {
                    talk.windowed = windowed;
                }
                self.place_talk(cx);
            }
            "scroll-notes-up" | "scroll-notes-down" => {
                if let Some(presenter) = &talk.presenter {
                    presenter.update(cx, |v, cx| v.scroll_notes(command == "scroll-notes-down", cx));
                }
            }
            "separate-display" => {
                if let Some(mirror) = talk.displays.mirrors.first().cloned() {
                    self.separate(mirror, cx);
                }
            }
            c if let Some(n) = c.strip_prefix("go-to-slide:") => {
                if let Some(n) = n.trim().parse::<usize>().ok().filter(|n| *n > 0) {
                    self.go_to_slide(n - 1, cx);
                }
            }
            c if c.starts_with(TITLE_FONT) || c.starts_with(TEXT_FONT) => {
                if matches!(show.borrow().slides, Slides::Markdown { names_fonts: false, .. }) {
                    self.choose_font(c, cx);
                }
            }
            c if let Some(n) = c.strip_prefix("new-slide-at:") => {
                if show.borrow().deck().is_some() {
                    self.start_slides_at(level(n), cx);
                }
            }
            c if let Some(name) = c.strip_prefix("show-on:") => self.show_on(name.to_owned(), cx),
            c if let Some(command) = c.strip_prefix("talk:") => match olo_protocol::airplay::menu_command(command) {
                Some(Some(key)) => self.show_on_receiver(key.to_owned(), cx),
                Some(None) => drop(olo_protocol::airplay::open_settings()),
                None => return false,
            },
            _ => {
                {
                    let mut show = show.borrow_mut();
                    let toggled = |now: Option<Blank>, to: Blank| (now != Some(to)).then_some(to);
                    match command {
                        "black-screen" => show.blank = toggled(show.blank, Blank::Black),
                        "white-screen" => show.blank = toggled(show.blank, Blank::White),
                        "pause-timer" => show.timer.toggle(),
                        "reset-timer" => show.timer.reset(),
                        "bigger" => show.notes = (show.notes + 2.0).min(NOTES_SIZES.1),
                        "smaller" => show.notes = (show.notes - 2.0).max(NOTES_SIZES.0),
                        "light-slides" | "dark-slides" if show.deck().is_some() => show.chosen.dark = Some(command == "dark-slides"),
                        "talk-keys" => show.keys = !show.keys,
                        // (Anything but a number: as the file says.)
                        c if let Some(minutes) = c.strip_prefix("talk-length:") => show.chosen.minutes = minutes.parse().ok(),
                        c if let Some(seconds) = c.strip_prefix("turn-every:") => show.chosen.advance = seconds.parse().ok(),
                        "start-over" => show.chosen.repeats = Some(!show.repeats()),
                        c if let Some(typed) = c.strip_prefix("type-slide:") => {
                            show.typed = typed.chars().filter(char::is_ascii_digit).take(4).collect();
                        }
                        _ => return false,
                    }
                }
                if unattended && command == "talk-keys" {
                    self.put_keys_away(cx);
                }
                self.talk_changed(cx);
            }
        }
        true
    }

    /// The file changed on disk: its slides read again, the talk going on.
    pub fn talk_file_changed(&mut self, cx: &mut Cx<Self>) {
        self.look_for_file(cx);
        self.changed_on_disk(cx);
    }

    /// The document or a picture of its is another: read again, or once
    /// more after the reading under way. One written all the time is read
    /// time after time, never twice at once, and each reading shows.
    fn changed_on_disk(&mut self, cx: &mut Cx<Self>) {
        match &mut self.talk {
            Some(talk) if talk.reading => talk.missed = true,
            _ => self.read_again(None, cx),
        }
    }

    /// Headings start slides at `level` for the rest of the talk; for None
    /// where the file says, or by Pandoc's rule. What shows still does.
    fn start_slides_at(&mut self, level: Option<u8>, cx: &mut Cx<Self>) {
        let Some(talk) = &self.talk else { return };
        let line = {
            let mut show = talk.show.borrow_mut();
            show.chosen.level = level;
            show.deck().and_then(|d| d.slides.get(show.at)).map(|s| s.line)
        };
        self.read_again(line, cx);
    }

    /// The slides of documents that name no font are set in this one from
    /// now on: `font` is a menu's command.
    fn choose_font(&mut self, font: &str, cx: &mut Cx<Self>) {
        let family = |command| font.strip_prefix(command).map(|f| Some(f.to_owned()).filter(|f| !f.is_empty()));
        fonts::choose(|own| {
            if let Some(title) = family(TITLE_FONT) {
                own.title_font = title;
            } else if let Some(text) = family(TEXT_FONT) {
                own.body_font = text;
            }
        });
        self.read_again(None, cx);
    }

    fn read_again(&mut self, line: Option<usize>, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        talk.read += 1;
        talk.line = line.or(talk.line);
        (talk.reading, talk.missed) = (true, false);
        let (level, unattended, before) = {
            let show = talk.show.borrow();
            (show.chosen.level, show.unattended, show.deck().map(|d| d.pictures.clone()).unwrap_or_default())
        };
        let (id, read, path, tell) = (talk.id, talk.read, self.path.clone(), cx.messenger());
        cx.work(move || Word::Again(open(&path, level, unattended, &before, tell, id), read), move |word| DocMsg::Talk(id, word));
    }

    /// The document was read again, and is once more if it changed
    /// meanwhile ([`Doc::changed_on_disk`]).
    fn was_read(&mut self, cx: &mut Cx<Self>) {
        let Some(talk) = &mut self.talk else { return };
        talk.reading = false;
        if talk.missed {
            self.read_again(None, cx);
        }
    }

    /// Writes the document's slides to `to`, as a PDF: with each where the
    /// talk under way has it, if there is one.
    pub fn export_slides(&mut self, to: PathBuf, notes: bool, cx: &mut Cx<Self>) {
        let level = self.talk.as_ref().and_then(|t| t.show.borrow().chosen.level);
        self.write_slides(to, notes, level, cx);
    }

    fn write_slides(&mut self, to: PathBuf, notes: bool, level: Option<u8>, cx: &mut Cx<Self>) {
        let of = self.path.clone();
        cx.work(move || write_pdf(&of, to, notes, level), DocMsg::SlidesWritten);
    }

    pub fn slides_written(&mut self, Written { to, notes, end }: Written, cx: &mut Cx<Self>) {
        let (doc, name) = (cx.view_ref(), super::file_name(&self.path));
        match end {
            Ok(None) => {}
            Ok(Some((now, sections))) => ask_level(&name, now, sections, cx, move |level, cx| {
                let to = to.clone();
                doc.update(cx, move |d, cx| d.write_slides(to, notes, Some(level), cx));
            }),
            Err(why) => self.error(olo_kit::tr!("“{}” couldn't be saved. {}", super::file_name(&to), why), cx),
        }
    }

    /// Ends the talk: both windows close, a display taken out of
    /// mirroring for it mirrors again, and the document's window shows the
    /// page the talk ended on.
    pub fn end_talk(&mut self, cx: &mut Cx<Self>) {
        self.waits_for_file = None;
        if self.talk.is_some() {
            self.finish_talk(cx);
            cx.activate_window();
        }
    }

    /// The talk's end, the windows in front left as they are.
    fn finish_talk(&mut self, cx: &mut Cx<Self>) {
        self.stop_receiver();
        self.close_presenter(cx);
        let Some(talk) = self.talk.take() else { return };
        for timer in [talk.due, talk.keys_over].into_iter().flatten() {
            cx.cancel(timer);
        }
        // (What its workers still say is of a talk that is over.)
        self.next_talk = next_talk();
        let at = talk.show.borrow().at;
        if let Some((name, of)) = mirrored_before(talk.id) {
            // (Done before the program ends, if it ends with the talk.)
            olo_kit::store::edit(move || places::mirror(&name, &of));
        }
        talk.slides.close(cx);
        match &self.content {
            Content::Pdf(v) => v.update(cx, |v, cx| v.go_to_page(at, cx)),
            Content::Other(p) if p.read(cx).pages_shown().is_some() => p.update(cx, |p, cx| p.go_to_page(at, cx)),
            _ => {}
        }
        cx.invalidate();
    }

    pub fn talk_saved(&self) -> Option<Saved> {
        let waits = || self.waits_for_file.as_ref().map(|w| &w.start).map(|s| s.back.clone().unwrap_or_else(|| Saved { unattended: true, chosen: s.chosen, on: s.on.clone(), ..Default::default() }));
        self.talk.as_ref().map(Talk::saved).or_else(waits)
    }
}

impl Slides {
    pub fn deck(&self) -> Option<&Deck> {
        match self {
            Slides::Markdown { deck, .. } => Some(deck),
            Slides::Pages(_) => None,
        }
    }

    /// The slide `at` is.
    fn at(&self, at: At) -> usize {
        match (at, self) {
            (At::First, _) => 0,
            (At::Slide(i), _) => i,
            (At::Line(line), Slides::Markdown { deck, .. }) => deck.at_line(line),
            (At::Block(block), Slides::Markdown { deck, .. }) => deck.at_block(block),
            _ => 0,
        }
    }
}

/// Go's items in a talk, added to `menu`.
pub fn go_items(menu: Menu, show: &Show) -> Menu {
    let mut slides = Menu::new("Go to Slide");
    for i in 0..show.count() {
        let title = show.title(i);
        let label = if title.is_empty() { format!("{}", i + 1) } else { format!("{}. {title}", i + 1) };
        slides = slides.item(label, format!("go-to-slide:{}", i + 1)).checked(i == show.at);
    }
    menu.item("Next Slide", "next-slide")
        .keys("→")
        .enabled(show.next().is_some())
        .item("Previous Slide", "previous-slide")
        .keys("←")
        .enabled(show.previous().is_some())
        .separator()
        .item("First Slide", "first-slide")
        .keys("↖")
        .item("Last Slide", "last-slide")
        .keys("↘")
        .submenu(slides)
}

/// Where the slides can be shown: the displays, and AirPlay's receivers.
fn on_menu(show: &Show) -> Menu {
    let mut on = Menu::new("Show Slides On");
    for (name, label, here) in &show.screens {
        on = on.item(label.clone(), format!("show-on:{name}")).checked(*here);
    }
    if let Some(mirrored) = &show.mirrored {
        on = on.separator().item(olo_kit::tr!("Use “{}” as a Separate Display", mirrored), "separate-display");
    }
    on.separator().submenu(Menu::airplay("AirPlay & Chromecast", &olo_kit::airplay::paired(), "talk:"))
}

/// Where slides start: as the file or Pandoc's rule has it, or at a
/// heading level chosen for this talk.
fn level_menu(show: &Show) -> Menu {
    let said = show.deck().is_some_and(|d| d.settings.slide_level.is_some());
    let chosen = show.chosen.level;
    let mut menu = Menu::new("New Slide At").item(if said { AS_THE_FILE_SAYS } else { "Automatic" }, "new-slide-at:auto").checked(chosen.is_none()).separator();
    for level in 1..=3u8.max(chosen.unwrap_or(0)) {
        menu = menu.item("#".repeat(level.into()), format!("new-slide-at:{level}")).checked(chosen == Some(level));
    }
    menu
}

/// How long the talk is to take.
fn length_menu(show: &Show) -> Menu {
    let said = show.deck().is_some_and(|d| d.settings.minutes.is_some());
    let chosen = show.chosen.minutes;
    let mut menu = Menu::new("Talk Length");
    if said {
        menu = menu.item(AS_THE_FILE_SAYS, "talk-length:auto").checked(chosen.is_none());
    }
    menu = menu.item("None", "talk-length:0").checked(chosen == Some(0) || (chosen.is_none() && !said)).separator();
    let mut lengths = vec![5, 10, 15, 20, 30, 45, 60, 90];
    if let Some(other) = chosen.filter(|m| *m > 0 && !lengths.contains(m)) {
        lengths.push(other);
        lengths.sort_unstable();
    }
    for minutes in lengths {
        menu = menu.item(olo_kit::tr!("{} min", minutes), format!("talk-length:{minutes}")).checked(chosen == Some(minutes));
    }
    menu
}

/// How long each slide shows before the next one does by itself.
fn turn_menu(show: &Show) -> Menu {
    let said = show.deck().is_some_and(gives_times);
    let chosen = show.chosen.advance.or((show.unattended && !said).then_some(UNATTENDED_ADVANCE));
    let mut menu = Menu::new("Turn Slides");
    if said {
        menu = menu.item(AS_THE_FILE_SAYS, "turn-every:auto").checked(chosen.is_none());
    }
    menu = menu.item("By Hand", "turn-every:0").checked(chosen == Some(0) || (chosen.is_none() && !said)).separator();
    let mut every = EVERY.to_vec();
    if let Some(other) = chosen.filter(|s| *s > 0 && !every.contains(s)) {
        every.push(other);
        every.sort_unstable();
    }
    for seconds in every {
        menu = menu.item(every_said(seconds), format!("turn-every:{seconds}")).checked(chosen == Some(seconds));
    }
    menu.separator().item("Start Over After the Last Slide", "start-over").checked(show.repeats())
}

/// Whether the file says how long its slides show.
fn gives_times(deck: &Deck) -> bool {
    deck.settings.advance.is_some() || deck.slides.iter().any(|s| s.advance.is_some())
}

fn every_said(seconds: u32) -> String {
    if seconds % 60 == 0 { olo_kit::tr!("Every {} min", seconds / 60) } else { olo_kit::tr!("Every {} s", seconds) }
}

const AS_THE_FILE_SAYS: &str = "As the File Says";

/// The commands that choose the speaker's own fonts, before a family's
/// name (none: back to no choice).
const TITLE_FONT: &str = "title-font:";
const TEXT_FONT: &str = "text-font:";

/// The speaker's own fonts, off where the document names its own.
fn font_menus(menu: Menu, show: &Show, names_fonts: bool) -> Menu {
    let own = fonts::own();
    let [titles, text] = &show.families;
    let all = [("Title Font", "Same as Text", TITLE_FONT, own.title_font, titles), ("Text Font", "System Font", TEXT_FONT, own.body_font, text)];
    all.into_iter().fold(menu, |menu, (title, none, command, own, groups)| {
        let mut fonts = Menu::new(title).note("For every document that names no font").item(none, command).checked(own.is_none());
        // (Seen without opening its group, and where it isn't installed.)
        if let Some(family) = &own {
            fonts = fonts.item(family.clone(), format!("{command}{family}")).checked(true);
        }
        let menu = menu.submenu(families::checking(fonts.separator(), groups, own.as_deref())).enabled(!names_fonts);
        if names_fonts { menu.detail(olo_kit::words::tr(AS_THE_FILE_SAYS)) } else { menu }
    })
}

/// The talk's items, added to `menu`: the presenter view's Options, and
/// View in the menu bar.
pub fn options(menu: Menu, show: &Show) -> Menu {
    let markdown = show.deck().is_some();
    let mut menu = menu;
    if markdown {
        let look = show.look();
        menu = menu.item("Light Slides", "light-slides").checked(look == Look::Light).item("Dark Slides", "dark-slides").checked(look == Look::Dark);
    }
    if let Slides::Markdown { names_fonts, .. } = &show.slides {
        menu = font_menus(menu, show, *names_fonts);
    }
    if markdown {
        menu = menu.separator();
    }
    if show.unattended {
        menu = menu.submenu(on_menu(show)).separator();
    } else {
        menu = menu
            .item(if show.screens.len() > 1 && !show.windowed { "Swap Displays" } else { "Swap Slides and Presenter View" }, "swap-displays")
            .keys("X")
            .enabled(show.receiver.is_none())
            .submenu(on_menu(show))
            .item("Slides in a Window", "slides-in-window")
            .checked(show.windowed)
            .separator();
    }
    if markdown {
        menu = menu.submenu(level_menu(show));
    }
    menu = menu.submenu(turn_menu(show));
    if !show.unattended {
        menu = menu.separator().submenu(length_menu(show)).item("Reset Timer", "reset-timer").keys("R");
    }
    let keys = |menu: Menu, keys: &'static str| if show.unattended { menu } else { menu.keys(keys) };
    menu = keys(menu.separator().item("Black Screen", "black-screen"), "B").checked(show.blank == Some(Blank::Black));
    keys(menu.item("White Screen", "white-screen"), "W").checked(show.blank == Some(Blank::White))
}

/// View's items in a talk, added to `menu`.
pub fn view_items(menu: Menu, show: &Show) -> Menu {
    options(menu, show).separator().item("Show Keys", "talk-keys").keys("?").checked(show.keys)
}
