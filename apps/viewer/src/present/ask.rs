//! View ▸ Present Unattended…: how such a talk is to go, asked before its
//! slides fill the screen, since it has no menus after that.
//! (`--unattended` asks nothing: nobody may be there to answer.)

use olo_kit::{
    ClickEvent, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, SharedString, Styled as _, View, ViewRef, WindowCx, WindowOptions, div,
    metrics as m, px, style, theme,
    widgets::{Button, CheckBox, MenuField, button_row, button_width, line_up},
};

use super::{AS_THE_FILE_SAYS, Deck, Displays, EVERY, Start, UNATTENDED_ADVANCE, every_said, gives_times};
use crate::Doc;

const WIDTH: f32 = 380.0;

/// What isn't chosen here is left open: the file still says it, also when
/// it is saved with something else, and the slides go to a better display
/// that is plugged in.
struct Ask {
    doc: ViewRef<Doc>,
    start: Start,
    displays: Displays,
    /// The file says how long its slides show.
    timed: bool,
    /// Whether they start over, where nothing is chosen.
    repeats: bool,
    focus: FocusHandle,
}

pub fn ask(doc: ViewRef<Doc>, start: Start, deck: Option<&Deck>, displays: Displays, cx: &mut WindowCx) {
    let repeats = deck.and_then(|d| d.settings.repeats).unwrap_or(true);
    let ask = Ask { doc, start: Start { asks: false, ..start }, displays, timed: deck.is_some_and(gives_times), repeats, focus: FocusHandle::new() };
    olo_kit::open_window_here(cx, WindowOptions::alert("Present Unattended", WIDTH, 120.0), move |cx| {
        ask.focus.focus(cx);
        ask
    });
}

impl Ask {
    fn done(&mut self, present: bool, cx: &mut Cx<Self>) {
        if present {
            // (The file is read once more: it may have been saved meanwhile.)
            let start = self.start.clone();
            self.doc.update(cx, move |d, cx| d.present(start, cx));
        }
        cx.close_window();
    }
}

impl View for Ask {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let inside = WIDTH - 2.0 * m::WINDOW_INSET;
        let chosen = self.start.chosen;
        // Each time to choose, after what the file says.
        let times: Vec<Option<u32>> = self.timed.then_some(None).into_iter().chain(EVERY.map(Some)).collect();
        let now = times.iter().position(|t| *t == chosen.advance.or((!self.timed).then_some(UNATTENDED_ADVANCE))).unwrap_or(0);
        let said = times.iter().map(|t| t.map_or_else(|| olo_kit::words::of(AS_THE_FILE_SAYS), |s| every_said(s).into())).collect();
        let mut fields = vec![MenuField::new("every", said, now).label("Turn slides:").width(inside).on_change(cx.listener(move |a: &mut Ask, i: &usize, cx| {
            a.start.chosen.advance = times.get(*i).copied().flatten();
            cx.invalidate();
        }))];
        if self.displays.shown.len() > 1 {
            let on = self.displays.places(self.start.on.as_deref(), false).slides;
            let now = self.displays.shown.iter().position(|d| Some(&d.name) == on.as_ref()).unwrap_or(0);
            let said = self.displays.shown.iter().map(|d| SharedString::from(self.displays.listed(d))).collect();
            fields.push(MenuField::new("display", said, now).label("Display:").width(inside).on_change(cx.listener(|a: &mut Ask, i: &usize, cx| {
                a.start.on = a.displays.shown.get(*i).map(|d| d.name.clone());
                cx.invalidate();
            })));
        }
        let bw = button_width("Present", false).max(button_width("Cancel", false));
        div()
            .p(px(m::WINDOW_INSET))
            .flex()
            .flex_col()
            .gap(px(m::STACK))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|a: &mut Ask, e: &KeyDownEvent, cx| {
                if e.keystroke.key == "escape" {
                    a.done(false, cx);
                    cx.stop_propagation();
                }
            }))
            .children(line_up(fields, 0.0))
            .child(CheckBox::new("Start over after the last slide", chosen.repeats.unwrap_or(self.repeats)).on_toggle(cx.listener(|a: &mut Ask, on: &bool, cx| {
                a.start.chosen.repeats = Some(*on);
                cx.invalidate();
            })))
            .child(div().text_color(style::secondary_text(&theme::palette())).child(olo_kit::words::tr("Only the slides show. Press Escape to end the talk.")))
            .child(
                button_row()
                    .pt(px(m::TIGHT))
                    .child(Button::new("Cancel").min_width(bw).on_click(cx.listener(|a: &mut Ask, _: &ClickEvent, cx| a.done(false, cx))))
                    .child(Button::new("Present").default(true).min_width(bw).on_click(cx.listener(|a: &mut Ask, _: &ClickEvent, cx| a.done(true, cx)))),
            )
            .into_any_element()
    }
}
