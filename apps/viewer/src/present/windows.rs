//! A talk's two windows: the slides, for the room, and the presenter
//! view, for the speaker.

use std::{
    cell::RefCell,
    hash::{DefaultHasher, Hasher as _},
    rc::Rc,
    time::Duration,
};

use olo_kit::{
    Bounds, Corners, CursorStyle, Cx, Element, FocusHandle, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent, Keystroke, MenuBar, MouseButton, MouseDownEvent, Painter,
    ParentElement as _, Pixels, ScrollHandle, Styled as _, View, ViewRef, WindowCx, agent, canvas, div, fill, metrics as m, point, px, size,
    style::{self, Align},
    theme, when,
    widgets::{Button, ScrollView, control, sidebar},
};
use olo_preview::{
    doc::Block,
    kit::slides::{Page, lay_out_notes, palette},
};
use olo_theme::Palette;

use super::{
    Blank, Show, Slides, go_items,
    pages::{Drawn, fitted},
    view_items,
};
use crate::Doc;

/// The keys of a talk, as `?` lists them.
const KEYS: [(&str, &str); 10] = [
    ("→  ↓  Space  Return", "Next slide"),
    ("←  ↑  Backspace", "Previous slide"),
    ("Home  End", "First slide, last slide"),
    ("1  2  Return", "Go to slide 12"),
    ("B  W", "Black screen, white screen"),
    ("X", "Swap the slides and the presenter view"),
    ("R", "Reset the timer"),
    ("U  D", "Scroll the notes"),
    ("?", "Show or hide these keys"),
    ("Escape", "End the talk"),
];

/// An unattended talk's: nothing else pressed changes it.
const UNATTENDED_KEYS: [(&str, &str); 3] = [("→  ↓  Space  Return", "Next slide"), ("←  ↑  Backspace", "Previous slide"), ("Escape", "End the talk")];

/// What a key asks of the talk, as a command of it.
fn asked_by(key: &Keystroke, show: &Show) -> Option<String> {
    let mods = key.modifiers;
    if mods.modified() && !(mods.shift && !mods.control && !mods.alt && !mods.platform) {
        return None;
    }
    let typed = key.key_char.as_deref().unwrap_or_default();
    let digit = |c: &str| c.len() == 1 && c.chars().all(|c| c.is_ascii_digit());
    // (A number: typed ahead of Return. Five digits is more slides than
    // any talk has.)
    if let Some(d) = [key.key.as_str(), typed].into_iter().find(|c| digit(c) && !show.unattended) {
        return (show.typed.len() < 4).then(|| format!("type-slide:{}{d}", show.typed));
    }
    let command = match key.key.as_str() {
        "enter" if !show.typed.is_empty() => return Some(format!("go-to-slide:{}", show.typed)),
        "backspace" if !show.typed.is_empty() => return Some(format!("type-slide:{}", &show.typed[..show.typed.len() - 1])),
        "escape" if !show.typed.is_empty() => "type-slide:",
        "escape" if show.keys => "talk-keys",
        "escape" => "end-talk",
        "space" if mods.shift => "previous-slide",
        "right" | "down" | "space" | "enter" | "pagedown" | "n" => "next-slide",
        "left" | "up" | "backspace" | "pageup" | "p" => "previous-slide",
        "home" => "first-slide",
        "end" => "last-slide",
        // (A clicker's blank button sends "." or B.)
        "b" | "." => "black-screen",
        "w" | "," => "white-screen",
        "x" => "swap-displays",
        "r" => "reset-timer",
        "u" => "scroll-notes-up",
        "d" => "scroll-notes-down",
        "/" | "?" => "talk-keys",
        _ if typed == "?" => "talk-keys",
        _ => return None,
    };
    let unattended = ["next-slide", "previous-slide", "first-slide", "last-slide", "talk-keys", "end-talk"];
    (!show.unattended || unattended.contains(&command)).then(|| command.to_owned())
}

fn menus(show: &Show) -> Vec<olo_kit::Menu> {
    let file = olo_kit::Menu::new("File").app_items(Some("viewer")).item("Stop Presenting", "end-talk").keys("⎋").close_quit();
    let view = olo_kit::Menu::new("View").item("Larger Notes", "bigger").key("=").item("Smaller Notes", "smaller").key("-").separator();
    vec![file, view_items(view, show), go_items(olo_kit::Menu::new("Go"), show)]
}

fn ask<V: View>(doc: &ViewRef<Doc>, command: String, cx: &mut Cx<V>) {
    ask_there(*doc, command, cx);
}

fn ask_there(doc: ViewRef<Doc>, command: String, cx: &mut WindowCx) {
    doc.update(cx, move |d, cx| {
        d.talk_command(&command, cx);
    });
}

/// A command chosen in one of the talk's windows. Closing either ends
/// the talk; the rest are the talk's own.
fn chosen<V: View>(doc: &ViewRef<Doc>, command: &str, cx: &mut Cx<V>) {
    match command {
        "close" => ask(doc, "end-talk".into(), cx),
        "quit" => crate::to_hub(crate::ToHub::Quit),
        _ => ask(doc, command.to_owned(), cx),
    }
}

/// Slide `i` drawn as large as `room` has room for, in its middle: where
/// it is, or None while a page's first drawing is made (`last` stands in
/// for it if there is one).
fn paint_slide(g: &mut Painter, room: Bounds<Pixels>, show: &mut Show, i: usize, colours: &Palette, last: Option<&RefCell<Option<Drawn>>>) -> Bounds<Pixels> {
    let s = g.scale_factor();
    let device = |v: Pixels| (f32::from(v) * s).round().max(1.0) as u32;
    let of = show.size(i);
    let (w, h) = fitted(of, (device(room.size.width), device(room.size.height)));
    let place = style::snap_centred(g, room.center(), w as f32 / s, h as f32 / s);
    match &mut show.slides {
        Slides::Markdown { pages, .. } => {
            g.paint_quad(fill(place, style::c(colours.document_background)));
            if let Some(page) = pages.get(i) {
                page.paint(g, place, colours);
            }
        }
        Slides::Pages(pages) => {
            let drawn = pages.page((i, (w, h)));
            if let (Some(drawn), Some(last)) = (&drawn, last) {
                *last.borrow_mut() = Some(drawn.clone());
            }
            match drawn.or_else(|| last.and_then(|l| l.borrow().clone())) {
                Some(drawn) => {
                    let of = drawn.image.size(0);
                    let at = style::snap_centred(g, room.center(), i32::from(of.width) as f32 / s, i32::from(of.height) as f32 / s);
                    let _ = g.paint_image(at, Corners::default(), drawn.image, 0, false);
                }
                None => g.paint_quad(fill(place, style::c(theme::palette().panel_background))),
            }
        }
    }
    place
}

/// The slide in words, as agents read a picture of it.
fn say_slide(g: &mut Painter, at: Bounds<Pixels>, show: &Show, i: usize, what: String) {
    let words = show.words(i);
    let name = if words.is_empty() { what } else { format!("{what}: {words}") };
    agent::record(g, agent::Node { role: "Image", name: Some(name.into()), bounds: at, enabled: true, ..Default::default() });
}

fn key_of(parts: impl std::hash::Hash) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// The keys, on a card in the middle of `over` (the presenter view's
/// current slide, which the room shows as well: the notes and the
/// controls stay in sight), or of the window where that is too small.
fn keys_card(over: Option<Bounds<Pixels>>, unattended: bool) -> Element {
    canvas(move |g, b| {
        let p = theme::palette();
        const ROW: f32 = 26.0;
        const PAD: f32 = 20.0;
        let bold = style::ui_font(FontWeight::BOLD);
        let plain = style::ui_font(FontWeight::NORMAL);
        // (Not Home: that word is the folder in the catalogs.)
        let named = |key: &'static str| if ["Space", "Return", "Backspace"].contains(&key) { olo_kit::words::of(key).to_string() } else { key.to_owned() };
        let listed = if unattended { &UNATTENDED_KEYS[..] } else { &KEYS[..] };
        let said: Vec<(String, olo_kit::SharedString)> = listed.iter().map(|(keys, what)| (keys.split("  ").map(named).collect::<Vec<_>>().join("  "), olo_kit::words::tr(what).into())).collect();
        let widest = |f: &dyn Fn(&(String, olo_kit::SharedString)) -> f32| said.iter().map(f).fold(0.0f32, f32::max).ceil();
        let left = widest(&|(keys, _)| f32::from(style::text_width(keys.clone(), style::PLAIN_SIZE, bold.clone())));
        let right = widest(&|(_, what)| f32::from(style::text_width(what.clone(), style::PLAIN_SIZE, plain.clone())));
        let (w, h) = (left + right + 3.0 * PAD, said.len() as f32 * ROW + 2.0 * PAD);
        let room = over.filter(|o| o.size.width >= px(w) && o.size.height >= px(h)).map_or(b, |o| Bounds::new(b.origin + o.origin, o.size));
        let card = style::snap_centred(g, room.center(), w, h);
        g.paint_quad(fill(card, style::c(p.panel_background)));
        style::frame_rect(g, card, style::c(p.panel_text));
        for (i, (keys, what)) in said.into_iter().enumerate() {
            let y = card.top() + px(PAD + (i as f32 + 0.5) * ROW);
            let at = style::label(g, card.left() + px(PAD), y, Align::Left, keys.clone(), style::PLAIN_SIZE, bold.clone(), style::c(p.panel_text));
            let to = style::label(g, card.left() + px(2.0 * PAD + left), y, Align::Left, what.clone(), style::PLAIN_SIZE, plain.clone(), style::c(p.panel_text));
            agent::record(g, agent::Node::label(format!("{keys}: {what}"), at.union(&to)));
        }
    })
    .absolute()
    .inset_0()
    .into_any_element()
}

/// The slides, alone on their display.
pub struct SlidesView {
    show: Rc<RefCell<Show>>,
    doc: ViewRef<Doc>,
    focus: FocusHandle,
    awake: bool,
    /// The page last drawn, kept up until the next one has been.
    last: RefCell<Option<Drawn>>,
}

impl SlidesView {
    pub fn new(show: Rc<RefCell<Show>>, doc: ViewRef<Doc>, cx: &mut Cx<Self>) -> SlidesView {
        super::say_about(cx, &show);
        SlidesView { show, doc, focus: FocusHandle::new(), awake: false, last: RefCell::default() }
    }

    fn paint(&self, g: &mut Painter, b: Bounds<Pixels>, full: bool) {
        if full {
            g.set_cursor_style(CursorStyle::None, b);
        }
        let show = &mut *self.show.borrow_mut();
        let i = show.at;
        if let Some(blank) = show.blank {
            let (colour, name) = match blank {
                Blank::Black => (olo_theme::rgb(0, 0, 0), "Black Screen"),
                Blank::White => (olo_theme::rgb(255, 255, 255), "White Screen"),
            };
            g.paint_quad(fill(b, style::c(colour)));
            agent::record(g, agent::Node::label(olo_kit::words::tr(name), b));
            return;
        }
        let colours = palette(show.look());
        let last = &self.last;
        // The bands, where the display is another shape: the slide's own
        // colour goes on into them.
        let bands = match &mut show.slides {
            Slides::Markdown { .. } => colours.document_background,
            Slides::Pages(_) => last.borrow().as_ref().map_or(olo_theme::rgb(0, 0, 0), |d| olo_theme::rgb(d.edge[0], d.edge[1], d.edge[2])),
        };
        g.paint_quad(fill(b, style::c(bands)));
        let at = paint_slide(g, b, show, i, &colours, Some(last));
        say_slide(g, at, show, i, show.place());
        // The next one, and the one before, ready to turn to.
        let s = g.scale_factor();
        let room = ((f32::from(b.size.width) * s).round() as u32, (f32::from(b.size.height) * s).round() as u32);
        for near in [show.next(), show.previous()].into_iter().flatten() {
            let of = show.size(near);
            match &mut show.slides {
                Slides::Markdown { pages, .. } => pages[near].ready(g, at),
                Slides::Pages(pages) => drop(pages.page((near, fitted(of, room)))),
            }
        }
    }
}

impl View for SlidesView {
    type Message = ();

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        chosen(&self.doc, command, cx);
        true
    }

    /// Closed as any window is: the talk ends, and closes it.
    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        ask(&self.doc, "end-talk".into(), cx);
        false
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.focus.focus_if_none(cx);
        if !self.awake {
            self.awake = true;
            cx.set_keep_awake(true);
        }
        let bar = MenuBar::of(self, cx, |v, _| menus(&v.show.borrow()));
        let (turn, keys, unattended) = {
            let show = self.show.borrow();
            (show.turn, show.keys && show.alone, show.unattended)
        };
        // (In a window a click may only be to bring it forward, or on its
        // way past: the room would see the slide turn.)
        let full = cx.is_fullscreen();
        let click = |command: &'static str| {
            cx.listener(move |v: &mut Self, _: &MouseDownEvent, cx| {
                if full {
                    ask(&v.doc, command.into(), cx);
                }
            })
        };
        let (next, previous) = (click("next-slide"), click("previous-slide"));
        div()
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                let asked = asked_by(&e.keystroke, &v.show.borrow());
                if let Some(command) = asked {
                    ask(&v.doc, command, cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(MouseButton::Left, next)
            .on_mouse_down(MouseButton::Right, previous)
            .child(div().h(px(0.0)).overflow_hidden().child(bar))
            .child(cx.canvas(move |v, g, b| v.paint(g, b, full)).paint_key(key_of((turn, full))).absolute().inset_0())
            .children(keys.then(|| keys_card(None, unattended)))
            .into_any_element()
    }
}

/// Seconds as a clock counts them: 4:07, 1:04:07.
fn counted(s: u64) -> String {
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// The speaker's view.
pub struct PresenterView {
    show: Rc<RefCell<Show>>,
    doc: ViewRef<Doc>,
    focus: FocusHandle,
    awake: bool,
    scroll: ScrollHandle,
    /// The notes laid out, and what they were laid out for.
    notes: Option<(u64, Rc<Page>)>,
    /// The slide the notes are scrolled for.
    of: usize,
    /// The clock's next second is asked for.
    ticking: bool,
    shown: bool,
}

pub struct Tick;

impl PresenterView {
    pub fn new(show: Rc<RefCell<Show>>, doc: ViewRef<Doc>, cx: &mut Cx<Self>) -> PresenterView {
        super::say_about(cx, &show);
        let of = show.borrow().at;
        PresenterView { show, doc, focus: FocusHandle::new(), awake: false, scroll: ScrollHandle::new(), notes: None, of, ticking: false, shown: true }
    }

    /// U and D: most of what shows of the notes, up or down.
    pub fn scroll_notes(&mut self, down: bool, cx: &mut Cx<Self>) {
        let step = f32::from(self.scroll.bounds().size.height) * 0.7;
        let (at, most) = (f32::from(self.scroll.offset().y), f32::from(self.scroll.max_offset().height));
        let to = (at + if down { -step } else { step }).clamp(-most, 0.0);
        self.scroll.set_offset(cx, point(px(0.0), px(to)));
    }

    /// The notes of the slide shown, for a column `width` wide.
    fn notes_page(&mut self, width: f32) -> Option<Rc<Page>> {
        let show = self.show.borrow();
        let blocks: &[Block] = show.notes_of(show.at);
        if blocks.is_empty() {
            return None;
        }
        let key = key_of((show.at, show.turn, width.to_bits(), show.notes.to_bits()));
        if self.notes.as_ref().is_none_or(|(k, _)| *k != key) {
            self.notes = Some((key, Rc::new(lay_out_notes(blocks, width, show.notes))));
        }
        self.notes.as_ref().map(|(_, page)| page.clone())
    }

    fn notes_view(&mut self, width: f32) -> Element {
        const PAD: f32 = 16.0;
        let page = self.notes_page(width - 2.0 * PAD - olo_kit::widgets::SCROLL_BAR - 4.0);
        let words = {
            let show = self.show.borrow();
            olo_preview::slides::words(show.notes_of(show.at))
        };
        let ground = theme::palette().document_background;
        let inside: Element = match page {
            Some(page) => {
                let h = page.h + 2.0 * PAD;
                canvas(move |g, b| {
                    let at = Bounds::new(point(b.left() + px(PAD), b.top() + px(PAD)), size(px(page.w), px(page.h)));
                    page.paint(g, at, &theme::palette());
                    agent::record(
                        g,
                        agent::Node { role: "Document", name: Some(olo_kit::words::tr("Notes").into()), value: Some(words.clone().into()), bounds: at, enabled: true, ..Default::default() },
                    );
                })
                .w_full()
                .h(px(h))
                .into_any_element()
            }
            None => canvas(|g, b| {
                let p = theme::palette();
                let at = style::label(
                    g,
                    b.left() + px(PAD),
                    b.top() + px(PAD + 8.0),
                    Align::Left,
                    olo_kit::words::tr("This slide has no notes."),
                    style::LEAD_SIZE,
                    style::ui_font(FontWeight::NORMAL),
                    style::disabled_text(&p),
                );
                agent::record(g, agent::Node::label(olo_kit::words::tr("This slide has no notes."), at));
            })
            .w_full()
            .h(px(40.0))
            .into_any_element(),
        };
        div().w_full().flex_1().min_h_0().child(ScrollView::new(&self.scroll).background(ground).child(inside)).into_any_element()
    }

    /// The slide as the room sees it, or the mark of a blank screen.
    fn current(&self, g: &mut Painter, b: Bounds<Pixels>) {
        let show = &mut *self.show.borrow_mut();
        let (i, colours) = (show.at, palette(show.look()));
        let inner = b.inset(px(1.0));
        let at = paint_slide(g, inner, show, i, &colours, None);
        if let Some(blank) = show.blank {
            let (ground, ink, name) = match blank {
                Blank::Black => (0, 255, "Black Screen"),
                Blank::White => (255, 0, "White Screen"),
            };
            g.paint_quad(fill(at, style::c(olo_theme::rgb(ground, ground, ground))));
            let said = olo_kit::words::tr(name);
            style::label(g, at.center().x, at.center().y, Align::Center, said, style::TITLE_SIZE, style::ui_font(FontWeight::BOLD), style::c(olo_theme::rgb(ink, ink, ink)));
            agent::record(g, agent::Node::label(said, at));
        }
        style::frame_rect(g, Bounds::from_corners(point(at.left() - px(1.0), at.top() - px(1.0)), point(at.right() + px(1.0), at.bottom() + px(1.0))), style::c(theme::palette().panel_text));
        say_slide(g, at, show, i, show.place());
    }

    fn next(&self, g: &mut Painter, b: Bounds<Pixels>) {
        let p = theme::palette();
        let show = &mut *self.show.borrow_mut();
        let Some(i) = show.next() else {
            let said = olo_kit::words::tr("This is the last slide.");
            let at = style::label_fit(g, b.left(), b.top() + px(12.0), Align::Left, said, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), style::disabled_text(&p), b.size.width);
            agent::record(g, agent::Node::label(said, at));
            return;
        };
        let colours = palette(show.look());
        let at = paint_slide(g, b.inset(px(1.0)), show, i, &colours, None);
        style::frame_rect(g, Bounds::from_corners(point(at.left() - px(1.0), at.top() - px(1.0)), point(at.right() + px(1.0), at.bottom() + px(1.0))), style::c(p.panel_text));
        say_slide(g, at, show, i, olo_kit::tr!("Next, slide {}", i + 1));
    }
}

/// What a line of the speaker's view is drawn in.
#[derive(Clone, Copy, Hash)]
enum Ink {
    Plain,
    Quiet,
    Warning,
}

impl Ink {
    fn colour(self, p: &Palette) -> olo_kit::Hsla {
        match self {
            Ink::Plain => style::c(p.panel_text),
            Ink::Quiet => style::secondary_text(p),
            Ink::Warning => style::c(p.warning),
        }
    }
}

/// A line of the speaker's view, as wide as its words.
fn line(text: impl Into<olo_kit::SharedString>, font_size: f32, weight: FontWeight, ink: Ink) -> Element {
    let text = text.into();
    line_in(line_width(text.clone(), font_size, weight), text, font_size, weight, ink)
}

fn line_width(text: impl Into<olo_kit::SharedString>, font_size: f32, weight: FontWeight) -> f32 {
    f32::from(style::text_width(text, font_size, style::ui_font(weight))).ceil() + 1.0
}

/// The width of a time that counts, with room for its widest digits: what
/// is beside it stays where it is.
fn counting_width(text: &str, weight: FontWeight) -> f32 {
    let widest: String = text.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
    line_width(widest, 20.0, weight)
}

fn line_in(w: f32, text: olo_kit::SharedString, font_size: f32, weight: FontWeight, ink: Ink) -> Element {
    let key = key_of((&*text, font_size.to_bits(), ink));
    canvas(move |g, b| {
        let at = style::label_fit(g, b.left(), b.center().y, Align::Left, text.clone(), font_size, style::ui_font(weight), ink.colour(&theme::palette()), b.size.width);
        agent::record(g, agent::Node::label(text.clone(), at));
    })
    .paint_key(key)
    .w(px(w))
    .h(px((font_size * 1.5).ceil()))
    .flex_none()
    .into_any_element()
}

/// How many of the slides that don't fit are named before the talk.
const MOST_WRONG: usize = 3;

/// How tall a slide's line in the speaker's view is ([`slide_line`]).
const LINE: f32 = 22.0;

/// A slide on a line of its own, which goes there when it is pressed:
/// `words`, and what is wrong with it at the right.
fn slide_line(i: usize, width: f32, words: String, ink: Ink, wrong: Option<&'static str>, doc: ViewRef<Doc>) -> Element {
    let look = (words.clone(), ink, wrong, width.to_bits());
    let name = words.clone();
    control(format!("slide {i}"), width + 2.0 * m::TIGHT, LINE, move |g, b, state| {
        let p = theme::palette();
        if let Some(band) = sidebar::row_ground(&p, false, true, state.hovered || state.pressed) {
            style::fill_rect(g, b, band);
        }
        let font = style::ui_font(FontWeight::NORMAL);
        let (left, mut right, y) = (b.left() + px(m::TIGHT), b.right() - px(m::TIGHT), b.center().y);
        if let Some(wrong) = wrong {
            let at = style::label(g, right, y, Align::Right, wrong, style::PLAIN_SIZE, font.clone(), Ink::Warning.colour(&p));
            right = at.left() - px(m::SPACING);
        }
        style::label_fit(g, left, y, Align::Left, words.clone(), style::PLAIN_SIZE, font, ink.colour(&p), right - left);
    })
    .look(look)
    .agent_value("Link", name, wrong.unwrap_or_default())
    .agent_inset(m::TIGHT, m::TIGHT)
    .on_click(move |_, cx| ask_there(doc, format!("go-to-slide:{}", i + 1), cx))
    .into_element()
    .ml(px(-m::TIGHT))
    .into_any_element()
}

impl View for PresenterView {
    type Message = Tick;

    fn message(&mut self, _: Tick, cx: &mut Cx<Self>) {
        self.ticking = false;
        cx.invalidate();
    }

    fn window_shown(&mut self, shown: bool, cx: &mut Cx<Self>) {
        self.shown = shown;
        cx.invalidate();
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        chosen(&self.doc, command, cx);
        true
    }

    fn close_requested(&mut self, cx: &mut Cx<Self>) -> bool {
        ask(&self.doc, "end-talk".into(), cx);
        false
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.focus.focus_if_none(cx);
        if !self.awake {
            self.awake = true;
            cx.set_keep_awake(true);
        }
        let bar = MenuBar::of(self, cx, |v, _| menus(&v.show.borrow()));
        let show = self.show.borrow();
        let (turn, place, typed, keys) = (show.turn, show.place(), show.typed.clone(), show.keys);
        // (The one display shows one of the two: this is the way back.)
        let back = show.screens.len() < 2 && show.receiver.is_none() && !show.windowed;
        let (time, paused, fits, animated, length) = (show.timer.spent(), show.timer.paused(), show.fits(show.at), show.animated(show.at), show.length());
        let (mirrored, of) = (show.mirrored.clone(), show.size(show.at));
        let at = show.at;
        drop(show);
        if self.of != at {
            self.of = at;
            self.scroll.set_offset(cx, point(px(0.0), px(0.0)));
        }
        // The clock: a tick as the second turns, a minute's when the
        // timer stands still, and none while nothing shows.
        if self.shown && !self.ticking {
            self.ticking = true;
            let next = if paused { olo_kit::clock::to_next_minute() } else { Duration::from_millis(1000 - u64::from(time.subsec_millis())) };
            cx.after(next, Tick);
        }

        let window = cx.viewport_size();
        let (w, h) = (f32::from(window.width) - 2.0 * m::WINDOW_INSET, f32::from(window.height) - 2.0 * m::WINDOW_INSET);
        const FOOT: f32 = 36.0;
        const LABEL: f32 = 18.0;
        // (Under the next slide: a heading and two lines at the least.)
        const AFTER: f32 = LABEL + m::TIGHT + 2.0 * LINE;
        let top = ((h - FOOT - 2.0 * m::SPACING) * 0.6).floor().max(120.0);
        let shape = of.0.max(1.0) / of.1.max(1.0);
        let big = (w * 0.64).min((top - LABEL - m::TIGHT) * shape).floor();
        let side = w - big - m::WINDOW_INSET;
        // (A line around each, a point wide.)
        let tall = |width: f32| ((width - 2.0) / shape).round() + 2.0;
        // As wide as its column, which ends where the notes do, unless
        // that leaves what is after it no room.
        let small = side.min((top - LABEL - m::TIGHT - m::SPACING - AFTER - 2.0) * shape).min(big).floor();

        let press = |command: &'static str| cx.listener(move |v: &mut Self, _: &olo_kit::ClickEvent, cx| ask(&v.doc, command.into(), cx));

        let doesnt_fit = olo_kit::words::tr("Doesn’t fit");
        let show = self.show.borrow();
        // Before the first slide is left there is time to mend the ones
        // that don't fit, so all of them are said there; later on, each is
        // marked where it comes up.
        let first = at == 0;
        let mut next = div().w_full().flex().gap(px(m::SPACING)).child(line(olo_kit::words::tr("Next Slide"), style::PLAIN_SIZE, FontWeight::BOLD, Ink::Plain));
        if let Some(left) = show.turns_in() {
            next = next.child(line(olo_kit::tr!("turns in {}", counted(left.as_millis().div_ceil(1000) as u64)), style::PLAIN_SIZE, FontWeight::NORMAL, Ink::Quiet));
        }
        if !first && show.next().is_some_and(|i| !show.fits(i)) {
            next = next.child(line(doesnt_fit, style::PLAIN_SIZE, FontWeight::NORMAL, Ink::Warning));
        }
        let mut aside = div().w(px(side)).flex().flex_col().gap(px(m::TIGHT)).child(next).child(cx.canvas(|v, g, b| v.next(g, b)).paint_key(turn).w(px(small)).h(px(tall(small))).flex_none());
        let mut room = top - LABEL - m::TIGHT - tall(small) - m::SPACING;
        if let Some(name) = mirrored {
            aside = aside
                .child(div().w_full().text_size(px(style::PLAIN_SIZE)).text_color(style::c(theme::palette().warning)).child(olo_kit::tr!("“{}” shows this display’s picture, with your notes.", name)))
                .child(Button::new("Use Separate Displays").on_click(press("separate-display")));
            room -= 2.0 * LINE + m::CONTROL_HEIGHT + 2.0 * m::TIGHT;
        }
        let mut lines = (room / LINE).max(0.0) as usize;
        let mut wrong = Vec::new();
        if first {
            wrong.extend(show.missing_fonts().iter().map(|font| line_in(side, olo_kit::tr!("The font “{}” isn’t installed.", font).into(), style::PLAIN_SIZE, FontWeight::NORMAL, Ink::Warning)));
            let mut over = (1..show.count()).filter(|i| !show.fits(*i));
            wrong.extend(over.by_ref().take(MOST_WRONG).map(|i| slide_line(i, side, olo_kit::tr!("Slide {} doesn’t fit", i + 1), Ink::Warning, None, self.doc)));
            let more = over.count();
            if more > 0 {
                wrong.push(line_in(side, olo_kit::tr!("and {} more", more).into(), style::PLAIN_SIZE, FontWeight::NORMAL, Ink::Warning));
            }
            wrong.truncate(lines);
            lines -= wrong.len();
        }
        aside = aside.children((!wrong.is_empty()).then(|| div().w_full().flex().flex_col().children(wrong)));
        // (The heading is a line of them.)
        // (Started over, the first follow the last.)
        let count = show.count();
        let after = (at + 2..at + 1 + lines).map(|i| if show.repeats() && i >= count { i - count } else { i }).take_while(|i| *i < count && *i != at).collect::<Vec<_>>();
        if !after.is_empty() {
            let after = after.into_iter().map(|i| {
                let title = show.title(i);
                let words = if title.is_empty() { format!("{}", i + 1) } else { format!("{}. {title}", i + 1) };
                slide_line(i, side, words, Ink::Plain, (!first && !show.fits(i)).then_some(doesnt_fit), self.doc)
            });
            aside = aside.child(line(olo_kit::words::tr("After That"), style::PLAIN_SIZE, FontWeight::BOLD, Ink::Plain)).child(div().w_full().flex().flex_col().children(after));
        }
        drop(show);

        // (Beside its heading, so that it is said of this slide.)
        let mut heading = div().w_full().flex().gap(px(m::SPACING)).child(line(olo_kit::words::tr("Current Slide"), style::PLAIN_SIZE, FontWeight::BOLD, Ink::Plain));
        if !fits {
            heading = heading.child(line(olo_kit::words::tr("This slide doesn’t fit. Its last lines are left out."), style::PLAIN_SIZE, FontWeight::NORMAL, Ink::Warning));
        }
        if animated {
            heading = heading.child(line(olo_kit::words::tr("This slide has animations. All of it shows at once."), style::PLAIN_SIZE, FontWeight::NORMAL, Ink::Quiet));
        }
        let left = div().w(px(big)).flex().flex_col().gap(px(m::TIGHT)).child(heading).child(
            div()
                .on_mouse_down(MouseButton::Left, cx.listener(|v: &mut Self, _: &MouseDownEvent, cx| ask(&v.doc, "next-slide".into(), cx)))
                .on_mouse_down(MouseButton::Right, cx.listener(|v: &mut Self, _: &MouseDownEvent, cx| ask(&v.doc, "previous-slide".into(), cx)))
                .child(cx.canvas(|v, g, b| v.current(g, b)).paint_key(turn).w(px(big)).h(px(tall(big)))),
        );

        let clock = {
            let now = olo_kit::clock::now();
            when::civil_time(now.hour as u32, now.minute as u32, None, when::twenty_four_hour())
        };
        // (The number typed stands where the slide's own does: the row has
        // no room for both in a narrow window.)
        let (place, place_ink, place_weight) = if typed.is_empty() { (place, Ink::Plain, FontWeight::BOLD) } else { (olo_kit::tr!("Go to {}", typed), Ink::Quiet, FontWeight::NORMAL) };
        let spent = counted(time.as_secs());
        let to_go = length.map(|length| {
            let (spent, length) = (time.as_secs(), length.as_secs());
            if spent <= length { (olo_kit::tr!("{} left", counted(length - spent)), Ink::Quiet) } else { (olo_kit::tr!("{} over", counted(spent - length)), Ink::Warning) }
        });
        let pause = Button::new(if paused { "Resume" } else { "Pause" }).id("pause-timer").on_click(press("pause-timer"));
        let reset = Button::new("Reset").on_click(press("reset-timer"));
        let back = back.then(|| Button::new("Back to Slides").on_click(press("swap-displays")));
        let options = Button::new("Options").menu().on_click(cx.listener(|v: &mut Self, _: &olo_kit::ClickEvent, cx| {
            let (menu, at, doc) = (super::options(olo_kit::Menu::new("Options"), &v.show.borrow()), cx.listener_bounds(), v.doc);
            olo_kit::menu::popup(cx, menu, at, olo_kit::Corner::BottomLeft, move |command, cx| ask_there(doc, command.to_owned(), cx));
        }));
        let list_keys = Button::new("Keys").on_click(press("talk-keys"));

        // What the row holds whatever its width, each with the gap before
        // it; then the time of day and Reset, while there is room for them.
        // (Deskbar shows the time too, and Reset is in Options.)
        let always = [
            line_width(place.clone(), 20.0, place_weight),
            m::SPACING,
            counting_width(&spent, FontWeight::BOLD),
            to_go.as_ref().map_or(-m::SPACING, |(words, _)| counting_width(words, FontWeight::NORMAL)),
            pause.natural_width(),
            back.as_ref().map_or(-m::SPACING, Button::natural_width),
            options.natural_width(),
            list_keys.natural_width(),
        ];
        let mut room = w - always.iter().map(|w| w + m::SPACING).sum::<f32>();
        let mut fits = |width: f32| {
            let fits = width <= room;
            room -= if fits { width } else { 0.0 };
            fits
        };
        let reset = Some(reset).filter(|b| fits(b.natural_width() + m::SPACING));
        let clock = Some(clock).filter(|c| fits(line_width(c.clone(), 20.0, FontWeight::NORMAL) + 2.0 * m::SPACING));

        let foot = div()
            .flex()
            .items_center()
            .gap(px(m::SPACING))
            .h(px(FOOT))
            .flex_none()
            .child(line(place, 20.0, place_weight, place_ink))
            .child(div().w(px(m::SPACING)))
            .child(line_in(counting_width(&spent, FontWeight::BOLD), spent.into(), 20.0, FontWeight::BOLD, if paused { Ink::Quiet } else { Ink::Plain }))
            .children(to_go.map(|(words, ink)| line_in(counting_width(&words, FontWeight::NORMAL), words.into(), 20.0, FontWeight::NORMAL, ink)))
            .child(pause)
            .children(reset)
            .child(div().flex_1())
            .children(back)
            .child(options)
            .child(list_keys)
            .children(clock.map(|clock| div().pl(px(m::SPACING)).child(line(clock, 20.0, FontWeight::NORMAL, Ink::Plain))));

        let notes = self.notes_view(w);
        let current = Bounds::new(point(px(m::WINDOW_INSET), px(m::WINDOW_INSET + LABEL + m::TIGHT)), size(px(big), px(tall(big))));
        div()
            .relative()
            .size_full()
            .bg(style::c(theme::palette().panel_background))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|v: &mut Self, e: &KeyDownEvent, cx| {
                let asked = asked_by(&e.keystroke, &v.show.borrow());
                if let Some(command) = asked {
                    ask(&v.doc, command, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().h(px(0.0)).overflow_hidden().child(bar))
            .child(
                div()
                    .size_full()
                    .p(px(m::WINDOW_INSET))
                    .flex()
                    .flex_col()
                    .gap(px(m::SPACING))
                    .child(div().h(px(top)).flex_none().flex().gap(px(m::WINDOW_INSET)).child(left).child(aside))
                    .child(notes)
                    .child(foot),
            )
            .children(keys.then(|| keys_card(Some(current), false)))
            .into_any_element()
    }
}
