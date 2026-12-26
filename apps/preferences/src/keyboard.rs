//! Keyboard: layout, the keyboard profile (Mac, Windows or BeOS keys:
//! the command key, Caps Lock as Ctrl, a tap of the Super key for the
//! palette, and every shortcut, in the Shortcuts tab, shortcuts.rs), key
//! repeat, hints, the backlight; each keyboard's own (Keyboards: Alt
//! and the Windows key swapped on a PC keyboard, for a Mac's ⌘ where Alt
//! is, not on an Apple one); and the computer's own power button (Power
//! Button: a press, and holds). A platform's profile changed becomes
//! "Mac (Customized)" by itself; Save As keeps one under a name of its
//! own, to pick again.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use olo_kit::{
    Child, Cx, ParentElement as _, SharedString, Styled as _, div, metrics as m, px,
    widgets::{Button, MenuField, Slider, TabView, TextControl, TextField},
};
use olo_protocol::{
    Client, CommandKey, Event, EventKind, KeyboardLayouts, KeyboardProfile, KeyboardSettings, OutputInfo, Platform, PowerStatus, Reply, Request, Settings,
    shortcuts::{HyperKey, HyperTap},
};

use crate::{Msg, PanelView, form::Ui, panel, server::Server};

pub struct State {
    test: Child<TextField>,
    /// The level being dragged to, until app_server's report catches up.
    backlight: Option<(f32, Instant)>,
    tab: usize,
    pub shortcuts: crate::shortcuts::State,
    told: Arc<Mutex<Told>>,
    opened: crate::keyboard_layouts::Opened,
}

/// What app_server says of the keyboards: None of each until it does.
#[derive(Default)]
pub struct Told {
    /// Those plugged in (`Request::Keyboards`, again as they come and go).
    plugged: Option<Plugged>,
    /// The computer's layouts, and the one in use (`Request::KeyboardLayouts`,
    /// again when the settings' layout changes).
    pub layouts: Option<KeyboardLayouts>,
    /// How many times app_server may have changed the person's commands: it
    /// names their keys anew once a layout loads.
    commands: u64,
}

/// The keyboards plugged in, as app_server lists them.
#[derive(Debug, Clone, Default, PartialEq)]
struct Plugged {
    names: Vec<String>,
    /// Those with Apple's top row (a Magic Keyboard's, a MacBook's own).
    fn_row: Vec<String>,
    asus_display_key: bool,
}

const TABS: [&str; 4] = ["Typing", "Shortcuts", "Keyboards", "Power Button"];

impl State {
    pub fn tab_name(&self) -> &'static str {
        TABS[self.tab]
    }

    /// The computer's layout that Olo would go by now. None until
    /// app_server has said.
    pub fn computers_layout(&self) -> Option<(String, String)> {
        self.told.lock().unwrap_or_else(|e| e.into_inner()).layouts.as_ref().map(crate::keyboard_layouts::followed)
    }

    /// What Revert goes back to (`opened`), with the settings as they are
    /// `now`.
    pub fn keep_opened_layout(&mut self, opened: &mut KeyboardSettings, now: &KeyboardSettings) {
        let theirs = self.computers_layout();
        self.opened.keep(opened, now, theirs);
    }

    pub fn new(cx: &mut Cx<PanelView>) -> State {
        let test = olo_kit::widgets::text_field(cx, |f| f.hint("Type here to try the settings"));
        State { test, backlight: None, tab: 0, shortcuts: crate::shortcuts::State::new(cx), told: watch_keyboards(olo_kit::proxy()), opened: Default::default() }
    }
}

pub fn state_of(v: &mut PanelView) -> Option<&mut State> {
    match &mut v.state {
        panel::State::Keyboard(st) => Some(st),
        _ => None,
    }
}

/// The layout lint's made-up computer is an ASUS laptop (with a Magic
/// Keyboard plugged into it) and not the MacBook. (Global: the lint draws
/// on a thread of its own.)
#[cfg(test)]
pub static ASUS_DEMO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The made-up keyboards plugged in (the layout lint's, and a look
/// headless): a MacBook's own and a Magic Keyboard, named as they come,
/// both with Apple's row; with `asus`, an ASUS laptop's own and a Magic
/// Keyboard plugged into it (`OLO_KEYBOARDS_DEMO=asus`, and the lint's
/// `ASUS_DEMO`). The tab with all three would not fit the smallest
/// screen, and no computer has the MacBook's keyboard and the ASUS's.
fn demo(asus: bool) -> Plugged {
    let magic: String = "Apple Inc. Magic Keyboard with Touch ID and Numeric Keypad".into();
    if asus {
        return Plugged { asus_display_key: true, fn_row: vec![magic.clone()], names: vec!["ASUSTeK Computer Inc. N-KEY Device".into(), magic] };
    }
    let names: Vec<String> = vec!["Apple SPI Keyboard".into(), magic];
    Plugged { asus_display_key: false, fn_row: names.clone(), names }
}

/// Whether there is an app_server to ask: in a test, only one that has a
/// stand-in for it.
pub fn live() -> bool {
    #[cfg(test)]
    return STAND_IN.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(test))]
    true
}

#[cfg(test)]
pub static STAND_IN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What app_server says of the keyboards, kept up to date on a thread
/// (subscribed to its events before asking, as Touchpad's devices are).
fn watch_keyboards(proxy: olo_kit::Proxy) -> Arc<Mutex<Told>> {
    let shared: Arc<Mutex<Told>> = Default::default();
    // Tests (the layout lint), and a look headless (`OLO_KEYBOARDS_DEMO`).
    if !live() || std::env::var_os("OLO_KEYBOARDS_DEMO").is_some() {
        #[cfg(test)]
        let asus = ASUS_DEMO.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        let asus = false;
        let asus = asus || std::env::var("OLO_KEYBOARDS_DEMO").is_ok_and(|v| v == "asus");
        *shared.lock().unwrap() = Told { plugged: Some(demo(asus)), layouts: Some(crate::keyboard_layouts::demo()), commands: 0 };
        return shared;
    }
    let out = Arc::downgrade(&shared);
    std::thread::Builder::new()
        .name("keyboards".into())
        .spawn(move || {
            loop {
                let events = Client::connect().ok().and_then(|c| c.into_events_of(&[EventKind::InputDevices, EventKind::Settings]).ok());
                let ask = |request| {
                    let reply = Client::connect().ok().and_then(|mut c| c.request(&request).ok());
                    let Some(shared) = out.upgrade() else { return false };
                    let mut told = shared.lock().unwrap();
                    let new = match reply {
                        Some(Reply::Keyboards { names, fn_row, asus_display_key }) => {
                            let plugged = Some(Plugged { names, fn_row, asus_display_key });
                            std::mem::replace(&mut told.plugged, plugged.clone()) != plugged
                        }
                        Some(Reply::KeyboardLayouts(layouts)) => {
                            let layouts = Some(layouts);
                            std::mem::replace(&mut told.layouts, layouts.clone()) != layouts
                        }
                        _ => false,
                    };
                    if new {
                        proxy.send(Msg::Redraw);
                    }
                    true
                };
                let commands_changed = || {
                    if let Some(shared) = out.upgrade() {
                        shared.lock().unwrap().commands += 1;
                        proxy.send(Msg::Redraw);
                    }
                };
                if events.is_some() {
                    commands_changed();
                }
                if !(ask(Request::Keyboards) && ask(Request::KeyboardLayouts)) {
                    return;
                }
                // (Of the settings, the ones a layout comes from, and those
                // that wait for one. Told again as they were, they are for
                // a layout that was loaded again.)
                let layout = |s: &Settings| {
                    let k = &s.keyboard;
                    (k.layout.clone(), k.variant.clone(), k.options.clone(), k.layout_from_computer, k.recorded_on.clone())
                };
                let mut had: Option<Settings> = None;
                for e in events.into_iter().flatten() {
                    let asked = match e {
                        Ok(Event::InputDevicesChanged { .. }) => ask(Request::Keyboards),
                        Ok(Event::SettingsChanged { settings }) => {
                            let news = had.as_ref().is_none_or(|had| layout(had) != layout(&settings) || *had == settings);
                            if news || had.as_ref().is_some_and(|had| had.keyboard.command_keys != settings.keyboard.command_keys) {
                                commands_changed();
                            }
                            had = Some(settings);
                            !news || ask(Request::KeyboardLayouts)
                        }
                        _ => break,
                    };
                    if !asked {
                        return;
                    }
                }
                if out.strong_count() == 0 {
                    return;
                }
                // app_server went (a restart): connect again once it's back.
                std::thread::sleep(Duration::from_secs(1));
            }
        })
        .expect("thread");
    shared
}

/// A laptop's own keyboard, as the kernel names it: a PC's (PS/2,
/// through the keyboard controller), and a MacBook's on Apple silicon
/// (Asahi's drivers: over SPI on M1, the DockChannel on M2 and later).
const BUILT_IN: [&str; 3] = ["AT Translated Set 2 keyboard", "Apple SPI Keyboard", "Apple MTP keyboard"];

/// What to call a keyboard.
fn keyboard_name(name: &str) -> String {
    if BUILT_IN.contains(&name) { olo_kit::words::tr("Built-in Keyboard").into() } else { name.to_owned() }
}

/// The Keyboards tab shown (the layout lint's).
#[cfg(test)]
pub fn keyboards_tab(st: &mut State) {
    st.tab = 2;
}

/// Size of a known keyboard's picture (points).
const KEYBOARD_PICTURE: f32 = 64.0;

/// A keyboard Olo knows: its picture beside what it is, and its Touch ID
/// as it stands here; the Globe key's setting if `globe` still holds it.
fn known_keyboard(ui: &mut Ui, model: &'static olo_protocol::keyboards::Model, name: &str, globe: &mut bool) {
    use olo_kit::{canvas, widgets::StringView};
    let mut facts = vec![format!("{} {}", model.maker, model.model)];
    facts.push(if model.keypad { olo_kit::words::tr("full size, with a numeric keypad") } else { olo_kit::words::tr("compact") }.into());
    facts.push(olo_kit::words::tr(model.connection).to_owned());
    let picture = canvas(move |g, b| {
        let at = olo_kit::style::snap_centred(g, b.center(), KEYBOARD_PICTURE, KEYBOARD_PICTURE);
        olo_kit::icons::paint(g, at, model.icon);
    })
    .w(px(KEYBOARD_PICTURE))
    .h(px(KEYBOARD_PICTURE))
    .flex_shrink_0();
    let touch_id = model.touch_id.map(|t| match t {
        olo_protocol::keyboards::TouchId::SealedToAMac => {
            "Touch ID isn't used here: its sensor works only with the Mac it's paired to, whose Secure Enclave alone can read what it senses. Use the computer's own fingerprint reader, or your password."
        }
    });
    let globe = model.fn_row && std::mem::take(globe);
    ui.settings_section(model.name, |ui| {
        let words =
            div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new(facts.join(" · ")).wrap(true)).children(touch_id.map(|t| StringView::new(t).dim(true).wrap(true)));
        ui.add(div().flex().flex_row().items_center().gap(px(m::SPACING)).child(picture).child(words));
        if model.fn_row {
            apple_row(ui, name, globe);
        }
    });
}

/// A keyboard with Apple's top row: the row's way round (its own, by its
/// name, as Alt and the Windows key), and, with `globe`, the Globe key's
/// setting (every Apple keyboard's: shown once, in the first box).
fn apple_row(ui: &mut Ui, name: &str, globe: bool) {
    let k = &ui.s.keyboard;
    let (first, emoji) = (k.fkeys_first.iter().any(|n| n == name), k.globe_emoji);
    let key = name.to_owned();
    ui.check("Use F1, F2, etc. as standard function keys", first, move |s, v| {
        let list = &mut s.keyboard.fkeys_first;
        list.retain(|n| *n != key);
        if v {
            list.push(key.clone());
        }
    });
    ui.note(if first { "Hold Fn to use the symbols on the keys." } else { "Hold Fn for F1 to F12." });
    if globe {
        ui.check("Press the Globe key alone to show emoji", emoji, |s, v| s.keyboard.globe_emoji = v);
    }
}

/// Each keyboard's own settings: Alt and the Windows key swapped, or not
/// (a check box for each, by name).
fn keyboards(ui: &mut Ui, st: &State) {
    let plugged = st.told.lock().unwrap().plugged.clone();
    let Some(plugged) = plugged else {
        ui.note("Reading…");
        return;
    };
    let swapped = ui.s.keyboard.swap_alt_super.clone();
    // Those plugged in, then those set up and away (to undo).
    let mut all: Vec<(String, bool)> = plugged.names.iter().map(|n| (n.clone(), true)).collect();
    all.extend(swapped.iter().filter(|n| !plugged.names.contains(n)).map(|n| (n.clone(), false)));
    if all.is_empty() {
        ui.note("No keyboards are plugged in.");
        return;
    }
    // The Globe key's setting, once: it is every Apple keyboard's.
    let mut globe = true;
    // A keyboard with Apple's row Olo has no picture of (a MacBook's own):
    // first, in a box for the row.
    for name in plugged.fn_row.iter().filter(|n| plugged.names.contains(n) && olo_protocol::keyboards::identify(n).is_none()) {
        let globe = std::mem::take(&mut globe);
        ui.bbox(&keyboard_name(name), |ui| apple_row(ui, name, globe));
    }
    // Keyboards Olo knows: each in a box of its own, with its picture and
    // what it has.
    for (name, model) in plugged.names.iter().filter_map(|n| olo_protocol::keyboards::identify(n).map(|m| (n, m))) {
        known_keyboard(ui, model, name, &mut globe);
    }
    // An ASUS laptop's own keyboard: its display key, which a quick
    // Super+P also sends, so it is the person's to turn on.
    if plugged.asus_display_key {
        ui.settings_section("ASUS Display Key", |ui| {
            ui.check("Fn+F7 opens Display Preferences", ui.s.keyboard.asus_display_key(), |s, v| s.keyboard.asus_display_key = Some(v));
            ui.note("This keyboard sends Super, then P a millisecond later, for its display key. With this on, those two keys that close together open Preferences ▸ Display. A very quick Super+P you press yourself can open it too.");
        });
    }
    ui.settings_section("Swap Alt and the Windows Key", |ui| {
        for (name, here) in all {
            let label = if here { keyboard_name(&name) } else { olo_kit::tr!("{} (not connected)", keyboard_name(&name)) };
            let key = name.clone();
            ui.check_wrapped(label, swapped.contains(&name), move |s, v| {
                let list = &mut s.keyboard.swap_alt_super;
                list.retain(|n| *n != key);
                if v {
                    list.push(key.clone());
                }
            });
        }
    });
    ui.note("On a PC keyboard, Alt is where a Mac's ⌘ is: swapped, the key beside the space bar is ⌘ (with the Mac profile) and the Windows key is Option. Each keyboard keeps its own setting, so an Apple keyboard plugged in stays as it is.");
}

pub fn ui(ui: &mut Ui, outputs: &[OutputInfo], power: Option<&PowerStatus>, server: &Server, st: &mut State) {
    ui.small_notes(true);
    let items = ui.collect(|ui| match st.tab {
        0 => keyboard(ui, outputs, power, server, st),
        1 => {
            let commands = st.told.lock().unwrap().commands;
            crate::shortcuts::ui(ui, server, &mut st.shortcuts, commands);
        }
        2 => keyboards(ui, st),
        _ => power_button(ui),
    });
    let recorder = server.clone();
    let pick = ui.on_view(move |v, i: &usize, cx| {
        if let Some(st) = state_of(v) {
            if *i != 1 {
                st.shortcuts.leave_tab(&recorder);
            }
            st.tab = *i;
        }
        cx.notify();
    });
    // (Typing, not a second "Keyboard" beside Keyboards: the layout and
    // the keys' repeat here, each keyboard's own there; the reviews'
    // leftovers, 2026-11-20.)
    let tabs = TabView::new("keyboard-tabs", TABS.map(SharedString::from), st.tab).on_select(pick);
    crate::windows::tabbed(ui, tabs, items, ui.width());
}

fn keyboard(ui: &mut Ui, outputs: &[OutputInfo], power: Option<&PowerStatus>, server: &Server, st: &mut State) {
    let k = ui.s.keyboard.clone();
    let width = crate::windows::page_width(ui.width());
    let divider = crate::form::divider_for(&[crate::keyboard_layouts::LABEL, "Try the keys"]).max(120.0);
    crate::keyboard_layouts::row(ui, &st.told, divider, width);

    ui.check("Num Lock on when Olo starts", k.num_lock, |s, v| s.keyboard.num_lock = v);
    let test = &st.test;
    ui.settings_section("Key Repeat", |ui| {
        let rate = k.repeat_rate_hz as f32;
        ui.slider("repeat-rate", rate, 5.0..=60.0, |s| s.step(1.0).label("Repeat rate").value_text(olo_kit::tr!("{} per second", format!("{:.0}", rate))), |s, v| s.keyboard.repeat_rate_hz = v as i32);
        let delay = k.repeat_delay_ms as f32;
        ui.slider("repeat-delay", delay, 150.0..=1000.0, |s| s.step(25.0).label("Delay until repeat").value_text(format!("{delay:.0} ms")), |s, v| s.keyboard.repeat_delay_ms = v as i32);
        ui.add(TextControl::new(ui.cx, test).label("Try the keys").divider(divider).width(width));
        // (Right under the typing test, where a letter can be held to try
        // it. app_server's accents are on by default for the Mac profile
        // and off for the others, but the switch is the keyboard
        // settings', not the profile's: changing it leaves the profile as
        // it is.)
        ui.check("Hold a letter for its accents", k.accents(), |s, v| s.keyboard.accents = Some(v));
    });

    hints(ui);
    ui.settings_section("Backlight", |ui| match power.and_then(|p| p.keyboard_backlight) {
        Some(level) => {
            if st.backlight.is_some_and(|(_, at)| at.elapsed() > crate::form::HELD) {
                st.backlight = None;
            }
            let v = st.backlight.map_or(level, |(l, _)| l);
            let text = if v == 0.0 { "Off".to_owned() } else { format!("{:.0}%", v * 100.0) };
            let server = server.clone();
            let on = ui.on_view(move |view, v: &f32, cx| {
                if let Some(st) = state_of(view) {
                    st.backlight = Some((*v, Instant::now()));
                }
                server.set_keyboard_backlight(*v);
                crate::form::again_once_let_go(cx);
                cx.notify();
            });
            ui.add(Slider::new("backlight", v, 0.0..=1.0).step(1.0 / 64.0).label("Brightness").value_text(text).on_change(on));
        }
        // (app_server doesn't say the keyboard light's level while a device
        // has the session, and refuses to set it.)
        None if outputs.iter().any(|o| o.name == olo_protocol::remote_desktop::OUTPUT) => ui.note("The keyboard’s backlight can’t be changed while a remote device is connected."),
        None => ui.note("This keyboard has no backlight."),
    });
}

/// Whether Olo's helper for Immediately is installed. Never, to the
/// layout lint: it draws the tab at its tallest, and its settings index
/// comes out the same on every computer.
fn helper_installed() -> bool {
    !cfg!(test) && olo_system::power::helper_installed()
}

/// The Power Button tab: what the computer's own button does pressed, and
/// held for each hold's seconds (app_server's power_button.rs does it).
fn power_button(ui: &mut Ui) {
    use olo_protocol::power_button::{HOLD_SECONDS, PowerAction};
    ui.settings_section("Power Button", |ui| {
        let pb = ui.s.keyboard.power_button.clone();
        let actions: Vec<SharedString> = PowerAction::ALL.iter().map(|a| SharedString::from(a.label())).collect();
        let of = |a: PowerAction| PowerAction::ALL.iter().position(|x| *x == a).unwrap_or(0);
        let divider = crate::form::divider_for(&["When pressed:", "When held for:"]);
        let width = crate::windows::page_width(ui.width());
        ui.menu("power-press", actions.clone(), of(pb.press), |f| f.label("When pressed:").divider(divider).width(width), |s, i| s.keyboard.power_button.press = PowerAction::ALL[i]);
        // Each hold, by its seconds (the order they come in).
        let mut order: Vec<usize> = (0..pb.holds.len()).collect();
        order.sort_by_key(|&i| pb.holds[i].seconds);
        for i in order {
            let hold = pb.holds[i];
            let seconds: Vec<SharedString> = HOLD_SECONDS.iter().map(|n| SharedString::from(olo_kit::words::count(u64::from(*n), "1 second", "{n} seconds"))).collect();
            let at = HOLD_SECONDS.iter().position(|n| *n == hold.seconds).unwrap_or(0);
            let actions = actions.clone();
            let first = MenuField::new("hold-width", seconds.clone(), at).label("When held for:").divider(divider).natural_width();
            ui.row(|ui| {
                ui.menu(
                    &format!("power-hold-{i}"),
                    seconds,
                    at,
                    |f| f.label("When held for:").divider(divider),
                    move |s, k| {
                        if let Some(h) = s.keyboard.power_button.holds.get_mut(i) {
                            h.seconds = HOLD_SECONDS[k];
                        }
                    },
                );
                ui.menu(
                    &format!("power-hold-{i}-does"),
                    actions,
                    of(hold.action),
                    |f| f.width(width - first - m::SPACING),
                    move |s, k| {
                        if let Some(h) = s.keyboard.power_button.holds.get_mut(i) {
                            h.action = PowerAction::ALL[k];
                        }
                    },
                );
            });
        }
    });
    if ui.s.keyboard.power_button.wants_helper() && !helper_installed() {
        ui.note("Immediately needs a small helper that only the administrator can install. Until it's installed, Immediately restarts or shuts down as Restart and Shut Down do.");
        ui.button("Install the Helper…", |_, _cx| {
            let proxy = olo_kit::proxy();
            // (Olo Doctor's fix: polkit asks for the password.)
            std::thread::spawn(move || {
                match std::process::Command::new("olo-doctor").args(["--fix", "power-now"]).status() {
                    Ok(s) if !s.success() => tracing::info!("preferences: the power button's helper wasn't installed ({s})"),
                    Err(e) => tracing::warn!("preferences: olo-doctor: {e}"),
                    _ => {}
                }
                proxy.send(Msg::Redraw);
            });
        });
    }
    ui.note("Restart and Shut Down end every program and stop the system in order, as Deskbar's menu does; Immediately doesn't wait for that. Held long, most computers' own firmware cuts the power whatever is set here (often after 4 to 10 seconds).");
}

/// The profile, at the top of Shortcuts: which (Save As… keeps it under
/// a name of its own), its command key and its keys' ways. `saving` is
/// the name being typed for Save As, while it is.
/// The box's title row is as tall as its Reset link, 4 points shorter
/// than a row of controls, so its first row would sit 2 points nearer to
/// it than the rows below are to each other. With the Hyper key's rows
/// the box has four rows on one pitch, and the layout review asks for
/// even spacing.
const FIRST_ROW_DROP: f32 = 2.0;

pub fn profile(ui: &mut Ui, saving: Option<&Child<TextField>>) {
    let k = ui.s.keyboard.clone();
    // (Its fields on one edge after the longest label as shown: a fixed
    // divider let a longer label, another language's, push its own field
    // out of line: Opus's look, 2026-11-20.)
    let divider = crate::form::divider_for(&["Profile:", "Command key:", "Hyper key:", "Tapped alone:", "Name:"]).max(DIVIDER);
    let width = crate::windows::page_width(ui.width());
    let saved = !Platform::ALL.iter().any(|p| p.name() == k.profile.name);
    match saving {
        None => {
            let choices = k.choices();
            let names: Vec<SharedString> = choices.iter().map(|p| SharedString::from(p.name.clone())).collect();
            let i = choices.iter().position(|p| p.name == k.profile.name).unwrap_or(0);
            let pick = ui.edit(move |s: &mut Settings, i: usize| {
                let choices = s.keyboard.choices();
                if let Some(p) = choices.get(i)
                    && p.name != s.keyboard.profile.name
                {
                    let name = p.name.clone();
                    s.keyboard.pick_profile(&name);
                }
            });
            let delete = ui.edit_click(|s| {
                let k = &mut s.keyboard;
                let name = k.profile.name.clone();
                k.profiles.retain(|p| p.name != name);
                // Back to its platform's, as it comes.
                k.profile = KeyboardProfile::builtin(k.profile.platform);
            });
            let start = if saved && !k.profile.name.ends_with("(Customized)") { k.profile.name.clone() } else { String::new() };
            let save_as = ui.on_click_view(move |v, cx| {
                if let Some(st) = state_of(v) {
                    let field = crate::form::text_field(cx, |f| f.hint("My keys"));
                    field.update(cx, |f, cx| {
                        f.set_text(start.clone(), cx);
                        f.select_all_text(cx);
                        cx.focus();
                    });
                    st.shortcuts.saving = Some(field);
                }
                cx.notify();
            });
            ui.add(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .mt(px(FIRST_ROW_DROP))
                    // (What's left for the menu, a long name cut
                    // short: a profile saved with one, or a language
                    // whose buttons are longer, never pushes the
                    // buttons out of the box. The French lint found
                    // Delete past it.)
                    .child(
                        div().flex_1().min_w_0().child(
                            MenuField::new("profile", names, i)
                                .label("Profile:")
                                .divider(divider)
                                .room_for(Platform::ALL.iter().map(|p| SharedString::from(KeyboardProfile::customized_name(*p))))
                                .on_change(pick),
                        ),
                    )
                    // (The buttons as wide as their words: at the
                    // kit's least width they left the menu six
                    // points short of "Mac (Customized)", the name
                    // any change to a shortcut gives the profile.)
                    .child(Button::new("Save As…").min_width(64.0).on_click(save_as))
                    .child(Button::new("Delete").min_width(64.0).enabled(saved).on_click(delete)),
            );
        }
        Some(field) => {
            let name = field.read(ui.cx).text().trim().to_owned();
            let taken = Platform::ALL.iter().any(|p| p.name() == name || KeyboardProfile::customized_name(*p) == name);
            let ok = !name.is_empty() && !taken;
            let save = ui.on_click_view(move |v, cx| {
                let Some(st) = state_of(v) else { return };
                let Some(field) = st.shortcuts.saving.take() else { return };
                let name = field.read(cx).text().trim().to_owned();
                crate::prefs().edit_as("", "Save Profile", |s| s.keyboard.save_profile_as(&name));
                cx.notify();
            });
            let cancel = ui.on_click_view(|v, cx| {
                if let Some(st) = state_of(v) {
                    st.shortcuts.saving = None;
                }
                cx.notify();
            });
            ui.add(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(m::SPACING))
                    .mt(px(FIRST_ROW_DROP))
                    .child(div().flex_1().child(TextControl::new(ui.cx, field).label("Name:").divider(divider)))
                    .child(Button::new("Save").default(true).enabled(ok).on_click(save))
                    .child(Button::new("Cancel").on_click(cancel)),
            );
        }
    }
    // A change to the profile's keys makes a platform's "… (Customized)".
    let titles: Vec<SharedString> = CommandKey::ALL.iter().map(|c| SharedString::from(c.title())).collect();
    let c = CommandKey::ALL.iter().position(|c| *c == k.profile.command_key).unwrap_or(0);
    ui.menu(
        "command-key",
        titles,
        c,
        |f| f.label("Command key:").divider(divider).width(width),
        |s, i| {
            if s.keyboard.profile.command_key != CommandKey::ALL[i] {
                s.keyboard.profile.command_key = CommandKey::ALL[i];
                s.keyboard.profile_changed();
            }
        },
    );
    hyper_key(ui, &k.profile, divider, width);
    // (Unticked and dimmed while Caps Lock is the Hyper key, as it isn't
    // a Control key then; its own value is kept for when it is again.)
    ui.enabled_if(k.profile.hyper.key != HyperKey::CapsLock, |ui| {
        ui.check("Caps Lock is another Control key", k.profile.caps_lock_is_control(), |s, v| {
            if s.keyboard.profile.caps_lock_control != v {
                s.keyboard.profile.caps_lock_control = v;
                s.keyboard.profile_changed();
            }
        });
    });
    // (Each said whole: a key's name put into a sentence stayed
    // English in every language, and in none does it take the case
    // the sentence wants.)
    let tap = if k.profile.platform == Platform::Windows { "Tap the Windows key on its own for the command palette" } else { "Tap ⌘ (the Super key) on its own for the command palette" };
    ui.check_wrapped(tap, k.profile.palette_on_tap, |s, v| {
        if s.keyboard.profile.palette_on_tap != v {
            s.keyboard.profile.palette_on_tap = v;
            s.keyboard.profile_changed();
        }
    });
}

/// The Hyper key, in the profile's box: which key (app_server's `hyper`),
/// what a tap of it alone types, and whether Shift is one of its
/// modifiers. What doesn't apply is dimmed, not hidden, so nothing below
/// moves: a modifier key keeps no tap of its own.
fn hyper_key(ui: &mut Ui, profile: &KeyboardProfile, divider: f32, width: f32) {
    let (platform, hyper) = (profile.platform, profile.hyper);
    let keys: Vec<SharedString> = HyperKey::ALL.iter().map(|h| SharedString::from(h.title(platform))).collect();
    let at = HyperKey::ALL.iter().position(|h| *h == hyper.key).unwrap_or(0);
    ui.menu(
        "hyper-key",
        keys,
        at,
        |f| f.label("Hyper key:").divider(divider).width(width),
        |s, i| {
            if s.keyboard.profile.hyper.key != HyperKey::ALL[i] {
                s.keyboard.profile.hyper.key = HyperKey::ALL[i];
                s.keyboard.profile_changed();
            }
        },
    );
    let taps: Vec<SharedString> = HyperTap::ALL.iter().map(|t| SharedString::from(t.title(hyper.key))).collect();
    // (What a tap does now: nothing, for a key that can't have one.)
    let tap = if hyper.key.tappable() { HyperTap::ALL.iter().position(|t| *t == hyper.tap).unwrap_or(0) } else { 0 };
    ui.enabled_if(hyper.key.tappable(), |ui| {
        ui.menu(
            "hyper-tap",
            taps,
            tap,
            |f| f.label("Tapped alone:").divider(divider).width(width),
            |s, i| {
                if s.keyboard.profile.hyper.tap != HyperTap::ALL[i] {
                    s.keyboard.profile.hyper.tap = HyperTap::ALL[i];
                    s.keyboard.profile_changed();
                }
            },
        );
    });
    let shift = if platform == Platform::Mac { "The Hyper key (✦) includes ⇧ Shift" } else { "The Hyper key (✦) includes Shift" };
    ui.enabled_if(hyper.key != HyperKey::Off, |ui| {
        ui.check(shift, hyper.shift, |s, v| {
            if s.keyboard.profile.hyper.shift != v {
                s.keyboard.profile.hyper.shift = v;
                s.keyboard.profile_changed();
            }
        });
    });
}

fn hints(ui: &mut Ui) {
    let k = ui.s.keyboard.clone();
    ui.settings_section("Keyboard Hints", |ui| {
        ui.check("Press Control twice for keyboard hints", k.hints, |s, v| s.keyboard.hints = v);
        let speed = k.double_press_ms as f32;
        ui.enabled_if(k.hints, |ui| {
            ui.slider("double-press", speed, 150.0..=800.0, |s| s.step(25.0).label("Double-press speed").value_text(format!("{speed:.0} ms")), |s, v| s.keyboard.double_press_ms = v as u32);
        });
        ui.note("Type a letter to choose an item. Esc hides the hints.");
    });
}

/// Where the profile box's fields begin.
const DIVIDER: f32 = 96.0;

pub const SECTIONS_APART: f32 = 20.0;
