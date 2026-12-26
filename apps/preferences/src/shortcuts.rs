//! Keyboard ▸ Shortcuts: every shortcut of the keyboard profile:
//! app_server's (tiling, workspaces, Twitcher, Find, screenshots, …),
//! then every app's (Copy, Close, …) and each app's own (Tracker's Move to
//! Trash), as the profile's platform writes keys. Press Return on a shortcut,
//! then type new ones: app_server records them (only it can tell ⌘ from
//! Ctrl) and they replace the old, taken from any other shortcut that
//! had them. Any change makes a platform's profile "… (Customized)".
//!
//! A shortcut can be two chords in turn (`olo_protocol::Keys`: the first
//! begins a group, the second picks from it): Add a Second Key, for the
//! shortcut just given a chord, records the second. It is asked for, not
//! waited for after every chord: the next key typed after giving a
//! shortcut its keys is as likely that shortcut being tried.
//!
//! Search matches each row by its title, group and displayed keys.
//! Excluding a word hides the row even when the group matches. A
//! heading stays visible while at least one shortcut matches.

mod commands;

use std::rc::Rc;

use olo_kit::{
    Bounds, Child, Cx, FontWeight, Painter, ParentElement as _, Pixels, Styled as _, div, metrics as m,
    palette::Palette,
    point, px,
    search::{Query, SearchEvent, SearchField, search_field},
    size,
    style::{self, c},
    theme,
    widgets::{Button, Column, ColumnListView, ListModel, StringView, TextField},
};
use olo_protocol::{
    Chord, Keys, Settings, app_keys, letters,
    shortcuts::{self, CommandShortcut, Entry, FIXED, Fixed, GROUPS, KeyboardProfile, Platform, RELEASE, Refusal, Reserved, SHORTCUTS, Shadowed, Whose},
};

use crate::{PanelView, form::Ui, keyboard, server::Server};

pub struct State {
    commands: commands::Commands,
    /// The shortcut being recorded (its id).
    recording: Option<&'static str>,
    /// The chord the shortcut being recorded has: what's recorded now is
    /// its second (Add a Second Key).
    first: Option<Chord>,
    /// The shortcut last given one chord here, and the chord: the one
    /// Add a Second Key adds to.
    last: Option<(&'static str, Chord)>,
    note: Option<Note>,
    /// The name being typed for the profile's Save As.
    pub saving: Option<Child<TextField>>,
    list: ListModel,
    rows: Rc<Vec<Row>>,
    /// The search field above the list.
    search: Child<SearchField>,
    /// The text in the search field. Each `SearchEvent::Changed` sets
    /// this value again.
    searched: String,
    /// The rows that show (indices into `rows`).
    shown: Rc<Vec<usize>>,
    /// The search text, the profile and the keyboard's layout
    /// (`letters::generation`) that `shown` agrees with. When one of them
    /// changes, the panel finds the rows again. The panel examines the keys
    /// as the profile and the layout write them.
    shown_for: Option<(String, olo_protocol::shortcuts::KeyboardProfile, u64)>,
    /// The shortcuts that another has the keys of on this layout.
    shadowed: Rc<Vec<Shadowed>>,
    /// The profile, the layout and the keys that start one of the person's
    /// commands that `shadowed` agrees with. (Not the search text: every
    /// shortcut is weighed against every other.)
    shadowed_for: Option<(olo_protocol::shortcuts::KeyboardProfile, u64, Vec<String>)>,
}

/// What came of the last change, or why there was none, said under the
/// list.
struct Note {
    text: String,
    /// The shortcuts as the change left them: it is said only while they
    /// stand so (after Revert or Defaults it was still said, of keys that
    /// had gone back: QA 005).
    then: KeyboardProfile,
    /// Whether the panel has been drawn with them yet: the change is on
    /// its way to the settings the panel draws from as it is made.
    seen: bool,
    /// The row selected as it was said (its place in `State::rows`), of
    /// one that is only said until another is.
    row: Option<usize>,
}

impl State {
    /// The selected row's place in `rows`.
    fn selected(&self) -> Option<usize> {
        self.shown.get(self.list.selected_row()?).copied()
    }

    /// Says why nothing was changed, until another row is selected.
    fn refuse(&mut self, text: String, profile: &KeyboardProfile) {
        self.note = Some(Note { text, then: profile.clone(), seen: true, row: self.selected() });
    }

    /// A shortcut's keys are being typed: nothing else of the panel's
    /// is to be pressed meanwhile (Defaults, Revert).
    pub fn recording(&self) -> bool {
        self.recording.is_some() || self.commands.editor.is_some()
    }

    pub fn leave_tab(&mut self, server: &Server) {
        if self.recording.take().is_some() || self.commands.recording() {
            server.record_shortcut(false);
            self.commands.stop_recording();
            self.first = None;
        }
    }

    pub fn received(&mut self, answer: Result<Vec<shortcuts::CommandShortcut>, String>, cx: &mut Cx<PanelView>) {
        self.commands.busy = false;
        // (An editor opened since they were asked for goes by those it was
        // opened on. They are asked for again when it closes.)
        self.commands.loaded = std::mem::take(&mut self.commands.saving) || self.commands.editor.is_none();
        if !self.commands.loaded {
            return;
        }
        match answer {
            Ok(commands) if commands == self.commands.rows && self.commands.editor.is_none() => self.commands.error = None,
            Ok(commands) => {
                // (The same rows with other keys leave the list where it is.)
                let moved = commands.len() != self.commands.rows.len() || self.commands.editor.is_some();
                let mut all = Vec::new();
                if !commands.is_empty() {
                    all.push(Row::Group("Commands"));
                    for (i, row) in commands.iter().enumerate() {
                        all.push(Row::Command(i, row.name.clone(), row.keys.iter().filter_map(|key| key.parse().ok()).collect()));
                    }
                }
                all.extend(rows());
                self.rows = Rc::new(all);
                self.commands.rows = commands;
                self.commands.editor = None;
                self.commands.error = None;
                (self.shown_for, self.shadowed_for) = (None, None);
                if moved {
                    self.list.state_mut().selected.clear();
                    self.list.scroll().set_offset(cx, point(px(0.0), px(0.0)));
                }
            }
            Err(message) => self.commands.error = Some(message),
        }
        cx.notify();
    }

    // A new search can hide the row. A profile change can also replace
    // its first key before the second click reaches us.
    fn second_target(&self, s: &Settings) -> Option<(&'static str, Chord)> {
        let (id, first) = self.last?;
        let (text, profile, ..) = self.shown_for.as_ref()?;
        if self.recording.is_some() || text != &self.searched || profile != &s.keyboard.profile {
            return None;
        }
        match &self.rows[self.selected()?] {
            Row::Shortcut(e) if e.id == id && e.keys(profile) == [Keys::from(first)] => Some((id, first)),
            _ => None,
        }
    }

    pub fn new(cx: &mut Cx<PanelView>) -> State {
        let search = search_field(cx, "Find a command or key…");
        cx.subscribe(&search, |v: &mut PanelView, e: &SearchEvent, cx| {
            if let SearchEvent::Changed = e
                && let Some(st) = keyboard::state_of(v).map(|k| &mut k.shortcuts)
            {
                st.searched = st.search.read(cx).text(cx).to_owned();
                // Show the results from the top of the list.
                st.list.scroll().set_offset(cx, point(px(0.0), px(0.0)));
                cx.notify();
            }
        });
        State {
            commands: commands::Commands::default(),
            recording: None,
            first: None,
            last: None,
            note: None,
            saving: None,
            list: ListModel::new(false),
            rows: Rc::new(rows()),
            search,
            searched: String::new(),
            shown: Rc::default(),
            shown_for: None,
            shadowed: Rc::default(),
            shadowed_for: None,
        }
    }
}

enum Row {
    Group(&'static str),
    Shortcut(Entry),
    /// Olo Rescue's keys, which can't be changed.
    Fixed(&'static Fixed),
    Command(usize, String, Vec<Keys>),
}

fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for g in GROUPS {
        rows.push(Row::Group(g));
        rows.extend(SHORTCUTS.iter().filter(|i| i.group == *g).filter_map(|i| shortcuts::entry(i.id)).map(Row::Shortcut));
        rows.extend(FIXED.iter().filter(|f| f.group == *g).map(Row::Fixed));
    }
    let apps = std::iter::once(None).chain(app_keys::APPS.iter().map(|(a, _)| Some(*a)));
    for app in apps {
        let keys: Vec<Entry> = shortcuts::entries().filter(|e| e.scope == Some(app)).collect();
        if !keys.is_empty() {
            rows.push(Row::Group(app_keys::app_title(app)));
            rows.extend(keys.into_iter().map(Row::Shortcut));
        }
    }
    rows
}

/// Returns the rows that agree with `text` (indices into `rows`). The
/// keys are written as the profile in `s` writes them. If `text` has no
/// words, the function returns all the rows.
fn found(rows: &[Row], text: &str, s: &Settings) -> Vec<usize> {
    let query = Query::parse(text, &[]);
    if query.is_empty() {
        return (0..rows.len()).collect();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let Row::Group(name) = &rows[i] else {
            i += 1;
            continue;
        };
        let group = olo_kit::words::tr(name);
        let end = rows[i + 1..].iter().position(|r| matches!(r, Row::Group(_))).map_or(rows.len(), |n| i + 1 + n);
        let hits: Vec<usize> = (i + 1..end)
            .filter(|&j| match &rows[j] {
                Row::Shortcut(e) => query.words_in(&[olo_kit::words::tr(e.title), e.title, group, name, &keys_text(e, s)]),
                Row::Fixed(f) => query.words_in(&[olo_kit::words::tr(f.title), f.title, group, name, &(f.keys)(s.keyboard.profile.platform).label_in(&s.keyboard.profile)]),
                Row::Command(_, title, keys) => query.words_in(&[title, group, name, &Keys::labels_in(keys, &s.keyboard.profile)]),
                Row::Group(_) => false,
            })
            .collect();
        if !hits.is_empty() {
            out.push(i);
            out.extend(hits);
        }
        i = end;
    }
    out
}

/// The keys' place in the row whose keys are being typed: a field waiting
/// for them, as a text field with the keyboard is (its white in the
/// keyboard's ring, the caret drawn as the kit draws one), at the row's
/// right where the keys go. `words` is the first chord, typed (the caret
/// after it, for the second), or what to do, in a hint's grey with the
/// caret at its start as an empty field's. (A row being recorded looked
/// like any chosen row: the looks at Keyboard, 2026-11-20, "a well, a
/// caret".)
fn waiting_field(g: &mut Painter, row: Bounds<Pixels>, words: &str, typed: bool, p: &Palette) {
    let font = style::ui_font(FontWeight::NORMAL);
    let w = f32::from(style::text_width(words.to_owned(), style::PLAIN_SIZE, font.clone())).ceil();
    let width = (w + 2.0 * m::TEXT_INSET + 2.0 * CARET_ROOM).max(KEYS_FIELD).min(f32::from(row.size.width) - FIELD_END);
    let words = style::fit(g, words.to_owned().into(), style::PLAIN_SIZE, &font, px((width - 2.0 * m::TEXT_INSET - 2.0 * CARET_ROOM).max(0.0)));
    // (A list's row is 20 points: a field's two-line sunken bevel in it
    // left a line of text no room for its descenders, so the field is a
    // text field's white and the keyboard's ring, one line, the row's
    // height (a point in from the row, the descenders touched the ring:
    // both looks, 2026-11-29), its right edge the keys column's.)
    let field = style::snap(g, Bounds { origin: point(row.right() - px(FIELD_END + width), row.top()), size: size(px(width), row.size.height) });
    style::fill_rect(g, field, c(p.document_background));
    style::frame_rect(g, field, c(p.keyboard_navigation));
    let (x, y) = (style::snap_coord(g, field.left() + px(m::TEXT_INSET)), row.center().y);
    let caret_at = if typed {
        let drawn = style::label(g, x, y, style::Align::Left, words.clone(), style::PLAIN_SIZE, font, c(p.document_text));
        drawn.right() + px(CARET_ROOM)
    } else {
        // (Clear of the caret before it: at the caret, its "T" touched
        // it.)
        style::label(g, x + px(CARET_ROOM), y, style::Align::Left, words.clone(), style::PLAIN_SIZE, font, style::disabled_text(p));
        x
    };
    // (As tall as the words' capitals and descenders, in from the ring.)
    let tall = CARET.min(f32::from(field.size.height) - 6.0);
    let caret = Bounds { origin: point(style::snap_coord(g, caret_at), style::snap_coord(g, y - px(tall / 2.0))), size: size(style::hairline(g), px(tall)) };
    style::fill_rect(g, caret, c(p.navigation_base));
}

/// The caret's height in the field.
const CARET: f32 = 13.0;

/// The field a shortcut's keys are typed into: as wide as its words, this
/// at least (a chord of four keys and a second), its right edge where the
/// keys column ends (as far in from the row's as the keys are: at 4 it
/// stood 4 points past them, near the scroll bar: both looks,
/// 2026-11-29), and the room between its caret and its words.
const KEYS_FIELD: f32 = 112.0;
const FIELD_END: f32 = 8.0;
const CARET_ROOM: f32 = 3.0;

/// How a shortcut's keys read: "⇧⌘←", several with a comma between
/// (two chords in turn have room between: "⌃⌥⌘Z  V"), or "None".
fn keys_text(e: &Entry, s: &Settings) -> String {
    let p = &s.keyboard.profile;
    let keys = e.keys(p);
    if keys.is_empty() { olo_kit::words::tr("None").to_owned() } else { olo_protocol::Keys::labels_in(&keys, p) }
}

/// Why `keys` do nothing on the keyboard's layout, where they don't: no key
/// types one of them, or another shortcut has them.
fn idle(whose: Whose, keys: &Keys, shadowed: &[Shadowed], commands: &[CommandShortcut]) -> Option<String> {
    let letters = letters::current();
    if let Some(c) = std::iter::once(keys.first).chain(keys.then).find_map(|chord| letters.missing(chord)) {
        return Some(olo_kit::tr!("No key types {} on this layout.", c));
    }
    let by = shadowed.iter().find(|s| s.whose == whose && s.keys == *keys)?.by;
    let title = match by {
        Whose::Entry(id) => shortcuts::entry(id).map(|e| olo_kit::words::tr(e.title)),
        Whose::Command(n) => commands.get(n).map(|c| c.name.as_str()),
    };
    Some(olo_kit::tr!("“{}” uses these keys on this layout.", title?))
}

/// What is said of Olo Rescue's keys.
const FIXED_KEYS: &str = "These keys can’t be changed. They open Olo Rescue whatever your settings are.";

/// Why a shortcut wasn't given the keys typed for it.
fn refused(why: Refusal, platform: Platform) -> String {
    match why {
        Refusal::Needed(keys) => olo_kit::tr!("“Release keyboard capture” always needs keys. It still has {}.", keys.label(platform)),
        Refusal::Release(chord) => olo_kit::tr!("{} is kept for “Release keyboard capture”. Choose other keys.", chord.label(platform)),
        Refusal::Reserved(Reserved::Quit, chord) => olo_kit::tr!("{} is kept for quitting Olo in an emergency. Choose other keys.", chord.label(platform)),
        Refusal::Reserved(Reserved::Console, chord) => olo_kit::tr!("{} is kept for switching to a text console. Choose other keys.", chord.label(platform)),
        Refusal::Reserved(Reserved::Rescue, chord) => olo_kit::tr!("{} is kept for Olo Rescue. Choose other keys.", chord.label(platform)),
        Refusal::Hardware => olo_kit::words::tr("Olo keeps these keys for typing or desktop shortcuts. Choose other keys.").to_owned(),
        Refusal::Types => {
            let [a, b, c] = match platform {
                Platform::Mac => ["⌃", "⌥", "⌘"],
                Platform::Windows => ["Ctrl", "Alt", "Win"],
                Platform::Beos => ["Ctrl", "Alt", "Opt"],
            };
            olo_kit::tr!("Keys that type are kept for typing. Add {}, {} or {}.", a, b, c)
        }
    }
}

/// `changes`: how many times app_server may have changed the commands.
pub fn ui(ui: &mut Ui, server: &Server, st: &mut State, changes: u64) {
    if st.commands.editor.is_none() && !st.commands.busy && !(st.commands.loaded && st.commands.seen == changes) && keyboard::live() {
        st.commands.seen = changes;
        st.commands.ask(ui.cx);
    }
    if st.commands.editor.is_some() {
        commands::editor(ui, server, &mut st.commands);
        return;
    }
    // The keys typed while recording (or that it ended).
    if let Some(id) = st.recording
        && let Some(recorded) = server.take_recorded()
    {
        st.recording = None;
        let first = st.first.take();
        // What it's given: the chord typed; with a first chord, that and
        // the one typed, in turn. (Esc, or no key, for a second: it
        // keeps the one it has.)
        let typed = recorded.map(|keys| if keys.is_empty() { None } else { keys.parse::<Chord>().ok() });
        let given = match (first, typed) {
            (_, None) | (Some(_), Some(None)) => None,
            (None, Some(chord)) => Some(chord.map(Keys::from)),
            (Some(first), Some(Some(then))) => Some(Some(Keys { first, then: Some(then) })),
        };
        (st.last, st.note) = (None, None);
        let profile = &ui.s.keyboard.profile;
        let platform = profile.platform;
        let command = |key: Keys| st.commands.rows.iter().find(|c| c.keys.iter().filter_map(|k| k.parse::<Keys>().ok()).any(|k| k.clashes(&key)));
        if let Some(keys) = given {
            if let Some(why) = shortcuts::refuse_keys(id, keys, profile) {
                st.refuse(refused(why, platform), profile);
            } else if let Some(row) = keys.and_then(command) {
                st.refuse(olo_kit::tr!("“{}” already uses these keys. Choose other keys.", row.name), profile);
            } else {
                let mut keyboard = ui.s.keyboard.clone();
                let taken = keyboard.record(id, keys);
                let then = keyboard.profile.clone();
                crate::prefs().edit_as("", "Shortcut", |s| s.keyboard = keyboard);
                // (Release is one chord.)
                st.last = keys.and_then(|k| k.single()).filter(|_| id != RELEASE).map(|c| (id, c));
                let taken: Vec<&str> = taken.into_iter().map(olo_kit::words::tr).collect();
                if !taken.is_empty() {
                    let text = olo_kit::tr!("{} was taken from “{}”.", keys.map(|c| c.label(platform)).unwrap_or_default(), taken.join("”, “"));
                    st.note = Some(Note { text, then, seen: false, row: None });
                }
            }
        }
    }

    ui.settings_section("Keyboard Profile", |ui| keyboard::profile(ui, st.saving.as_ref()));
    let s = ui.s.clone();
    let layout = letters::generation();
    if st.shadowed_for.as_ref().is_none_or(|(profile, on, starting)| *profile != s.keyboard.profile || *on != layout || *starting != s.keyboard.command_keys) {
        st.shadowed = Rc::new(shortcuts::shadowed_in_list(&s.keyboard.profile, &st.commands.rows, &s.keyboard.command_keys, &letters::current()));
        st.shadowed_for = Some((s.keyboard.profile.clone(), layout, s.keyboard.command_keys.clone()));
    }
    if st.shown_for.as_ref().is_none_or(|(text, profile, on)| *text != st.searched || *profile != s.keyboard.profile || *on != layout) {
        let selected = st.list.selected_row().and_then(|i| st.shown.get(i)).copied();
        st.shown = Rc::new(found(&st.rows, &st.searched, &s));
        let selected = selected.and_then(|old| st.shown.iter().position(|i| *i == old)).or_else(|| st.shown.iter().position(|i| !matches!(st.rows[*i], Row::Group(_))));
        st.list.state_mut().selected.clear();
        if let Some(index) = selected {
            st.list.select_row(index);
        }
        st.shown_for = Some((st.searched.clone(), s.keyboard.profile.clone(), layout));
    }
    let rows = st.rows.clone();
    let shown = st.shown.clone();
    let shadowed = st.shadowed.clone();
    let commands = st.commands.rows.clone();
    let has_own = !s.keyboard.profile.shortcuts.is_empty();
    let recording = st.recording;
    let has_first = st.first;
    let n = shown.len();
    let server2 = server.clone();
    let open = ui.on_view(move |v, i: &usize, cx| {
        let Some(st) = keyboard::state_of(v).map(|k| &mut k.shortcuts) else { return };
        let row = st.shown.get(*i).and_then(|r| st.rows.get(*r));
        if let Some(Row::Fixed(_)) = row {
            if st.recording.take().is_some() {
                server2.record_shortcut(false);
            }
            (st.first, st.last) = (None, None);
            if let Some(s) = &crate::prefs().settings {
                st.refuse(olo_kit::words::tr(FIXED_KEYS).to_owned(), &s.keyboard.profile);
            }
            cx.notify();
            return;
        }
        if let Some(Row::Command(index, ..)) = row {
            if st.recording.is_none() && !st.commands.busy {
                st.commands.open(Some(*index), cx);
            }
            return;
        }
        let Some(Row::Shortcut(info)) = row else { return };
        let id = info.id;
        st.first = None;
        if st.recording == Some(id) {
            st.recording = None;
            server2.record_shortcut(false);
        } else {
            st.recording = Some(id);
            st.note = None;
            st.last = None;
            server2.take_recorded();
            server2.record_shortcut(true);
        }
        cx.notify();
    });
    // Add a Second Key: the shortcut last given a chord records another,
    // to be pressed after it.
    let server3 = server.clone();
    let second = ui.on_click_view(move |v, cx| {
        let Some(st) = keyboard::state_of(v).map(|k| &mut k.shortcuts) else { return };
        let Some((id, chord)) = crate::prefs().settings.as_ref().and_then(|s| st.second_target(s)) else { return };
        (st.recording, st.first, st.note) = (Some(id), Some(chord), None);
        server3.take_recorded();
        server3.record_shortcut(true);
        cx.notify();
    });
    let profile = s.keyboard.profile.clone();
    let columns = [Column::new("Command", 240.0).no_sort(), Column::new("Keys", 146.0).no_sort(), Column::new("Second key", 106.0).no_sort()];
    let list = ColumnListView::new(ui.cx, "keyboard-shortcuts", &st.list, columns, n, move |_: &PanelView, cell, g| {
        let row = &rows[shown[cell.row]];
        let p = theme::palette();
        if let Row::Group(name) = row {
            if cell.column == 0 {
                cell.text_with(g, olo_kit::words::tr(name), style::ui_font(FontWeight::BOLD), cell.text_color);
            }
            return;
        }
        let (assigned, fixed);
        let (whose, keys) = match row {
            Row::Command(n, _, keys) => (Whose::Command(*n), keys.as_slice()),
            Row::Shortcut(info) => {
                assigned = info.keys(&s.keyboard.profile);
                (Whose::Entry(info.id), assigned.as_slice())
            }
            Row::Fixed(f) => {
                fixed = [Keys::from((f.keys)(profile.platform))];
                (Whose::Entry(f.id), fixed.as_slice())
            }
            Row::Group(_) => return,
        };
        // (A shortcut that can't be pressed on this layout is dim, and its
        // tip says why. One with other keys that can be is as the rest.)
        let mut idle = keys.iter().map(|keys| idle(whose, keys, &shadowed, &commands)).collect::<Option<Vec<_>>>().unwrap_or_default();
        if !idle.is_empty() {
            let why = idle.swap_remove(0);
            cell.text_color = style::disabled_text(&p);
            olo_kit::cut::note(g, why.clone().into(), cell.bounds);
            if cell.column == 2 {
                cell.say(why);
            }
        }
        if cell.column == 0 {
            match row {
                Row::Shortcut(info) => cell.text(g, olo_kit::words::tr(info.title)),
                Row::Command(_, title, _) => cell.text(g, title.clone()),
                Row::Fixed(f) => {
                    let (title, font) = (olo_kit::words::tr(f.title), style::ui_font(FontWeight::NORMAL));
                    let named = px(m::CELL_INSET) + style::text_width(title, style::PLAIN_SIZE, font.clone());
                    let mark = format!(" · {}", olo_kit::words::tr("Can’t be changed"));
                    let room = cell.bounds.size.width - px(m::CELL_INSET) - named;
                    style::label_whole(g, cell.bounds.left() + named, cell.bounds.center().y, mark, style::PLAIN_SIZE, font.clone(), style::secondary_on(&p, cell.ground), room);
                    cell.text_read_as(g, title, olo_kit::tr!("{}, can’t be changed", title), font, cell.text_color);
                }
                Row::Group(_) => {}
            }
            return;
        }
        if matches!(row, Row::Shortcut(info) if recording == Some(info.id)) {
            if cell.column == 1 {
                let text = has_first.map(|chord| format!("{}  …", chord.label_in(&profile))).unwrap_or_else(|| olo_kit::words::tr("Type the keys…").to_owned());
                cell.say(text.clone());
                waiting_field(g, cell.bounds, &text, has_first.is_some(), &p);
            }
            return;
        }
        // Alternatives stay together. Only a single sequence can be
        // split across columns without losing which strokes go together.
        let text = match (keys, cell.column) {
            ([key], 1) => key.first.label_in(&profile),
            ([key], _) => key.then.map(|c| c.label_in(&profile)).unwrap_or_default(),
            ([], 1) => olo_kit::words::tr("None").to_owned(),
            (_, 1) => Keys::labels_in(keys, &profile),
            _ => return,
        };
        if text.is_empty() {
            return;
        }
        let width = style::key_combo_width(&text);
        if keys.is_empty() || width + 2.0 * m::CELL_INSET > f32::from(cell.bounds.size.width) {
            cell.text(g, text);
        } else {
            let right = cell.bounds.left() + px(m::CELL_INSET + width);
            style::key_combo(g, point(right, cell.bounds.center().y), &text, cell.text_color);
            cell.say(text);
        }
    })
    .empty_text("Nothing matches.")
    .on_open(open)
    .on_select(ui.on_view(|v, _, cx| {
        if let Some(k) = keyboard::state_of(v) {
            let st = &mut k.shortcuts;
            if let Some((id, _)) = st.last
                && !matches!(st.list.selected_row().and_then(|i| st.shown.get(i)).map(|i| &st.rows[*i]), Some(Row::Shortcut(info)) if info.id == id)
            {
                st.last = None;
            }
        }
        cx.notify();
    }));

    let selected = st.selected();
    match &mut st.note {
        Some(note) if note.row.is_some() && note.row != selected => st.note = None,
        Some(note) if note.then == ui.s.keyboard.profile => note.seen = true,
        Some(Note { seen: true, .. }) => st.note = None,
        _ => {}
    }
    let tr = |text: &'static str| olo_kit::words::tr(text).to_owned();
    let text = match (&st.recording, st.first, &st.note) {
        (Some(_), Some(chord), _) => olo_kit::tr!("Type the key to press after {}. Esc leaves it as it is.", chord.label_in(&ui.s.keyboard.profile)),
        (Some(id), None, _) if *id == RELEASE => tr("Type the keys. Esc cancels."),
        (Some(_), None, _) => tr("Type the keys. Esc cancels; ⌫ removes them."),
        (None, _, Some(note)) => note.text.clone(),
        (None, _, None) => match selected.map(|i| &st.rows[i]) {
            Some(Row::Shortcut(e)) if e.id == RELEASE => tr("Return edits these keys. They take the keyboard back from an app that captured it."),
            Some(Row::Fixed(_)) => tr(FIXED_KEYS),
            _ => tr("Return edits the selected shortcut."),
        },
    };
    let can_add = st.second_target(ui.s).is_some();
    let add = ui.on_click_view(|v, cx| {
        if let Some(k) = keyboard::state_of(v) {
            k.shortcuts.commands.open(None, cx);
        }
    });
    if let Some(error) = &st.commands.error {
        ui.problem_note(error.clone());
    }
    // (Only the idle hint steps back: what to type now, and what a
    // change took, are said in full.)
    let dim = st.note.is_none() && st.recording.is_none();
    let defaults = ui.edit_click(|s| {
        s.keyboard.profile.shortcuts.clear();
        s.keyboard.profile_changed();
    });
    let clear_note = ui.on_click_view(|v, cx| {
        if let Some(k) = keyboard::state_of(v) {
            k.shortcuts.note = None;
        }
        cx.notify();
    });
    // (The note a line of its own under the list, whose caption it is,
    // nearer it than the buttons are: beside two buttons it had half
    // the width, and English's wrapped too. It wraps where a language's
    // words are longer. A section under the profile's box, more than the
    // gaps inside it: at the page's spacing, it was no further from the box
    // than the box's own rows were apart: both looks, 2026-11-29.)
    ui.add(
        div()
            .mt(px(keyboard::SECTIONS_APART - m::SPACING))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(m::TIGHT))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .items_center()
                    .flex_shrink_0()
                    .child(div().flex_1().min_w_0().child(&st.search))
                    .child(Button::new("Add Command…").enabled(st.recording.is_none() && !st.commands.busy && st.commands.error.is_none()).on_click(add)),
            )
            .child(div().flex_1().min_h(px(128.0)).child(list))
            .child(div().w_full().min_w_0().flex_shrink_0().child(StringView::new(text).dim(dim).wrap(true))),
    );
    ui.add(
        div()
            .flex()
            .flex_row()
            .items_center()
            // (The one shortcut's at the left, under the note about it;
            // every shortcut's at the right.)
            .justify_between()
            .gap(px(m::SPACING))
            // (Two chords in turn: the first begins a group, as ⌃⌥⌘Z does
            // Zoom's; the second picks from it.)
            .child(olo_kit::tip::on(
                olo_kit::IntoElement::into_element(Button::new("Add a Second Key").enabled(can_add).on_click(second)),
                "shortcut-second",
                "The shortcut you just gave keys can have a second, pressed after them: the first keys begin a group of shortcuts, the second picks one.",
            ))
            .child(Button::new("All Default Keys").enabled(has_own && st.recording.is_none()).on_click(move |window, cx| {
                defaults(window, cx);
                clear_note(window, cx);
            })),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the found rows are: a group's name, or a shortcut's id.
    fn names(rows: &[Row], found: &[usize]) -> Vec<&'static str> {
        found
            .iter()
            .map(|&i| match &rows[i] {
                Row::Group(g) => *g,
                Row::Shortcut(e) => e.id,
                Row::Fixed(f) => f.id,
                Row::Command(..) => "command",
            })
            .collect()
    }

    /// A command recorded on a German keyboard is named by it once German
    /// loads. Shortcuts, open all the while, shows it on the key that types ß
    /// and can change it. It showed the old name, and refused every change
    /// because "the commands changed". Until then it waits for German under
    /// any name, but not with keys typed now: they are named already, though
    /// they are called what the old ones were. Another command, whose program
    /// is gone, takes no shortcut's keys. Which shortcuts have none isn't worked
    /// out again for each letter that is typed in the search field. A change
    /// that app_server refuses because it has other commands by then says so,
    /// and app_server is told which ones the change was made of, to know.
    /// Where German was loaded since the pane read them, that is no other
    /// command, and the change is saved. So it is where nobody said, once a new
    /// command was saved, what app_server had made of it. Where an earlier
    /// app_server didn't say which keys wait, and this one does since, they go
    /// on waiting but for those the person types again. An earlier app_server
    /// saves whatever it is sent, so it isn't sent a change of other commands.
    #[test]
    fn a_command_named_anew_can_be_changed() {
        use olo_kit::{KeyDownEvent, Keystroke, WindowOptions, lint};
        use olo_protocol::{Event, EventKind, KeyboardLayouts, Reply, Request, SOCKET_ENV};
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::{UnixListener, UnixStream},
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
                mpsc,
            },
        };

        let home = tempfile::tempdir().unwrap();
        let ran = lint::own_program_with("shortcuts::tests::a_command_named_anew_can_be_changed", |command| {
            command.env("HOME", home.path()).env(SOCKET_ENV, home.path().join("app_server.sock"));
        });
        if ran.is_some() {
            return;
        }
        // A stand-in for app_server, with one command.
        let command = |name: &str, keys: &str| CommandShortcut { name: name.into(), command: "gone".into(), keys: vec![keys.into()], ..Default::default() };
        let waiting = |name: &str| CommandShortcut {
            recorded_on: Some(vec![shortcuts::KeysOn { layout: "de".into(), variant: String::new(), keys: "Cmd+Minus".into(), ..Default::default() }]),
            ..command(name, "Cmd+Minus")
        };
        let gone = || CommandShortcut { recorded_on: Some(Vec::new()), ..command("Gone", "Shift+Cmd+7") };
        let commands = Arc::new(Mutex::new(vec![waiting("Speak"), gone()]));
        // What app_server has named the keys that waited.
        let named = [(waiting("").recorded_on.unwrap().remove(0), "Cmd+Key4108".to_owned())];
        // What there is instead by the time a change comes.
        let others: Arc<Mutex<Option<Vec<CommandShortcut>>>> = Default::default();
        // The keys that were typed for the last change.
        let recorded: Arc<Mutex<Vec<String>>> = Default::default();
        // Whether it hangs up once it has saved the next one.
        static HANGS_UP: AtomicBool = AtomicBool::new(false);
        // (/ is on 7 with Shift.)
        fn settings() -> Settings {
            let mut settings = Settings::default();
            settings.keyboard.record("overview", "Cmd+Slash".parse().ok());
            settings
        }
        type Listener = (Vec<EventKind>, UnixStream);
        let told: Arc<Mutex<Vec<Listener>>> = Default::default();
        let (heard, hears) = mpsc::channel();
        let (records, recording) = mpsc::channel();
        let listener = UnixListener::bind(std::env::var_os(SOCKET_ENV).unwrap()).unwrap();
        let (theirs, listeners, file, keys) = (commands.clone(), told.clone(), others.clone(), recorded.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (commands, told, heard, records, file, typed) = (theirs.clone(), listeners.clone(), heard.clone(), records.clone(), file.clone(), keys.clone());
                let named = named.clone();
                std::thread::spawn(move || {
                    let mut answers = stream.try_clone().unwrap();
                    let mut hangs_up = false;
                    for request in BufReader::new(stream).lines().map_while(Result::ok).map(|line| serde_json::from_str::<Request>(&line).unwrap()) {
                        let mut listens = Vec::new();
                        let reply = match request {
                            Request::SubscribeTo { events } => {
                                listens = events;
                                Reply::Ok
                            }
                            Request::GetSettings => Reply::Settings { settings: settings() },
                            Request::RecordShortcut { .. } => {
                                let _ = records.send(());
                                Reply::Ok
                            }
                            Request::KeyboardLayouts => {
                                let _ = heard.send(());
                                Reply::KeyboardLayouts(KeyboardLayouts::default())
                            }
                            Request::Commands if hangs_up => return,
                            Request::Commands => Reply::Commands { commands: commands.lock().unwrap().clone() },
                            Request::SetCommands { commands: mut next, was, recorded } => {
                                *typed.lock().unwrap() = recorded;
                                let mut commands = commands.lock().unwrap();
                                if let Some(others) = file.lock().unwrap().take() {
                                    *commands = others;
                                }
                                let earlier = commands.iter().all(|c| c.recorded_on.is_none());
                                let mut was = was.unwrap();
                                if was != *commands {
                                    shortcuts::name_as(&mut was, &named);
                                    shortcuts::name_as(&mut next, &named);
                                }
                                if earlier || was == *commands {
                                    let had = std::mem::replace(&mut *commands, next);
                                    // (What a command doesn't say is as it was.)
                                    for c in commands.iter_mut().filter(|c| !earlier && c.recorded_on.is_none()) {
                                        let had = had.iter().find(|had| had.name == c.name && had.command == c.command);
                                        let waited = had.iter().flat_map(|had| had.recorded_on.iter().flatten());
                                        c.recorded_on = Some(waited.filter(|r| c.keys.contains(&r.keys)).cloned().collect());
                                    }
                                    hangs_up = HANGS_UP.swap(false, Ordering::SeqCst);
                                    Reply::Ok
                                } else {
                                    Reply::Error { message: "not saved".into() }
                                }
                            }
                            _ => Reply::Error { message: "not here".into() },
                        };
                        let _ = writeln!(answers, "{}", serde_json::to_string(&reply).unwrap());
                        // (Never before that answer.)
                        if !listens.is_empty() {
                            let records_too = listens.contains(&EventKind::ShortcutRecorded);
                            told.lock().unwrap().push((listens, answers.try_clone().unwrap()));
                            if records_too {
                                let _ = records.send(());
                            }
                        }
                    }
                });
            }
        });
        // (The settings are as they were: its program is missing, so it has
        // no keys that programs are told of.)
        let say = |event: Event| {
            let kind = event.kind().unwrap();
            let line = serde_json::to_string(&Reply::Event { event }).unwrap();
            for (_, stream) in told.lock().unwrap().iter_mut().filter(|(kinds, _)| kinds.contains(&kind)) {
                writeln!(stream, "{line}").unwrap();
            }
        };
        let tell = || say(Event::SettingsChanged { settings: settings() });

        keyboard::STAND_IN.store(true, Ordering::Relaxed);
        letters::set_current(letters::Letters::of(olo_kit::keyboard_layout("de", "").unwrap()));
        let (opened, opens) = mpsc::channel();
        let _ended = lint::program_that_ends(move |app| {
            crate::set_for_tests(crate::Prefs { settings: Some(settings()), server: Server::start(olo_kit::proxy()), ..crate::lint::fresh_prefs() });
            let panel = crate::panel::Panel::Keyboard;
            let (width, height) = PanelView::design(panel);
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), width, height), move |cx| PanelView::new(panel, settings(), cx));
            window.messenger().send(crate::PanelMsg::Show { tab: Some("Shortcuts".into()), group: None, name: None });
            let messenger = window.messenger();
            olo_kit::message_handler(app, move |_, _| {
                messenger.send(crate::PanelMsg::Redraw);
            });
            opened.send(window).unwrap();
        });
        let window = opens.recv_timeout(lint::HANG_GUARD).unwrap();
        // Until the pane has asked since each of app_server's `changes`.
        let asked = |changes: u64| {
            lint::until_drawn(&window, "the commands", move |v, _| {
                let commands = &keyboard::state_of(v).unwrap().shortcuts.commands;
                commands.loaded && !commands.busy && commands.seen == changes
            });
        };
        let shows = |text: &'static str| lint::drawn(&window, move |cx| cx.agent_nodes().iter().any(|n| [&n.name, &n.value].into_iter().flatten().any(|t| t.contains(text))));
        // Whether the field with the keyboard has `text`.
        fn typing(cx: &olo_kit::WindowCx, text: &str) -> bool {
            cx.agent_nodes().iter().any(|n| n.focused && n.value.as_ref().is_some_and(|value| value.as_ref() == text))
        }
        hears.recv_timeout(lint::HANG_GUARD).unwrap();
        recording.recv_timeout(lint::HANG_GUARD).expect("Preferences listens for keys that are recorded");
        tell();
        hears.recv_timeout(lint::HANG_GUARD).unwrap();
        asked(2);
        assert!(shows("Speak") && !shows("⌘ß"), "with its old name");
        let (tx, rx) = mpsc::channel();
        window.update(move |v, _| {
            let st = &keyboard::state_of(v).unwrap().shortcuts;
            tx.send(idle(Whose::Entry("overview"), &"Cmd+Slash".parse().unwrap(), &st.shadowed, &st.commands.rows)).unwrap();
        });
        assert_eq!(rx.recv_timeout(lint::HANG_GUARD).unwrap(), None, "why Overview is dim");
        // (Worked out again, it is somewhere else: the one before goes last.)
        let worked_out = |text: &'static str| {
            window.update(move |v, cx| keyboard::state_of(v).unwrap().shortcuts.search.update(cx, |search, cx| search.choose(text, cx)));
            lint::until_drawn(&window, "what is searched for", move |v, _| keyboard::state_of(v).unwrap().shortcuts.shown_for.as_ref().is_some_and(|(shown, ..)| shown == text));
            let (tx, rx) = mpsc::channel();
            window.update(move |v, _| tx.send(Rc::as_ptr(&keyboard::state_of(v).unwrap().shortcuts.shadowed) as usize).unwrap());
            rx.recv_timeout(lint::HANG_GUARD).unwrap()
        };
        let before = worked_out("");
        assert_eq!(worked_out("over"), before, "every shortcut was weighed again");
        assert_eq!(worked_out(""), before);

        let press = |key: &'static str, key_char: Option<&'static str>| {
            let (tx, rx) = mpsc::channel();
            window.update(move |_, cx| {
                let keystroke = Keystroke { key: key.to_lowercase(), key_char: key_char.map(Into::into), ..Default::default() };
                tx.send(cx.headless_key_event(KeyDownEvent { keystroke, is_held: false })).unwrap();
            });
            rx.recv_timeout(lint::HANG_GUARD).unwrap().recv_timeout(lint::HANG_GUARD).unwrap();
        };
        // `then`: what the field has by then.
        let types_in = |key: &'static str, then: &'static str| {
            press(key, Some(key));
            lint::until_drawn(&window, "what was typed", move |_, cx| typing(cx, then));
        };
        let types = |key: &'static str| types_in(key, key);
        // The first one's name, `was`, is typed over.
        let name = |was: &'static str, key: &'static str| {
            window.update(|v, cx| keyboard::state_of(v).unwrap().shortcuts.commands.open(Some(0), cx));
            assert!(lint::drawn(&window, move |cx| typing(cx, was)), "its name to type over");
            types(key);
        };
        let saved = || {
            crate::lint::click(&window, "Button", "Save");
            lint::until_drawn(&window, "the answer", |v, _| {
                let commands = &keyboard::state_of(v).unwrap().shortcuts.commands;
                commands.editor.is_none() || commands.error.is_some()
            });
            assert!(shows("Return edits the selected shortcut."), "the list again");
            commands.lock().unwrap().clone()
        };
        name("Speak", "M");
        assert_eq!(saved(), [waiting("M"), gone()], "with another name");
        assert_eq!(*recorded.lock().unwrap(), [""; 0], "no keys were typed");
        let types_keys = |keys: &str| {
            crate::lint::click(&window, "Button", "Record");
            recording.recv_timeout(lint::HANG_GUARD).unwrap();
            say(Event::ShortcutRecorded { keys: Some(keys.into()) });
            lint::until_drawn(&window, "the keys", |v, _| !keyboard::state_of(v).unwrap().shortcuts.commands.recording());
        };
        // ⌫ takes its keys away, and then they are typed.
        name("M", "N");
        types_keys("");
        types_keys("Cmd+Minus");
        assert_eq!(saved(), [CommandShortcut { recorded_on: Some(Vec::new()), ..command("N", "Cmd+Minus") }, gone()], "recorded again");

        let by_now = |name: &str, keys: &str| CommandShortcut { recorded_on: Some(Vec::new()), ..command(name, keys) };
        *commands.lock().unwrap() = vec![by_now("Speak", "Cmd+Key4108")];
        tell();
        asked(3);
        assert!(shows("⌘ß"), "named anew");
        name("Speak", "N");
        types_keys("Cmd+Key4108");
        assert_eq!(saved(), [by_now("N", "Cmd+Key4108")]);
        assert_eq!(*recorded.lock().unwrap(), ["Cmd+Key4108"], "typed again, and called the same");
        // Nobody has said yet that it is.
        *commands.lock().unwrap() = vec![waiting("N")];
        tell();
        asked(4);
        *commands.lock().unwrap() = vec![by_now("N", "Cmd+Key4108")];
        name("N", "O");
        assert_eq!(saved(), [by_now("O", "Cmd+Key4108")], "named anew while it was changed");
        // A new one is saved, and app_server is gone before it says how.
        HANGS_UP.store(true, Ordering::SeqCst);
        window.update(|v, cx| keyboard::state_of(v).unwrap().shortcuts.commands.open(None, cx));
        assert!(shows("Program:"));
        types("Q");
        press("tab", None);
        types("x");
        types_keys("Cmd+F7");
        let new = CommandShortcut { command: "x".into(), ..by_now("Q", "Cmd+F7") };
        assert_eq!(saved(), [by_now("O", "Cmd+Key4108"), new.clone()]);
        assert!(!HANGS_UP.load(Ordering::SeqCst) && shows("Q"));
        name("O", "R");
        assert_eq!(saved(), [by_now("R", "Cmd+Key4108"), new], "after an answer that was lost");
        // app_server was an earlier one when they were read, and has been
        // upgraded since. The command gets another name and program, or the
        // same keys typed again.
        let kept = CommandShortcut { others: [("category".to_owned(), "book".into())].into(), ..waiting("N") };
        for (changes, typed) in [(5, false), (6, true)] {
            *commands.lock().unwrap() = vec![command("N", "Cmd+Minus")];
            tell();
            asked(changes);
            *commands.lock().unwrap() = vec![kept.clone()];
            if typed {
                window.update(|v, cx| keyboard::state_of(v).unwrap().shortcuts.commands.open(Some(0), cx));
                assert!(shows("Program:"));
                types_keys("Cmd+Minus");
                assert_eq!(saved(), [CommandShortcut { recorded_on: Some(Vec::new()), ..kept.clone() }], "typed again after the upgrade");
            } else {
                name("N", "S");
                press("tab", None);
                types_in("x", "gonex");
                assert_eq!(saved(), [CommandShortcut { name: "S".into(), command: "gonex".into(), ..kept.clone() }], "called something else after the upgrade");
            }
        }
        *commands.lock().unwrap() = vec![by_now("R", "Cmd+Key4108")];
        tell();
        asked(7);

        let refused = || {
            crate::lint::click(&window, "Button", "Save");
            lint::until_drawn(&window, "the refusal", |v, _| {
                let commands = &keyboard::state_of(v).unwrap().shortcuts.commands;
                !commands.busy && commands.error.is_some()
            });
            assert!(shows("The commands changed. Cancel and open the shortcut again."));
        };
        *others.lock().unwrap() = Some(vec![by_now("Restored", "Cmd+F9")]);
        name("R", "P");
        refused();
        let theirs = vec![command("Restored", "Cmd+F9")];
        *commands.lock().unwrap() = theirs.clone();
        refused();
        assert_eq!(*commands.lock().unwrap(), theirs, "an earlier app_server saved it over them");
    }

    /// The keys that get the person out of trouble can't be given to
    /// another shortcut here, or taken from the one that has them. The line
    /// under the list says why nothing changed, until another shortcut is
    /// selected.
    #[test]
    fn keys_that_are_kept_are_refused_with_the_reason() {
        use olo_kit::{KeyDownEvent, Keystroke, WindowOptions, lint};
        use std::sync::mpsc;

        if lint::own_program("shortcuts::tests::keys_that_are_kept_are_refused_with_the_reason").is_some() {
            return;
        }
        let (tx, sent) = mpsc::channel();
        let server = Server::told_to(tx);
        let (opened, opens) = mpsc::channel();
        let theirs = server.clone();
        let _ended = lint::program_that_ends(move |_| {
            crate::set_for_tests(crate::Prefs { server: theirs, ..crate::lint::fresh_prefs() });
            let panel = crate::panel::Panel::Keyboard;
            let (width, height) = PanelView::design(panel);
            let window = olo_kit::open_window(WindowOptions::new(panel.window_title(), width, height), move |cx| PanelView::new(panel, Settings::default(), cx));
            window.messenger().send(crate::PanelMsg::Show { tab: Some("Shortcuts".into()), group: None, name: None });
            opened.send(window).unwrap();
        });
        let window = opens.recv_timeout(lint::HANG_GUARD).unwrap();
        let state = |ready: fn(&State) -> bool| lint::until_drawn(&window, "the shortcuts", move |v, _| keyboard::state_of(v).is_some_and(|k| ready(&k.shortcuts)));
        let shows = |text: &'static str| lint::drawn(&window, move |cx| cx.agent_nodes().iter().any(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == text)));
        // The one shortcut called this, opened as Return opens it.
        let open = |title: &'static str| {
            window.update(move |v, cx| keyboard::state_of(v).unwrap().shortcuts.search.update(cx, |search, cx| search.choose(title, cx)));
            lint::until_drawn(&window, "the shortcut", move |v, _| keyboard::state_of(v).unwrap().shortcuts.shown_for.as_ref().is_some_and(|(text, ..)| text == title));
            crate::lint::click(&window, "Row", title);
            let (tx, rx) = mpsc::channel();
            window.update(move |_, cx| tx.send(cx.headless_key_event(KeyDownEvent { keystroke: Keystroke { key: "enter".into(), ..Default::default() }, is_held: false })).unwrap());
            rx.recv_timeout(lint::HANG_GUARD).unwrap().recv_timeout(lint::HANG_GUARD).unwrap();
        };
        let record = |title: &'static str, keys: &str| {
            open(title);
            state(|st| st.recording.is_some());
            server.records(Some(keys));
            window.messenger().send(crate::PanelMsg::Redraw);
            state(|st| st.recording.is_none());
        };
        state(|st| st.shown_for.is_some());
        let deskbar = "Hide or show Deskbar";
        for (keys, why) in [
            ("Ctrl+Alt+F5", "⌃⌥ F5 is kept for switching to a text console. Choose other keys."),
            ("Ctrl+Alt+Cmd+Escape", "⌃⌥⌘ Esc is kept for “Release keyboard capture”. Choose other keys."),
            ("Ctrl+Shift+Cmd+Delete", "⌃⇧⌘⌦ is kept for Olo Rescue. Choose other keys."),
            ("Shift+Q", "Keys that type are kept for typing. Add ⌃, ⌥ or ⌘."),
        ] {
            record(deskbar, keys);
            assert!(shows(why), "{keys}");
        }
        // A German keyboard's ß, which goes by its place, types too.
        olo_protocol::letters::set_current(olo_protocol::letters::Letters::of(olo_kit::keyboard_layout("de", "").expect("this computer has no layout de")));
        record("Release keyboard capture", "Key4108");
        assert!(shows("Keys that type are kept for typing. Add ⌃, ⌥ or ⌘."));
        olo_protocol::letters::set_current(Default::default());
        record("Release keyboard capture", "");
        assert!(shows("“Release keyboard capture” always needs keys. It still has ⌃⌥⌘ Esc."));
        assert!(sent.try_recv().is_err(), "a refusal changed the settings");
        // Olo Rescue's say so too, and wait for no keys.
        open("Olo Rescue");
        assert!(shows(FIXED_KEYS) && shows("Olo Rescue, can’t be changed  ⌃⇧⌘⌫"));
        state(|st| st.recording.is_none() && st.note.is_some());
        // Release is changed as any other is, by one chord.
        record("Release keyboard capture", "Ctrl+Cmd+D");
        assert!(shows("⌃⌘D was taken from “Hide or show Deskbar”."));
        let profile = sent.recv_timeout(lint::HANG_GUARD).unwrap().unwrap().keyboard.profile;
        assert_eq!((profile.shortcuts[RELEASE].as_slice(), profile.shortcuts["toggle-deskbar"].len()), (&["Ctrl+Cmd+D".to_owned()][..], 0));
        let second = lint::drawn(&window, |cx| cx.agent_nodes().into_iter().find(|n| n.name.as_ref().is_some_and(|name| name.as_ref() == "Add a Second Key")).unwrap().enabled);
        assert!(!second, "its keys would do nothing");
    }

    #[test]
    fn search_narrows_the_list() {
        let rows = rows();
        let mut s = Settings::default();
        // A shortcut by its title: its group's heading, then only it.
        assert_eq!(names(&rows, &found(&rows, "left half", &s)), [shortcuts::HALVES, "tile-left"]);
        assert_eq!(names(&rows, &found(&rows, r#""left half""#, &s)), [shortcuts::HALVES, "tile-left"]);
        for text in ["-left", "halves -left"] {
            let hits = names(&rows, &found(&rows, text, &s));
            assert!(hits.contains(&"tile-right") && !hits.contains(&"tile-left"), "{text}");
        }
        // A group by its name: all of it, heading first.
        let rearrange: Vec<&str> = std::iter::once(shortcuts::REARRANGE).chain(SHORTCUTS.iter().filter(|i| i.group == shortcuts::REARRANGE).map(|i| i.id)).collect();
        assert_eq!(names(&rows, &found(&rows, "rearranging", &s)), rearrange);
        // By its keys as the profile has them, not as they came.
        let keys: Keys = "Ctrl+Alt+Shift+Cmd+Q".parse().unwrap();
        let label = Keys::labels(std::slice::from_ref(&keys), s.keyboard.profile.platform);
        assert!(found(&rows, &label, &s).is_empty());
        shortcuts::assign(&mut s.keyboard.profile, "tile-left", Some(keys));
        assert_eq!(names(&rows, &found(&rows, &label, &s)), [shortcuts::HALVES, "tile-left"]);
        // Nothing, and everything.
        assert!(found(&rows, "zzzz", &s).is_empty());
        assert_eq!(found(&rows, "  ", &s).len(), rows.len());
    }
}
