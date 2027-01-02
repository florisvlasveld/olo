//! A Markdown slide laid out (`crate::slides`) and drawn: for the room,
//! small in the presenter view, and as items for a PDF, all from one
//! layout.
//!
//! A slide is laid out once, in slide units (1080 of them tall), where its
//! lines are broken. Each place it is drawn then sets every line anew at
//! its own size, so text is never a picture made larger or smaller, and
//! the presenter's small slide breaks its lines where the room's does.
//!
//! What a slide holds decides its layout: headings alone are a title, a
//! picture alone fills it, pictures go under a heading or beside text.
//! Its type shrinks together until everything fits, to `LEAST` of its
//! size, and what doesn't fit then is left out and said ([`Page::fits`]).

use std::{ops::Range, path::PathBuf, sync::Arc};

use olo_kit::{Bounds, Corners, Font, FontStyle, FontWeight, Hsla, Painter, Pixels, SharedString, StrikethroughStyle, TextAlign, TextRun, fill, pictures, point, px, size, style, thread_text_system};
use olo_theme::{Hue, Palette, Rgba, mix, readable};

use crate::{
    doc::{Align, Block, Callout, Row, Span},
    slides::{HEIGHT, Look, Settings, Slide},
    text::Tok,
};

/// The least part of its size a slide's type shrinks to: text then is as
/// large as 15 points on a PowerPoint slide.
const LEAST: f32 = 0.575;
const STEP: f32 = 0.05;
/// Room at a slide's sides, and at its top and foot.
const SIDE: f32 = 96.0;
const EDGE: f32 = 80.0;
/// Nothing is drawn lower than this from the foot, fitting or not.
const FOOT: f32 = 40.0;

/// Type: size and line. Text is 26.5 points on a PowerPoint slide, whose
/// own template has 28; nine short points under a heading keep that size.
const TITLE: (f32, f32) = (112.0, 128.0);
const HEADING: (f32, f32) = (80.0, 96.0);
const SECOND: (f32, f32) = (62.0, 76.0);
const BODY: (f32, f32) = (53.0, 70.0);
const DEEPER: (f32, f32) = (45.0, 60.0);
const CODE: (f32, f32) = (41.0, 55.0);

/// Between blocks, a list's items, and what a heading is over.
const GAP: f32 = 36.0;
const ITEM_GAP: f32 = 17.0;
const UNDER_HEADING: f32 = 48.0;
const INDENT: f32 = 72.0;
const QUOTE: f32 = 53.0;
const BAR: f32 = 10.0;
const CODE_PAD: (f32, f32) = (38.0, 29.0);
const CELL_PAD: (f32, f32) = (29.0, 17.0);
/// Between a slide's two halves, and between pictures side by side.
const GUTTER: f32 = 64.0;
const BETWEEN: f32 = 32.0;
/// Under a heading or beside text, a picture is drawn at most this many
/// units a pixel: a small one stays sharp.
const LARGEST: f32 = 2.0;
/// Capitals' height as a part of the size (Noto Sans).
const CAP: f32 = 0.714;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// A colour by what it is for: the palette says which as it's drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ink {
    /// What a slide is drawn on.
    Paper,
    Text,
    Dim,
    Quote,
    Link,
    Ground,
    Head,
    Stripe,
    Line,
    Token(Tok),
    Callout(Hue),
    CalloutText(Hue),
}

impl Ink {
    pub fn of(self, p: &Palette) -> Rgba {
        let tint = |t: f32| mix(p.document_background, p.document_text, t);
        let soft = |t: f32| readable(mix(p.document_text, p.document_background, t), p.document_background, 4.5);
        match self {
            Ink::Paper => p.document_background,
            Ink::Text => p.document_text,
            Ink::Dim => soft(0.45),
            Ink::Quote => soft(0.3),
            Ink::Link => p.syntax(Tok::Link),
            Ink::Ground => tint(0.055),
            Ink::Head => tint(0.07),
            Ink::Stripe => tint(0.025),
            Ink::Line => tint(0.18),
            Ink::Token(t) => p.syntax(t),
            Ink::Callout(h) => p.hue(h),
            Ink::CalloutText(h) => p.hue_text(h),
        }
    }
}

/// A run of a line's text in one face and colour.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub len: usize,
    pub mono: bool,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub ink: Ink,
    /// The font the deck names for it; Olo's for None.
    pub family: Option<SharedString>,
}

impl Run {
    fn font(&self) -> Font {
        let weight = if self.bold { FontWeight::BOLD } else { FontWeight::NORMAL };
        let mut font = if self.mono { style::mono_font(weight) } else { style::ui_font(weight) };
        if self.italic && !self.mono {
            font.style = FontStyle::Italic;
        }
        if let Some(family) = &self.family {
            font.family = family.clone();
        }
        font
    }

    fn set(&self, color: Hsla, thick: f32) -> TextRun {
        TextRun {
            len: self.len,
            font: self.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: self.strike.then_some(StrikethroughStyle { thickness: px(thick), color: Some(color) }),
            size: None,
        }
    }
}

/// What is drawn, in slide units from the slide's top left.
#[derive(Clone, Debug, PartialEq)]
pub enum Draw {
    /// One line: `x` is its left end, middle or right end by `align`.
    Line {
        x: f32,
        baseline: f32,
        width: f32,
        align: Align,
        size: f32,
        text: SharedString,
        runs: Vec<Run>,
    },
    Fill {
        rect: Rect,
        radius: f32,
        ink: Ink,
    },
    /// A rule, a pixel thick at the least.
    Rule {
        rect: Rect,
        ink: Ink,
    },
    Bullet {
        at: (f32, f32),
        radius: f32,
        level: usize,
        ink: Ink,
    },
    Check {
        at: (f32, f32),
        side: f32,
        done: bool,
    },
    /// Fitted in its rectangle, in the middle of it.
    Picture {
        rect: Rect,
        path: Arc<PathBuf>,
    },
}

/// A slide, or a speaker's notes, laid out.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub w: f32,
    pub h: f32,
    /// All of it shows, at `LEAST` of its type's size or larger.
    pub fits: bool,
    /// How it is laid out, by name ("title", "text", "picture"), for
    /// agents and `olo-viewer --slides`.
    pub layout: &'static str,
    pub draws: Vec<Draw>,
}

/// The palette a slide is drawn with. Never the night's: that is for the
/// eyes of whoever is at the desktop, not for the room.
pub fn palette(look: Look) -> Palette {
    match look {
        Look::Light => Palette::light(),
        Look::Dark => Palette::dark(),
    }
}

/// Finds the fonts a deck names (on a worker: it reads the system's), and
/// returns those this computer hasn't ([`Settings::find_fonts`]).
pub fn find_fonts(of: &mut Settings) -> Vec<String> {
    if !of.names_fonts() {
        return Vec::new();
    }
    of.find_fonts(&thread_text_system().all_font_names())
}

/// The slide of a deck with these settings laid out, as wide as they say
/// and in their fonts.
pub fn lay_out(slide: &Slide, of: &Settings) -> Page {
    let body = of.body_font.as_ref().map(SharedString::from);
    let fonts = Fonts { title: of.title_font.as_ref().map(SharedString::from).or_else(|| body.clone()), body };
    let mut k = 1.0f32;
    loop {
        let mut page = at_size(slide, of.width(), &fonts, k);
        if page.fits {
            return page;
        }
        if k <= LEAST {
            page.draws.retain_mut(|d| within(d, HEIGHT - FOOT));
            return page;
        }
        k = (k - STEP).max(LEAST);
    }
}

/// `blocks` one under another in type of `body` units, `width` wide: a
/// speaker's notes, as tall as they are.
pub fn lay_out_notes(blocks: &[Block], width: f32, body: f32) -> Page {
    let mut set = Setter { k: body / BODY.0, ..Default::default() };
    let h = set.flow(blocks, 0.0, 0.0, width);
    Page { w: width, h, fits: true, layout: "notes", draws: set.draws }
}

/// Whether `d` ends above `foot` (a ground is cut to it).
fn within(d: &mut Draw, foot: f32) -> bool {
    match d {
        Draw::Line { baseline, size, .. } => *baseline + *size * 0.25 <= foot,
        Draw::Fill { rect, .. } | Draw::Rule { rect, .. } => {
            rect.h = rect.h.min(foot - rect.y);
            rect.h > 0.0
        }
        Draw::Bullet { at, .. } | Draw::Check { at, .. } => at.1 + BODY.0 * 0.4 <= foot,
        Draw::Picture { rect, .. } => rect.y + rect.h <= foot + 1.0,
    }
}

/// The fonts a deck names.
#[derive(Clone, Default)]
struct Fonts {
    title: Option<SharedString>,
    body: Option<SharedString>,
}

struct Pic {
    path: Arc<PathBuf>,
    size: (f32, f32),
}

fn at_size(slide: &Slide, w: f32, fonts: &Fonts, k: f32) -> Page {
    let mut set = Setter { k, fonts: fonts.clone(), ..Default::default() };
    let done = |set: Setter, bottom: f32, layout| Page { w, h: HEIGHT, fits: !set.cut && bottom <= HEIGHT - EDGE + 0.5, layout, draws: set.draws };
    let blocks = &slide.blocks[..];
    if is_title(blocks, slide.part) {
        let bottom = set.title(blocks, w);
        return done(set, bottom, "title");
    }
    // A picture in a quote stays where it is written.
    let (mut pics, mut rest, mut quotes) = (Vec::new(), Vec::new(), 0usize);
    for block in blocks {
        match block {
            Block::PictureFile { path, size, .. } if quotes == 0 => {
                pics.push(Pic { path: Arc::new(path.clone()), size: (size.0 as f32, size.1 as f32) });
                continue;
            }
            Block::QuoteStart(_) => quotes += 1,
            Block::QuoteEnd => quotes = quotes.saturating_sub(1),
            _ => {}
        }
        rest.push(block.clone());
    }
    if rest.is_empty() {
        if let [only] = &pics[..] {
            set.draws.push(Draw::Picture { rect: fitted(only.size, Rect { x: 0.0, y: 0.0, w, h: HEIGHT }, f32::MAX), path: only.path.clone() });
            return Page { w, h: HEIGHT, fits: true, layout: "picture", draws: set.draws };
        }
        set.pictures(&pics, Rect { x: SIDE, y: EDGE, w: w - 2.0 * SIDE, h: HEIGHT - 2.0 * EDGE }, false);
        return done(set, 0.0, "pictures");
    }
    let column = w - 2.0 * SIDE;
    let mut y = EDGE;
    let mut headed = false;
    let mut body = &rest[..];
    if let Some((Block::Heading(_, spans), below)) = rest.split_first() {
        y = set.heading(spans, HEADING, true, Ink::Text, (SIDE, y), column, Align::Left);
        (headed, body) = (true, below);
        // What is under it: a second heading close, anything else with
        // room.
        if !body.is_empty() || !pics.is_empty() {
            y += if matches!(body.first(), Some(Block::Heading(..))) { ITEM_GAP } else { UNDER_HEADING } * k;
        }
    }
    let room = HEIGHT - EDGE - y;
    if body.iter().all(|b| matches!(b, Block::Heading(..))) && !pics.is_empty() {
        let bottom = set.flow(body, SIDE, y, column);
        let top = if body.is_empty() { y } else { bottom + UNDER_HEADING * k };
        set.pictures(&pics, Rect { x: SIDE, y: top, w: column, h: HEIGHT - EDGE - top }, false);
        // (No room left to see a picture in.)
        let fits = HEIGHT - EDGE - top >= HEIGHT / 4.0;
        return done(set, if fits { 0.0 } else { HEIGHT }, "heading and pictures");
    }
    let text = if pics.is_empty() { column } else { (column - GUTTER) / 2.0 };
    if !pics.is_empty() {
        set.pictures(&pics, Rect { x: SIDE + text + GUTTER, y, w: text, h: room }, true);
    }
    let from = set.draws.len();
    let bottom = set.flow(body, SIDE, y, text);
    // With no heading above, or beside a picture, it sits in the middle.
    if (!headed || !pics.is_empty()) && bottom < HEIGHT - EDGE {
        let down = ((HEIGHT - EDGE - bottom) / 2.0).floor();
        set.draws[from..].iter_mut().for_each(|d| lower(d, down));
    }
    done(set, bottom, if pics.is_empty() { "text" } else { "text and pictures" })
}

fn lower(d: &mut Draw, by: f32) {
    match d {
        Draw::Line { baseline, .. } => *baseline += by,
        Draw::Fill { rect, .. } | Draw::Rule { rect, .. } | Draw::Picture { rect, .. } => rect.y += by,
        Draw::Bullet { at, .. } | Draw::Check { at, .. } => at.1 += by,
    }
}

/// Headings alone; or, opening the deck or a part of it, a heading with a
/// line or two under it ([`Slide::part`]).
fn is_title(blocks: &[Block], part: bool) -> bool {
    let mut lines = 0;
    matches!(blocks.first(), Some(Block::Heading(..)))
        && blocks.iter().all(|b| match b {
            Block::Heading(..) => true,
            Block::Para(spans) => {
                lines += 1;
                part && lines <= 2 && spans.iter().map(|s| s.text.chars().count()).sum::<usize>() <= 100
            }
            _ => false,
        })
}

/// A box `from` in shape, as large as `room` has room for, in its middle;
/// no more than `most` units a pixel.
fn fitted(from: (f32, f32), room: Rect, most: f32) -> Rect {
    let k = (room.w / from.0.max(1.0)).min(room.h / from.1.max(1.0)).min(most).max(0.0);
    let (w, h) = (from.0 * k, from.1 * k);
    Rect { x: room.x + (room.w - w) / 2.0, y: room.y + (room.h - h) / 2.0, w, h }
}

/// A line of set text.
struct Set {
    range: Range<usize>,
    width: f32,
}

#[derive(Default)]
struct Setter {
    /// How large its type is, 1 as designed.
    k: f32,
    fonts: Fonts,
    draws: Vec<Draw>,
    /// Something was cut at its side: code's long lines.
    cut: bool,
}

/// Text and its runs, before its lines are broken.
#[derive(Default)]
struct Job {
    text: String,
    runs: Vec<Run>,
    /// Code within it, for its ground.
    code: Vec<Range<usize>>,
}

impl Job {
    fn push(&mut self, text: &str, run: Run) {
        if !text.is_empty() {
            self.text.push_str(text);
            self.runs.push(Run { len: text.len(), ..run });
        }
    }

    fn of(spans: &[Span], bold: bool, ink: Ink, font: &Option<SharedString>) -> Job {
        let mut job = Job::default();
        for s in spans {
            let start = job.text.len();
            let ink = if s.link { Ink::Link } else { ink };
            job.push(&s.text, Run { len: 0, mono: s.code, bold: bold || s.bold, italic: s.italic, strike: s.strike, ink, family: font.clone().filter(|_| !s.code) });
            if s.code {
                job.code.push(start..job.text.len());
            }
        }
        job
    }

    /// The runs of `range` alone.
    fn within(&self, range: &Range<usize>) -> Vec<Run> {
        let mut at = 0;
        let mut out = Vec::new();
        for run in &self.runs {
            let (from, to) = (at.max(range.start), (at + run.len).min(range.end));
            at += run.len;
            if from < to {
                out.push(Run { len: to - from, ..run.clone() });
            }
        }
        out
    }

    /// Its lines at `size`, broken to `width` (never, for None).
    fn lines(&self, size: f32, width: Option<f32>) -> Vec<Set> {
        let black = Hsla::default();
        let runs: Vec<TextRun> = self.runs.iter().map(|r| r.set(black, 1.0)).collect();
        let shaped = thread_text_system().shape_text(self.text.clone().into(), px(size), &runs, width.map(|w| px(w.max(1.0))), None).unwrap_or_default();
        let mut out = Vec::new();
        let mut offset = 0;
        for mut line in shaped {
            line.set_to_read();
            let l = &line.unwrapped_layout;
            let mut starts = vec![0];
            starts.extend(line.wrap_boundaries().iter().filter_map(|b| l.runs.get(b.run_ix)?.glyphs.get(b.glyph_ix)).map(|g| g.index));
            let len = line.len();
            for (row, &s) in starts.iter().enumerate() {
                let e = starts.get(row + 1).copied().unwrap_or(len);
                // (A broken line's last space is no part of its width.)
                let end = s + line.text[s..e].trim_end().len();
                out.push(Set { range: offset + s..offset + end, width: f32::from(l.x_for_index(end)) - f32::from(l.x_for_index(s)) });
            }
            offset += len + 1;
        }
        out
    }

    /// How far from its line's start byte `at` is, the line set at `size`.
    fn x_at(&self, line: &Range<usize>, at: usize, size: f32) -> f32 {
        if at <= line.start {
            return 0.0;
        }
        set_line(&self.text[line.start..at.min(line.end)], &self.within(&(line.start..at.min(line.end))), size)
    }
}

/// The width of a line of `runs` at `size`.
fn set_line(text: &str, runs: &[Run], size: f32) -> f32 {
    let runs: Vec<TextRun> = runs.iter().map(|r| r.set(Hsla::default(), 1.0)).collect();
    thread_text_system().shape_text(text.to_owned().into(), px(size), &runs, None, None).ok().and_then(|l| l.first().map(|l| f32::from(l.width()))).unwrap_or(0.0)
}

impl Setter {
    /// `spans` set in `(size, leading)` type in `width` from `at`, against
    /// the side `align` says; where it ends.
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, spans: &[Span], kind: (f32, f32), bold: bool, ink: Ink, at: (f32, f32), width: f32, align: Align) -> f32 {
        self.job(&Job::of(spans, bold, ink, &self.fonts.body), kind, at, width, align)
    }

    /// [`Self::text`] of a heading.
    #[allow(clippy::too_many_arguments)]
    fn heading(&mut self, spans: &[Span], kind: (f32, f32), bold: bool, ink: Ink, at: (f32, f32), width: f32, align: Align) -> f32 {
        self.job(&Job::of(spans, bold, ink, &self.fonts.title), kind, at, width, align)
    }

    fn job(&mut self, job: &Job, (size, leading): (f32, f32), at: (f32, f32), width: f32, align: Align) -> f32 {
        let (size, leading) = (size * self.k, leading * self.k);
        let lines = job.lines(size, Some(width));
        let mut y = at.1;
        for line in &lines {
            self.line(job, line, size, y + baseline(size, leading), at.0, width, align);
            y += leading;
        }
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn line(&mut self, job: &Job, line: &Set, size: f32, base: f32, x: f32, width: f32, align: Align) {
        let (left, anchor) = match align {
            Align::Left => (x, x),
            Align::Center => (x + (width - line.width) / 2.0, x + width / 2.0),
            Align::Right => (x + width - line.width, x + width),
        };
        for code in &job.code {
            let (from, to) = (code.start.max(line.range.start), code.end.min(line.range.end));
            if from < to {
                let (x0, x1) = (job.x_at(&line.range, from, size), job.x_at(&line.range, to, size));
                let pad = size * 0.12;
                let rect = Rect { x: left + x0 - pad, y: base - size * 0.86, w: x1 - x0 + 2.0 * pad, h: size * 1.16 };
                self.draws.push(Draw::Fill { rect, radius: size * 0.14, ink: Ink::Ground });
            }
        }
        if !line.range.is_empty() {
            let text = SharedString::from(job.text[line.range.clone()].to_owned());
            self.draws.push(Draw::Line { x: anchor, baseline: base, width: line.width, align, size, text, runs: job.within(&line.range) });
        }
    }

    /// A title slide's text, in the middle of it both ways; where it ends.
    fn title(&mut self, blocks: &[Block], w: f32) -> f32 {
        let (x, width) = (SIDE * 1.5, w - 3.0 * SIDE);
        let mut y = 0.0;
        for (i, block) in blocks.iter().enumerate() {
            let (spans, kind, bold, ink, gap) = match block {
                Block::Heading(_, spans) if i == 0 => (spans, TITLE, true, Ink::Text, 0.0),
                Block::Heading(_, spans) => (spans, SECOND, false, Ink::Dim, UNDER_HEADING),
                Block::Para(spans) => (spans, BODY, false, Ink::Dim, UNDER_HEADING),
                _ => continue,
            };
            let at = (x, y + gap * self.k);
            y = if matches!(block, Block::Para(_)) { self.text(spans, kind, bold, ink, at, width, Align::Center) } else { self.heading(spans, kind, bold, ink, at, width, Align::Center) };
        }
        let down = ((HEIGHT - y) / 2.0).max(EDGE).floor();
        self.draws.iter_mut().for_each(|d| lower(d, down));
        y + down
    }

    /// Pictures in `room`: side by side, or (`stacked`) one over another.
    fn pictures(&mut self, pics: &[Pic], room: Rect, stacked: bool) {
        let n = pics.len() as f32;
        let part = |whole: f32| ((whole - BETWEEN * (n - 1.0)) / n).max(1.0);
        for (i, pic) in pics.iter().enumerate() {
            let i = i as f32;
            let place = if stacked {
                let h = part(room.h);
                Rect { y: room.y + i * (h + BETWEEN), h, ..room }
            } else {
                let w = part(room.w);
                Rect { x: room.x + i * (w + BETWEEN), w, ..room }
            };
            self.draws.push(Draw::Picture { rect: fitted(pic.size, place, LARGEST), path: pic.path.clone() });
        }
    }

    /// `blocks` one under another from `y`; where they end.
    fn flow(&mut self, blocks: &[Block], x: f32, y: f32, width: f32) -> f32 {
        let k = self.k;
        let mut y = y;
        // Open quotes: where each began, and its bar's colour.
        let mut quotes: Vec<(f32, Ink, bool)> = Vec::new();
        let mut above: Option<&Block> = None;
        for block in blocks {
            y += between(above, block) * k;
            above = Some(block);
            let inset = quotes.len() as f32 * QUOTE * k;
            let (x, w) = (x + inset, width - inset);
            let ink = if quotes.iter().any(|q| !q.2) { Ink::Quote } else { Ink::Text };
            match block {
                Block::Heading(level, spans) => {
                    let kind = if *level <= 3 { SECOND } else { BODY };
                    y = self.heading(spans, kind, true, ink, (x, y), w, Align::Left);
                }
                Block::Para(spans) => y = self.text(spans, BODY, false, ink, (x, y), w, Align::Left),
                Block::Item(depth, mark, spans) => {
                    let kind = if *depth == 0 { BODY } else { DEEPER };
                    let left = (*depth as f32 + 1.0) * INDENT * k;
                    self.mark(mark, kind, ink, x + left, y);
                    y = self.text(spans, kind, false, ink, (x + left, y), w - left, Align::Left);
                }
                Block::Code { lines, tokens, depth } => {
                    let left = *depth as f32 * INDENT * k;
                    y = self.code(lines, tokens, (x + left, y), w - left);
                }
                Block::Table { align, rows } => y = self.table(align, rows, (x, y), w),
                Block::PictureFile { path, size, .. } => {
                    let rect = fitted((size.0 as f32, size.1 as f32), Rect { x, y, w, h: HEIGHT / 2.0 }, LARGEST);
                    self.draws.push(Draw::Picture { rect: Rect { x, y, ..rect }, path: Arc::new(path.clone()) });
                    y += rect.h;
                }
                Block::QuoteStart(callout) => {
                    let bar = callout.map_or(Ink::Line, |c| Ink::Callout(hue(c)));
                    quotes.push((y, bar, callout.is_some()));
                    if let Some(c) = callout {
                        let title = [Span { text: olo_kit::words::tr(c.title()).to_string(), ..Default::default() }];
                        y = self.text(&title, BODY, true, Ink::CalloutText(hue(*c)), (x + QUOTE * k, y), w - QUOTE * k, Align::Left);
                    }
                }
                Block::QuoteEnd => {
                    if let Some((from, ink, _)) = quotes.pop() {
                        let x = x - QUOTE * k;
                        self.draws.push(Draw::Fill { rect: Rect { x, y: from, w: BAR * k, h: y - from }, radius: 0.0, ink });
                    }
                }
                Block::Rule => {
                    self.draws.push(Draw::Rule { rect: Rect { x, y, w, h: 2.0 }, ink: Ink::Line });
                    y += 2.0;
                }
                // (A slide's are files: `doc::read_slides`.)
                Block::Picture { .. } => {}
            }
        }
        y
    }

    /// An item's bullet, number or task box, before text at `text_x`.
    fn mark(&mut self, mark: &str, (size, leading): (f32, f32), ink: Ink, text_x: f32, y: f32) {
        let (size, leading) = (size * self.k, leading * self.k);
        let base = y + baseline(size, leading);
        let middle = base - size * CAP / 2.0;
        match mark {
            "" => {}
            "•" | "◦" | "▪" => {
                let level = ["•", "◦", "▪"].iter().position(|b| *b == mark).unwrap_or(0);
                self.draws.push(Draw::Bullet { at: (text_x - size * 0.62, middle), radius: size * 0.13, level, ink });
            }
            "☐" | "☑" => {
                let side = size * 0.76;
                self.draws.push(Draw::Check { at: (text_x - size * 0.36 - side / 2.0, middle), side, done: mark == "☑" });
            }
            number => {
                let job = Job::of(&[Span { text: number.to_owned(), ..Default::default() }], false, ink, &self.fonts.body);
                let gap = size * 0.36;
                for line in job.lines(size, None) {
                    self.line(&job, &line, size, base, text_x - gap - 200.0, 200.0, Align::Right);
                }
            }
        }
    }

    /// Code on its ground. Its lines are never wrapped: they shrink with
    /// the slide's type, and at the least are cut with a mark.
    fn code(&mut self, lines: &[String], tokens: &[Vec<(u32, u32, Tok)>], at: (f32, f32), width: f32) -> f32 {
        let (size, leading) = (CODE.0 * self.k, CODE.1 * self.k);
        let pad = (CODE_PAD.0 * self.k, CODE_PAD.1 * self.k);
        let inner = width - 2.0 * pad.0;
        let h = lines.len().max(1) as f32 * leading + 2.0 * pad.1;
        self.draws.push(Draw::Fill { rect: Rect { x: at.0, y: at.1, w: width, h }, radius: 10.0 * self.k, ink: Ink::Ground });
        let mut y = at.1 + pad.1;
        for (n, line) in lines.iter().enumerate() {
            let line = line.replace('\t', "    ");
            // (A tab made spaces moves what is after it: its colours are
            // left out for that line.)
            let coloured = tokens.get(n).filter(|_| line == lines[n]).map_or(&[][..], Vec::as_slice);
            let mut job = coloured_code(&line, coloured);
            let mut set = job.lines(size, None);
            if set.first().is_some_and(|l| l.width > inner) {
                self.cut = true;
                let mut keep = line.chars().count();
                while keep > 0 && set.first().is_some_and(|l| l.width > inner) {
                    // (Its characters are all as wide as each other.)
                    let over = set.first().map_or(1.0, |l| l.width / inner);
                    keep = ((keep as f32 / over).floor() as usize).min(keep - 1);
                    let end = line.char_indices().nth(keep).map_or(line.len(), |(i, _)| i);
                    let ends = [coloured.iter().filter(|t| (t.1 as usize) <= end).copied().collect::<Vec<_>>()];
                    job = coloured_code(&format!("{}…", &line[..end]), &ends[0]);
                    set = job.lines(size, None);
                }
            }
            for l in set.iter().take(1) {
                self.line(&job, l, size, y + baseline(size, leading), at.0 + pad.0, inner, Align::Left);
            }
            y += leading;
        }
        at.1 + h
    }

    /// A table: its columns as wide as they need, or, when that is more
    /// than there is, the wide ones sharing what the narrow ones leave.
    fn table(&mut self, align: &[Align], rows: &[Row], at: (f32, f32), width: f32) -> f32 {
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return at.1;
        }
        let (size, leading) = (CODE.0 * self.k, CODE.1 * self.k);
        let pad = (CELL_PAD.0 * self.k, CELL_PAD.1 * self.k);
        let jobs: Vec<Vec<Job>> =
            rows.iter().enumerate().map(|(n, row)| (0..cols).map(|c| Job::of(row.get(c).map_or(&[][..], Vec::as_slice), n == 0, Ink::Text, &self.fonts.body)).collect()).collect();
        let natural: Vec<f32> = (0..cols).map(|c| jobs.iter().flat_map(|row| row[c].lines(size, None)).map(|l| l.width).fold(0.0, f32::max).ceil() + 2.0 * pad.0 + 1.0).collect();
        let widths = shared(&natural, width);
        let mut xs = vec![at.0];
        for w in &widths {
            xs.push(xs[xs.len() - 1] + w);
        }
        let whole = xs[cols] - at.0;
        let mut y = at.1;
        let mut rules = vec![y];
        for (n, row) in jobs.iter().enumerate() {
            let set: Vec<Vec<Set>> = row.iter().zip(&widths).map(|(job, w)| job.lines(size, Some(w - 2.0 * pad.0))).collect();
            let h = set.iter().map(Vec::len).max().unwrap_or(1).max(1) as f32 * leading + 2.0 * pad.1;
            if n == 0 || n % 2 == 0 {
                let ink = if n == 0 { Ink::Head } else { Ink::Stripe };
                self.draws.push(Draw::Fill { rect: Rect { x: at.0, y, w: whole, h }, radius: 0.0, ink });
            }
            for (c, lines) in set.iter().enumerate() {
                for (i, line) in lines.iter().enumerate() {
                    let base = y + pad.1 + i as f32 * leading + baseline(size, leading);
                    self.line(&row[c], line, size, base, xs[c] + pad.0, widths[c] - 2.0 * pad.0, align.get(c).copied().unwrap_or_default());
                }
            }
            y += h;
            rules.push(y);
        }
        for r in rules {
            self.draws.push(Draw::Rule { rect: Rect { x: at.0, y: r - 1.0, w: whole, h: 2.0 }, ink: Ink::Line });
        }
        y
    }
}

/// Columns of `natural` widths in `room`.
fn shared(natural: &[f32], room: f32) -> Vec<f32> {
    if natural.iter().sum::<f32>() <= room {
        return natural.to_vec();
    }
    // A column no wider than an even share keeps its width.
    let mut kept = vec![false; natural.len()];
    loop {
        let left = room - natural.iter().zip(&kept).filter(|(_, k)| **k).map(|(n, _)| n).sum::<f32>();
        let wide = kept.iter().filter(|k| !**k).count().max(1) as f32;
        let before = kept.clone();
        for (n, k) in natural.iter().zip(&mut kept) {
            *k |= *n <= left / wide;
        }
        if kept == before {
            let over: f32 = natural.iter().zip(&kept).filter(|(_, k)| !**k).map(|(n, _)| n).sum();
            return natural.iter().zip(&kept).map(|(n, k)| if *k { *n } else { (n * left / over.max(1.0)).floor() }).collect();
        }
    }
}

fn coloured_code(line: &str, tokens: &[(u32, u32, Tok)]) -> Job {
    let mut job = Job::default();
    let plain = |ink| Run { len: 0, mono: true, bold: false, italic: false, strike: false, ink, family: None };
    let mut at = 0;
    for &(a, b, tok) in tokens {
        let (a, b) = (a as usize, (b as usize).min(line.len()));
        if a < at || a >= b || !line.is_char_boundary(a) || !line.is_char_boundary(b) {
            continue;
        }
        job.push(&line[at..a], plain(Ink::Text));
        job.push(&line[a..b], plain(Ink::Token(tok)));
        at = b;
    }
    job.push(&line[at..], plain(Ink::Text));
    job
}

/// Where text of `size` stands on a line `leading` tall (its ascent and
/// descent in the middle of it, as the text system sets a line).
fn baseline(size: f32, leading: f32) -> f32 {
    const ASCENT: f32 = 1.069;
    const DESCENT: f32 = 0.293;
    (leading - (ASCENT + DESCENT) * size) / 2.0 + ASCENT * size
}

/// The room between two blocks.
fn between(above: Option<&Block>, block: &Block) -> f32 {
    match (above, block) {
        (None, _) | (_, Block::QuoteEnd) | (Some(Block::QuoteStart(None)), _) => 0.0,
        (Some(Block::QuoteStart(Some(_)) | Block::Heading(..)), _) | (Some(Block::Item(..)), Block::Item(..)) => ITEM_GAP,
        _ => GAP,
    }
}

fn hue(c: Callout) -> Hue {
    match c {
        Callout::Note => Hue::Blue,
        Callout::Tip => Hue::Green,
        Callout::Important => Hue::Purple,
        Callout::Warning => Hue::Orange,
        Callout::Caution => Hue::Red,
    }
}

impl Page {
    /// Draws the page filling `b` (of its own shape), text and lines on
    /// the display's own pixels.
    pub fn paint(&self, g: &mut Painter, b: Bounds<Pixels>, p: &Palette) {
        if self.w <= 0.0 {
            return;
        }
        let s = g.scale_factor();
        let k = f32::from(b.size.width) / self.w;
        let grid = |v: f32| (v * s).round() / s;
        let (ox, oy) = (grid(f32::from(b.origin.x)), grid(f32::from(b.origin.y)));
        let on = |r: &Rect| {
            let (x0, y0, x1, y1) = (grid(ox + r.x * k), grid(oy + r.y * k), grid(ox + (r.x + r.w) * k), grid(oy + (r.y + r.h) * k));
            Bounds::new(point(px(x0), px(y0)), size(px(x1 - x0), px(y1 - y0)))
        };
        let ts = thread_text_system();
        for d in &self.draws {
            match d {
                Draw::Line { x, baseline, align, size, text, runs, .. } => {
                    let runs: Vec<TextRun> = runs.iter().map(|r| r.set(style::c(r.ink.of(p)), (size * k * 0.06).max(1.0 / s))).collect();
                    let Ok(lines) = ts.shape_text(text.clone(), px(size * k), &runs, None, None) else { continue };
                    let Some(line) = lines.first() else { continue };
                    let (ascent, descent) = (f32::from(line.unwrapped_layout.ascent), f32::from(line.unwrapped_layout.descent));
                    let w = f32::from(line.width());
                    let left = ox + x * k
                        - match align {
                            Align::Left => 0.0,
                            Align::Center => w / 2.0,
                            Align::Right => w,
                        };
                    let top = grid(oy + baseline * k) - ascent;
                    let _ = line.paint(point(px(grid(left)), px(top)), px(ascent + descent), TextAlign::Left, None, g);
                }
                Draw::Fill { rect, radius, ink } => g.paint_quad(fill(on(rect), style::c(ink.of(p))).corner_radii(px(radius * k))),
                Draw::Rule { rect, ink } => {
                    let mut r = on(rect);
                    r.size.height = r.size.height.max(px(1.0 / s));
                    g.paint_quad(fill(r, style::c(ink.of(p))));
                }
                Draw::Bullet { at, radius, level, ink } => {
                    let (at, r, color) = (point(px(grid(ox + at.0 * k)), px(grid(oy + at.1 * k))), (radius * k).max(1.0), style::c(ink.of(p)));
                    match level % 3 {
                        0 => g.paint_sector(at, px(0.0), px(r), 0.0, std::f32::consts::TAU, color),
                        1 => g.paint_sector(at, px(r * 0.7), px(r * 1.05), 0.0, std::f32::consts::TAU, color),
                        _ => g.paint_quad(fill(style::snap_centred(g, at, r * 1.7, r * 1.7), color)),
                    }
                }
                Draw::Check { at, side, done } => {
                    let well = style::snap_centred(g, point(px(ox + at.0 * k), px(oy + at.1 * k)), side * k, side * k);
                    olo_kit::widgets::check_box_look(g, well, p, *done);
                }
                Draw::Picture { rect, path } => {
                    let place = on(rect);
                    if let Some((image, at)) = picture(g, path, place) {
                        let _ = g.paint_image(at, Corners::default(), image, 0, false);
                    }
                }
            }
        }
    }

    /// Has the pictures the page would draw in `b` made, before it shows.
    pub fn ready(&self, g: &mut Painter, b: Bounds<Pixels>) {
        let k = f32::from(b.size.width) / self.w.max(1.0);
        for d in &self.draws {
            if let Draw::Picture { rect, path } = d {
                let _ = picture(g, path, Bounds::new(point(px(rect.x * k), px(rect.y * k)), size(px(rect.w * k), px(rect.h * k))));
            }
        }
    }

    /// Each word on the page: the text of a line's run from a space to
    /// the next, where it starts and how wide it is.
    pub fn words(&self, mut each: impl FnMut(Word)) {
        for d in &self.draws {
            let Draw::Line { x, baseline, width, align, size, text, runs } = d else { continue };
            let left = x - match align {
                Align::Left => 0.0,
                Align::Center => width / 2.0,
                Align::Right => *width,
            };
            let mut at = 0;
            for run in runs {
                let part = &text[at..at + run.len];
                for word in part.split_whitespace() {
                    let from = word.as_ptr() as usize - text.as_ptr() as usize;
                    let job = Job { text: text.to_string(), runs: runs.clone(), code: Vec::new() };
                    let line = 0..text.len();
                    let (x0, x1) = (job.x_at(&line, from, *size), job.x_at(&line, from + word.len(), *size));
                    each(Word { x: left + x0, baseline: *baseline, width: x1 - x0, size: *size, text: word, run });
                }
                at += run.len;
            }
        }
    }
}

/// A word of a page ([`Page::words`]).
pub struct Word<'a> {
    pub x: f32,
    pub baseline: f32,
    pub width: f32,
    pub size: f32,
    pub text: &'a str,
    pub run: &'a Run,
}

/// The picture at `path` for `place`, a texture pixel to a device pixel,
/// and where it goes; None while it's made.
fn picture(g: &mut Painter, path: &std::path::Path, place: Bounds<Pixels>) -> Option<(Arc<olo_kit::RenderImage>, Bounds<Pixels>)> {
    let s = g.scale_factor();
    let dev = ((f32::from(place.size.width) * s).round() as u32, (f32::from(place.size.height) * s).round() as u32);
    let image = pictures::fitted(g, path, dev)?;
    let made = image.size(0);
    let (w, h) = (i32::from(made.width) as f32 / s, i32::from(made.height) as f32 / s);
    Some((image, style::snap_centred(g, place.center(), w, h)))
}
