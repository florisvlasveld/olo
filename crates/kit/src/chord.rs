//! A window arms a group only on a first press the desktop delivered.
//! An older server that takes a group keeps both presses.

use std::time::Instant;

use olo_kit_base::keys::{self, Choice, Groups, Shortcut};
use olo_protocol::{
    ChordInfo, ChordOption, app_keys,
    shortcuts::{CHORD_SHOW_AFTER, CHORD_WAIT},
};
use smallvec::SmallVec;

use crate::{
    Element, Frame, KeyDownEvent, LocalWindow, SharedString, WindowCx,
    app::FrameMessage,
    app_kit::TimerId,
    chord_panel::Panel,
    menu::{self, Menu, MenuItem},
    metrics as m,
};

pub(crate) fn local() -> bool {
    app_keys::LOCAL_CHORDS.contains(&keys::app_id())
}

struct Item {
    choice: Choice,
    command: SharedString,
    title: SharedString,
    enabled: bool,
}

struct Pending {
    items: Vec<Item>,
    generation: u64,
    started: Instant,
    hint: Option<TimerId>,
    timeout: TimerId,
    layer: Option<LocalWindow<Panel>>,
    inline: Option<Panel>,
}

#[derive(Default)]
struct State {
    groups: Groups,
    pending: Option<Pending>,
    context: Option<u64>,
    remote: bool,
    top: f32,
}

pub(crate) fn context(cx: &mut WindowCx, destination: Option<u64>, top: f32) {
    let state = cx.window_state::<State>();
    state.top = top;
    state.remote = destination.is_none();
    if state.context != destination {
        state.context = destination;
        cancel(cx);
    }
}

pub(crate) fn waiting(cx: &mut WindowCx) -> bool {
    cx.window_state::<State>().pending.is_some()
}

pub(crate) fn inline(cx: &mut WindowCx) -> Option<Element> {
    let room = cx.viewport_size();
    let state = cx.window_state::<State>();
    let panel = state.pending.as_ref()?.inline.as_ref()?;
    let top = if state.top > 0.0 { state.top } else { m::MENU_BAR_HEIGHT + m::TOOLBAR_HEIGHT + m::SPACING };
    panel.inline(room, top)
}

fn finish(cx: &mut WindowCx) -> Option<Pending> {
    let mut pending = cx.window_state::<State>().pending.take()?;
    cx.on_key_cancel(None);
    cx.cancel(pending.timeout);
    if let Some(hint) = pending.hint {
        cx.cancel(hint);
    }
    if let Some(layer) = pending.layer.take() {
        layer.close(cx);
    }
    if pending.inline.is_some() {
        cx.send_root::<Frame>(FrameMessage::BarChanged);
    }
    Some(pending)
}

pub(crate) fn cancel(cx: &mut WindowCx) {
    finish(cx);
}

fn show(cx: &mut WindowCx) {
    let Some(pending) = cx.window_state::<State>().pending.as_mut() else { return };
    pending.hint = None;
    if pending.generation != keys::generation() || pending.started.elapsed() >= CHORD_WAIT {
        cancel(cx);
        return;
    }
    let profile = keys::profile();
    let first = pending.items[0].choice.first;
    let panel = Panel::new(ChordInfo {
        first: Some(first.to_string()),
        label: first.label_in(&profile),
        name: None,
        waiting: true,
        options: pending
            .items
            .iter()
            .map(|item| ChordOption {
                keys: item.choice.then.to_string(),
                label: item.choice.then.label_in(&profile),
                id: item.choice.entry.id.to_owned(),
                title: item.title.to_string(),
                current: false,
                checked: false,
            })
            .collect(),
    })
    .disabled(pending.items.iter().map(|item| !item.enabled));
    if crate::theme::is_standalone() {
        pending.inline = Some(panel);
        cx.send_root::<Frame>(FrameMessage::BarChanged);
    } else {
        let output = cx.display_bounds().and_then(|here| crate::displays().into_iter().zip(crate::display_names()).find(|(b, _)| *b == here)?.1);
        let layer = crate::open_window_here(cx, panel.options(output), move |_| panel);
        if let Some(pending) = &mut cx.window_state::<State>().pending {
            pending.layer = layer;
        }
    }
}

fn action(menus: &[Menu], choice: Choice) -> Option<Item> {
    fn search(menu: &Menu, choice: Choice, parent_enabled: bool, found: &mut Option<Item>) -> bool {
        let command = choice.entry.command;
        let enabled = parent_enabled && !menu.disabled;
        for item in &menu.items {
            let candidate = match item {
                MenuItem::Action(a) if !a.informational && crate::app_menu::keyed_as(a.keyed_as.unwrap_or(&a.command)) == command => {
                    Some(Item { choice, command: a.command.clone(), title: a.label.clone(), enabled: enabled && a.enabled })
                }
                MenuItem::Submenu(m) => m.opening(command).map(|(label, opens)| Item { choice, command: command.into(), title: label.clone(), enabled: enabled && opens }),
                _ => None,
            };
            if let Some(item) = candidate {
                if item.enabled {
                    *found = Some(item);
                    return true;
                }
                if found.is_none() {
                    *found = Some(item);
                }
            }
            if let MenuItem::Submenu(m) = item
                && search(m, choice, enabled, found)
            {
                return true;
            }
        }
        false
    }

    let mut found = None;
    for menu in menus {
        if search(menu, choice, true, &mut found) {
            break;
        }
    }
    found
}

pub(crate) fn press(event: &KeyDownEvent, cx: &mut WindowCx) -> bool {
    let k = &event.keystroke;
    let m = &k.modifiers;
    // What the key is called on the layout, or its place where it types
    // nothing or the layout is no Latin one.
    let keys: SmallVec<[Shortcut; 3]> = match cx.physical_keycode().filter(|_| k.names.is_none()) {
        Some(code) => {
            let shift = m.shift || crate::keys::unshifted(&k.key).1;
            SmallVec::from_slice(&[Shortcut { key: code, command: m.control, shift, alt: m.alt }])
        }
        None => crate::keys::presses(k).iter().map(|p| p.shortcut).collect(),
    };
    if let Some(pending) = finish(cx) {
        if pending.started.elapsed() >= CHORD_WAIT {
            return false;
        }
        cx.capture_press(event);
        // A disabled or missing command still owns the second press.
        if k.key != "escape"
            && !m.platform
            && pending.generation == keys::generation()
            && let Some(item) = keys.iter().find_map(|key| pending.items.iter().find(|i| i.choice.alone == *key || i.choice.held == *key))
            && item.enabled
            && let Some((menus, _, choose)) = menu::chord_bar(cx)
            && action(menus, item.choice).is_some_and(|a| a.enabled && a.command == item.command)
        {
            let choose = choose.clone();
            choose(&item.command, cx);
        }
        return true;
    }
    if event.is_held || m.platform || cx.window_state::<State>().remote {
        return false;
    }
    let Some((_, raw, _)) = menu::chord_bar(cx) else { return false };
    if raw && keys::command_key() && m.control && !crate::right_control_held() {
        return false;
    }
    let groups = &mut cx.window_state::<State>().groups;
    let Some(choices) = keys.iter().map(|key| groups.choices(*key, raw).to_vec()).find(|c| !c.is_empty()) else { return false };
    let Some((menus, _, _)) = menu::chord_bar(cx) else { return false };
    let items = choices.into_iter().filter_map(|choice| action(menus, choice)).collect::<Vec<_>>();
    if items.is_empty() {
        return false;
    }
    cx.capture_press(event);
    let window = cx.window_id();
    let hint = cx.looper().after(CHORD_SHOW_AFTER, move |l| {
        crate::with_window_on(l, window, show);
    });
    let timeout = cx.looper().after(CHORD_WAIT, move |l| {
        crate::with_window_on(l, window, cancel);
    });
    cx.window_state::<State>().pending = Some(Pending { items, generation: keys::generation(), started: Instant::now(), hint: Some(hint), timeout, layer: None, inline: None });
    cx.on_key_cancel(Some(cancel));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chord_respects_disabled_ancestors_and_finds_enabled_duplicates() {
        let choice = |id| Choice {
            entry: app_keys::APP_KEYS.iter().find(|entry| entry.id == id).unwrap(),
            first: "Cmd+D".parse().unwrap(),
            then: "L".parse().unwrap(),
            alone: Shortcut { command: false, ..Shortcut::command(crate::keys::evdev("l")) },
            held: Shortcut::command(crate::keys::evdev("l")),
        };
        let lock = choice("armada.lock");
        let settings = choice("app.settings");
        let nested = Menu::new("Terminal").open_with("Options", "app-settings").item("Lock Hidden Terminal", "hidden-lock").keyed_as("terminal.lock");
        let hidden = Menu::new("View").submenu(Menu::new("Hidden Group").submenu(nested)).enabled(false);
        let available = Menu::new("Edit").item("Lock Visible Terminal", "visible-lock").keyed_as("terminal.lock");
        let later_opener = hidden.clone().submenu(Menu::new("Visible Options").open_with("Visible Options", "app-settings").item("View Settings", "view-settings"));
        let resolve = |menus: &[Menu], choice| {
            let item = action(menus, choice).unwrap();
            (item.command.to_string(), item.title.to_string(), item.enabled)
        };

        assert_eq!(
            [resolve(std::slice::from_ref(&hidden), lock), resolve(std::slice::from_ref(&hidden), settings), resolve(&[hidden, available], lock), resolve(&[later_opener], settings)],
            [
                ("hidden-lock".into(), "Lock Hidden Terminal".into(), false),
                ("app-settings".into(), "Options".into(), false),
                ("visible-lock".into(), "Lock Visible Terminal".into(), true),
                ("app-settings".into(), "Visible Options".into(), true),
            ]
        );
    }
}
