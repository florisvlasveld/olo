//! Commands in Keyboard > Shortcuts. Only the editor needs the program
//! and its arguments. The list and shortcut help show names and keys.
use std::time::Duration;

use olo_kit::{
    Child, Cx, ParentElement as _, Styled as _, div, metrics as m, px,
    widgets::{Button, StringView, TextControl, TextField},
    words::tr,
};
use olo_protocol::{Chord, Client, ClientError, KeyboardProfile, Keys, Reply, Request, shortcuts::{self, CommandShortcut}};

use crate::{PanelMsg, PanelView, form::{self, Ui}, keyboard, server::Server};

#[derive(Default)]
pub(super) struct Commands {
    pub rows: Vec<CommandShortcut>,
    pub loaded: bool,
    /// Which of app_server's changes `rows` has (`keyboard::Told`).
    pub seen: u64,
    pub busy: bool,
    /// The answer to come is to a change of the editor's.
    pub saving: bool,
    pub error: Option<String>,
    pub editor: Option<Editor>,
}

pub(super) struct Editor {
    index: Option<usize>,
    name: Child<TextField>,
    program: Child<TextField>,
    /// The keys as they are to be saved.
    keys: Vec<String>,
    /// Those of the command's own that are gone or were typed again. Typed
    /// now, they wait for no layout, though they may be called the same.
    replaced: Vec<String>,
    /// The first of `keys` was typed here.
    typed: bool,
    recording: Option<Part>,
}

impl Editor {
    /// Other keys were typed in place of its first ones, or those taken
    /// away.
    fn record(&mut self, typed: Option<Keys>) {
        if !self.keys.is_empty() {
            let had = self.keys.remove(0);
            if !self.typed {
                self.replaced.push(had);
            }
        }
        self.typed = typed.is_some();
        if let Some(typed) = typed {
            self.keys.insert(0, typed.to_string());
        }
    }
}

/// What the editor does to the list.
enum Change {
    /// Another command, or for one in the list (by its place) another name,
    /// program and keys. `replaced` and `typed` are the editor's.
    Save {
        index: Option<usize>,
        name: String,
        command: String,
        keys: Vec<String>,
        replaced: Vec<String>,
        typed: bool,
    },
    Remove(usize),
}

impl Change {
    /// The keys that were typed for it. They may be called what they were
    /// before, so app_server has to be told.
    fn recorded(&self) -> Vec<String> {
        match self {
            Change::Save { keys, typed: true, .. } => keys.iter().take(1).cloned().collect(),
            _ => Vec::new(),
        }
    }

    /// Made to `rows`. The command keeps everything else that is known of it,
    /// also which of its keys wait for a layout, but for the replaced ones.
    fn make(self, rows: &mut Vec<CommandShortcut>) {
        match self {
            Change::Remove(index) => drop(rows.remove(index)),
            Change::Save { index, name, command, keys, replaced, .. } => {
                let index = index.unwrap_or_else(|| {
                    rows.push(CommandShortcut::default());
                    rows.len() - 1
                });
                let row = &mut rows[index];
                (row.name, row.command, row.keys) = (name, command, keys);
                if let Some(waiting) = &mut row.recorded_on {
                    waiting.retain(|r| !replaced.contains(&r.keys));
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Part {
    First,
    Second(Chord),
}

fn state(view: &mut PanelView) -> &mut Commands {
    &mut keyboard::state_of(view).expect("keyboard panel").shortcuts.commands
}

impl Commands {
    pub fn stop_recording(&mut self) {
        if let Some(edit) = &mut self.editor {
            edit.recording = None;
        }
    }

    pub fn recording(&self) -> bool {
        self.editor.as_ref().is_some_and(|e| e.recording.is_some())
    }

    pub fn open(&mut self, index: Option<usize>, cx: &mut Cx<PanelView>) {
        let row = index.and_then(|i| self.rows.get(i)).cloned().unwrap_or_default();
        let name = form::text_field(cx, |f| f.name("Name:").with_text(row.name.clone()));
        let program = form::text_field(cx, |f| f.name("Program:").with_text(row.command.clone()));
        name.update(cx, |f, cx| {
            f.select_all_text(cx);
            cx.focus();
        });
        self.editor = Some(Editor { index, name, program, keys: row.keys, replaced: Vec::new(), typed: false, recording: None });
        self.error = None;
        cx.notify();
    }

    /// Use a dedicated connection. A server from before Commands can
    /// drop the request without disturbing the panel's settings writer.
    pub fn ask(&mut self, cx: &mut Cx<PanelView>) {
        self.request(cx, None);
    }

    fn request(&mut self, cx: &mut Cx<PanelView>, change: Option<Change>) {
        if self.busy {
            return;
        }
        let old = self.rows.clone();
        let pane = cx.messenger();
        self.error = None;
        self.busy = true;
        self.saving = change.is_some();
        let started = std::thread::Builder::new().name("preferences-commands".into()).spawn(move || {
            let result = exchange(old, change);
            pane.send(PanelMsg::Commands(result));
        });
        if started.is_err() {
            self.busy = false;
            self.loaded = true;
            self.error = Some(tr(UNAVAILABLE).into());
        }
    }
}

const UNAVAILABLE: &str = "Olo couldn’t read command shortcuts. Check that the desktop is up to date.";
const FAILED: &str = "Olo couldn’t save the change. Check the program and its arguments.";

/// The commands app_server has, once a `change` was made to the `old` ones.
fn exchange(mut old: Vec<CommandShortcut>, change: Option<Change>) -> Result<Vec<CommandShortcut>, String> {
    let unavailable = || tr(UNAVAILABLE).to_owned();
    let mut client = Client::connect().map_err(|_| unavailable())?.answers_within(Duration::from_secs(10));
    let Ok(Reply::Commands { commands }) = client.request(&Request::Commands) else { return Err(unavailable()) };
    let Some(change) = change else { return Ok(commands) };
    let changed = || tr("The commands changed. Cancel and open the shortcut again.").to_owned();
    // A command in `old` may not say which of its keys wait: it was new when
    // the list was sent, and the answer after that was lost, or app_server was
    // an earlier one when the list was read. It takes what app_server has for
    // it by now, and that is what the change is made to.
    for (had, now) in old.iter_mut().zip(&commands) {
        if had.recorded_on.is_none() && now.recorded_on.is_some() && had.is(now) {
            had.clone_from(now);
        }
    }
    // app_server compares them with the ones the change was made of, and knows
    // which of them their layout has named since. One from before `was` doesn't,
    // and its commands don't say which layout they were recorded on either.
    if old != commands && commands.iter().all(|c| c.recorded_on.is_none()) {
        return Err(changed());
    }
    // A lost reply could mean the server already saved the command.
    // Do not repeat the write or display an error containing arguments.
    let (mut rows, recorded) = (old.clone(), change.recorded());
    change.make(&mut rows);
    let request = Request::SetCommands { commands: rows, was: Some(old.clone()), recorded };
    match client.request(&request) {
        // (As app_server has them: it may have named their keys anew since.)
        Ok(Reply::Ok) => match (client.request(&Request::Commands), request) {
            (Ok(Reply::Commands { commands }), _) | (_, Request::SetCommands { commands, .. }) => Ok(commands),
            _ => unreachable!(),
        },
        Err(ClientError::Server(s)) if s.ends_with("its program isn't installed or can't be run.") => Err(tr("Olo can’t run this program. Check the name and permissions.").into()),
        // (Another client changed them since they were asked for, or there
        // are others in their file. Nothing was saved.)
        Err(ClientError::Server(_)) if matches!(client.request(&Request::Commands), Ok(Reply::Commands { commands }) if old != commands) => Err(changed()),
        _ => Err(tr(FAILED).into()),
    }
}

enum Conflict {
    Reserved,
    Command(String),
    Other(String),
}

fn conflict(rows: &[CommandShortcut], editing: Option<usize>, keys: &[String], profile: &KeyboardProfile) -> Option<Conflict> {
    let mut taken = None;
    for text in keys {
        let Ok(key) = text.parse::<Keys>() else { return Some(Conflict::Reserved) };
        if shortcuts::refuse_command_keys(&key, profile).is_some() {
            return Some(Conflict::Reserved);
        }
        for (i, other) in rows.iter().enumerate() {
            if Some(i) != editing && other.keys.iter().filter_map(|k| k.parse::<Keys>().ok()).any(|k| k.clashes(&key)) {
                return Some(Conflict::Command(other.name.clone()));
            }
        }
        if let Some(entry) = shortcuts::entries().find(|e| e.keys(profile).iter().any(|k| k.clashes(&key))) {
            taken = Some(Conflict::Other(tr(entry.title).to_owned()));
        }
    }
    taken
}

pub(super) fn editor(ui: &mut Ui, server: &Server, st: &mut Commands) {
    let Some(edit) = &mut st.editor else { return };
    if let Some(part) = edit.recording
        && let Some(recorded) = server.take_recorded()
    {
        edit.recording = None;
        if let Some(text) = recorded {
            let keys = text.parse::<Chord>().ok().map(|key| match part {
                Part::First => Keys::from(key),
                Part::Second(first) => Keys { first, then: Some(key) },
            });
            if keys.is_some() || matches!(part, Part::First) {
                edit.record(keys);
            }
        }
    }
    let editing = edit.index;
    let profile = &ui.s.keyboard.profile;
    let issue = match conflict(&st.rows, editing, &edit.keys, profile) {
        // Saving a new name or program keeps the existing keys.
        Some(Conflict::Other(_)) if editing.is_some_and(|i| st.rows[i].keys == edit.keys) => None,
        other => other,
    };
    let keys: Vec<Keys> = edit.keys.iter().filter_map(|k| k.parse().ok()).collect();
    let second = keys.first().and_then(Keys::single);
    let waiting = edit.recording.is_some();
    let busy = st.busy || waiting;
    let name = edit.name.read(ui.cx).text().trim().to_owned();
    let command = edit.program.read(ui.cx).text().trim().to_owned();
    let ok = !busy && !name.is_empty() && !command.is_empty() && !keys.is_empty() && !matches!(issue, Some(Conflict::Reserved | Conflict::Command(_)));
    let recorded = if waiting {
        tr("Type the keys…").to_owned()
    } else if keys.is_empty() {
        tr("None").to_owned()
    } else {
        Keys::labels_in(&keys, profile)
    };
    let divider = form::divider_for(&["Name:", "Program:", "Keys:"]);
    ui.bbox_with_reset("Commands", false, |ui| {
        for (field, label) in [(&edit.name, "Name:"), (&edit.program, "Program:")] {
            field.update(ui.cx, |field, cx| field.set_enabled(!busy, cx));
            ui.add(TextControl::new(ui.cx, field).label(label).divider(divider));
        }
        ui.note("Enter a program and its arguments. Put quotes around names with spaces.");
        let capture = |part| {
            let server = server.clone();
            ui.on_click_view(move |view, cx| {
                let st = state(view);
                st.error = None;
                if let Some(edit) = &mut st.editor {
                    edit.recording = Some(part);
                    server.take_recorded();
                    server.record_shortcut(true);
                }
                cx.notify();
            })
        };
        let first_click = capture(Part::First);
        let next_click = capture(second.map_or(Part::First, Part::Second));
        ui.row_gap(m::TEXT_INSET, |ui| {
            ui.add(div().w(px(divider)).child(StringView::new("Keys:")));
            ui.add(StringView::new(recorded));
        });
        ui.row(|ui| {
            ui.add(Button::new("Record").enabled(!busy).on_click(first_click));
            ui.add(Button::new("Add a Second Key").enabled(!busy && second.is_some()).on_click(next_click));
        });
        if waiting {
            ui.note("Type the keys. Esc cancels; ⌫ removes them.");
        } else if let Some(problem) = &st.error {
            ui.problem_note(problem.clone());
        } else {
            match &issue {
                Some(Conflict::Reserved) => ui.problem_note("Olo keeps these keys for typing or desktop shortcuts. Choose other keys."),
                Some(Conflict::Command(other)) => ui.problem_note(olo_kit::tr!("“{}” already uses these keys. Choose other keys.", other)),
                Some(Conflict::Other(other)) => ui.note(olo_kit::tr!("These keys will run this command instead of “{}”.", other)),
                None => ui.note("Command shortcuts work in every keyboard profile."),
            }
        }
    });
    let save = ui.on_click_view(move |view, cx| {
        let st = state(view);
        let Some(edit) = &st.editor else { return };
        let change = Change::Save { index: editing, name: name.clone(), command: command.clone(), keys: edit.keys.clone(), replaced: edit.replaced.clone(), typed: edit.typed };
        st.request(cx, Some(change));
        cx.notify();
    });
    let server = server.clone();
    let cancel = ui.on_click_view(move |view, cx| {
        let st = state(view);
        if st.recording() { server.record_shortcut(false); }
        st.editor = None;
        st.ask(cx);
        cx.notify();
    });
    let remove = ui.on_click_view(move |view, cx| {
        let st = state(view);
        if let Some(i) = editing {
            st.request(cx, Some(Change::Remove(i)));
        }
        cx.notify();
    });
    let label = if matches!(issue, Some(Conflict::Other(_))) { "Replace Shortcut" } else { "Save" };
    ui.add(div().flex().flex_row().gap(px(m::SPACING))
        .children(editing.map(|_| Button::new("Remove").enabled(!busy).on_click(remove)))
        .child(div().flex_1())
        .child(Button::new("Cancel").enabled(!st.busy).on_click(cancel))
        .child(Button::new(label).default(true).enabled(ok).on_click(save)));
}
