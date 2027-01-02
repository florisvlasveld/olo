//! Menu shortcuts on the kit's keystrokes: the keyboard profile's keys
//! ([`olo_kit_base::keys`], evdev codes) named as a `Keystroke` names
//! them, and
//! whether a keystroke presses one.

use olo_interface::Keystroke;
pub use olo_kit_base::keys::{Shortcut, profile, shortcut, use_command_profile};
use smallvec::SmallVec;

/// Whether the key that opens a link is held, for a click in a
/// terminal (where Ctrl is the program's): the command key (⌘, Super)
/// where the keyboard's profile has one, which app_server sends as the
/// right Ctrl; Ctrl where the profile has none; and Super itself where
/// that reaches the app. (A terminal that asked only for Super never
/// heard it: Rex's links, 2026-11-23.)
pub fn opens_links(m: &olo_interface::Modifiers) -> bool {
    m.platform || (m.control && (olo_interface::right_control_held() || !olo_kit_base::keys::command_key()))
}

/// The keys shortcuts name, by their evdev codes.
const KEYS: &[(u32, &str)] = &[
    (30, "a"),
    (48, "b"),
    (46, "c"),
    (32, "d"),
    (18, "e"),
    (33, "f"),
    (34, "g"),
    (35, "h"),
    (23, "i"),
    (36, "j"),
    (37, "k"),
    (38, "l"),
    (50, "m"),
    (49, "n"),
    (24, "o"),
    (25, "p"),
    (16, "q"),
    (19, "r"),
    (31, "s"),
    (20, "t"),
    (22, "u"),
    (47, "v"),
    (17, "w"),
    (45, "x"),
    (21, "y"),
    (44, "z"),
    (1, "escape"),
    (2, "1"),
    (3, "2"),
    (4, "3"),
    (5, "4"),
    (6, "5"),
    (7, "6"),
    (8, "7"),
    (9, "8"),
    (10, "9"),
    (11, "0"),
    (12, "-"),
    (13, "="),
    (14, "backspace"),
    (15, "tab"),
    (26, "["),
    (27, "]"),
    (28, "enter"),
    (39, ";"),
    (40, "'"),
    (41, "`"),
    (43, "\\"),
    (51, ","),
    (52, "."),
    (53, "/"),
    (57, "space"),
    (59, "f1"),
    (60, "f2"),
    (61, "f3"),
    (62, "f4"),
    (63, "f5"),
    (64, "f6"),
    (65, "f7"),
    (66, "f8"),
    (67, "f9"),
    (68, "f10"),
    (87, "f11"),
    (88, "f12"),
    (96, "enter"),
    (102, "home"),
    (103, "up"),
    (104, "pageup"),
    (105, "left"),
    (106, "right"),
    (107, "end"),
    (108, "down"),
    (109, "pagedown"),
    (111, "delete"),
];

/// A keystroke's name for an evdev key (the keys a shortcut can have).
pub fn key_name(code: u32) -> Option<&'static str> {
    KEYS.iter().find(|(c, _)| *c == code).map(|(_, k)| *k)
}

/// The evdev key a keystroke names `key` ("w", "f3", "delete"); 0 if none.
pub fn evdev(key: &str) -> u32 {
    // (Looked up, not searched for: it's asked for every item with a
    // shortcut each time a menu bar is said again, which is every time
    // its window is: 140 times a step of a Tracker window resized.
    // Through `key_name` for each code in turn, as it was, that was up
    // to a hundred passes over the table and a new string each time.)
    static BY_NAME: std::sync::LazyLock<std::collections::HashMap<&'static str, u32>> = std::sync::LazyLock::new(|| {
        let mut by_name = std::collections::HashMap::new();
        for &(code, name) in KEYS {
            let lowest = by_name.entry(name).or_insert(code);
            *lowest = (*lowest).min(code);
        }
        by_name
    });
    match BY_NAME.get(key) {
        Some(code) => *code,
        // (Named in capitals: as its small letters.)
        None if key.bytes().any(|b| b.is_ascii_uppercase()) => BY_NAME.get(key.to_ascii_lowercase().as_str()).copied().unwrap_or(0),
        None => 0,
    }
}

/// Whether `k` presses `s` (the command key is Ctrl to an app). ⇧= types
/// + (and a terminal's ⌘ always brings Shift), so one on = takes + too,
/// as ⌘+ zooms in on a Mac.
/// ⌘ is held with a Mac's keys (app_server sends it as the right Ctrl):
/// in text, ⌘← and ⌘→ are the line's start and end and ⌘⌫ deletes to its
/// start, where the same Ctrl from the left (or BeOS's command key) goes
/// by words. Asked as an action comes, the key that brought it still down.
pub fn mac_command() -> bool {
    olo_kit_base::keys::platform() == olo_protocol::Platform::Mac && olo_kit_base::keys::command_key() && olo_interface::right_control_held()
}

/// Whether the Shift held in `k` is the person's own, for a text widget's
/// command keys:
/// the clipboard's, Select All's, and undoing (⌘C, ⌘X, ⌘V, ⌘A, ⌘Z, ⌘Y).
/// In a terminal app (`olo_kit_base::keys::terminal_app`: Terminal, Rex)
/// app_server adds a Shift to every chord of the command key, in every
/// window of the app, so ⌘V reaches a field of its dialogs as
/// Ctrl+Shift+V: for those letters that Shift isn't the person's, and
/// this says it isn't held. (A field matched "ctrl-v" alone, and ⌘C and
/// ⌘V did nothing in Rex's Add Host, nor in any field of Rex's or
/// Terminal's: Ben, 2026-11-23, "this should be kit level and work
/// everywhere".) Every widget that reads text asks this, not
/// `modifiers.shift`, for those keys. A terminal menu and a text
/// field also check the compositor's matching command event to
/// distinguish ⇧⌘Z from ⌘Z. Older compositors still support ⌘Y.
pub fn own_shift(k: &Keystroke) -> bool {
    own_shift_in(olo_kit_base::keys::terminal_app(), k)
}

fn own_shift_in(terminal_app: bool, k: &Keystroke) -> bool {
    let m = &k.modifiers;
    // (Asked at every key a text widget takes: nothing is made for it.)
    let commands_text = m.control && !m.alt && !m.platform && ["c", "x", "v", "a", "z", "y"].iter().any(|letter| k.key.eq_ignore_ascii_case(letter));
    m.shift && !(terminal_app && commands_text)
}

/// What a window with no Close or Quit of its own does with a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leave {
    Close,
    Quit,
}

pub(crate) fn extra_control(cx: &olo_interface::WindowCx, k: &Keystroke) -> bool {
    k.modifiers.control && cx.both_controls_held() && olo_kit_base::keys::command_key()
}

pub(crate) fn binding(k: &Keystroke, command: &str, raw: bool, extra_control: bool) -> bool {
    olo_kit_base::keys::known(command, raw)
        .filter(|known| known.extra_control == extra_control || olo_kit_base::keys::terminal_app())
        .and_then(|known| known.keys)
        .and_then(|(s, _)| s)
        .is_some_and(|s| pressed(&s, k))
}

/// With no active menu command, these shortcuts still work in dialogs.
/// Only an explicit combination takes precedence over the ordinary key.
pub(crate) fn combined_fallback(k: &Keystroke) -> bool {
    ["undo", "redo", "close", "quit", crate::app_menu::SETTINGS].iter().any(|command| binding(k, command, false, true))
}

/// Whether `k` is the profile's Close or Quit, pressed in a window of
/// this app (`raw`: a terminal app's, whose every window gets the
/// command key's chords with a Shift app_server adds), as a menu
/// bar's items are matched ([`olo_kit_base::keys::known`]).
pub fn closes_or_quits(k: &Keystroke, raw: bool) -> Option<Leave> {
    window_leave(k, raw, false)
}

pub(crate) fn window_leave(k: &Keystroke, raw: bool, extra_control: bool) -> Option<Leave> {
    // (Every key a window takes comes here: one without the command key
    // is none, and costs nothing to say so.)
    if !k.modifiers.control {
        return None;
    }
    let is = |command: &str| binding(k, command, raw, extra_control);
    if is("close") {
        Some(Leave::Close)
    } else if is("quit") {
        Some(Leave::Quit)
    } else {
        None
    }
}

/// Whether `k` is the profile's ⌘, (`app.settings`: the app's first
/// settings), matched as a menu bar's items are: by its keys, whatever
/// they are (a key of its own, F6, was refused before it was looked at
/// for want of Ctrl: Astra's review, 2026-11-29).
pub fn opens_settings(k: &Keystroke, raw: bool) -> bool {
    binding(k, crate::app_menu::SETTINGS, raw, false)
}

pub fn pressed(s: &Shortcut, k: &Keystroke) -> bool {
    presses(k).iter().any(|p| p.presses(s))
}

/// Whether `k` is one of the profile's other keys for `command`, after
/// its first (F5 for Viewer's Present, after ⌥⌘P). A menu bar takes only
/// the first, which is the one it shows, so a window whose command has
/// more asks here.
pub fn presses_another(command: &str, k: &Keystroke) -> bool {
    let Some(entry) = olo_protocol::app_keys::app_key(olo_kit_base::keys::app_id(), command) else { return false };
    let p = profile();
    let others = olo_protocol::shortcuts::working_keys(entry.id, &p).into_iter().skip(1);
    others.filter_map(|keys| olo_kit_base::keys::app_side(&keys.single()?, p.command_key, false)).any(|s| pressed(&s, k))
}

/// A keystroke as shortcuts would have it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Press {
    pub shortcut: Shortcut,
    /// It types +, which is taken for =, with Shift or without.
    plus: bool,
}

impl Press {
    pub fn presses(&self, s: &Shortcut) -> bool {
        const EQUAL: u32 = 13;
        // (The keypad's Enter is Enter.)
        let key = key_name(s.key).map_or(s.key, evdev);
        let this = &self.shortcut;
        let key = (key == this.key && s.shift == this.shift) || (key == EQUAL && self.plus);
        key && s.command == this.command && s.alt == this.alt
    }
}

/// Every shortcut `k` can press, by the keyboard's layout
/// ([`olo_protocol::letters`]). A shortcut on the first is asked for
/// before one on another: ⇧⌘7 on a German keyboard is a shortcut on 7, or
/// else ⌘/. Empty with the Super key, which no app's shortcut has.
pub fn presses(k: &Keystroke) -> SmallVec<[Press; 3]> {
    let m = &k.modifiers;
    if m.platform {
        return SmallVec::new();
    }
    let press = |key, shift| Press { shortcut: Shortcut { key, shift, command: m.control, alt: m.alt }, plus: k.key == "+" };
    if let Some(names) = k.names {
        // (The Shift app_server adds in a terminal app is there however
        // the symbol is typed: ⌘/ comes as Ctrl+Shift+/.)
        let raw = m.control && olo_kit_base::keys::terminal_app();
        let [symbol, place] = names.also;
        let symbol = symbol.map(|c| press(c.key, c.shift || raw));
        return [Some(press(names.first.key, names.first.shift)), symbol, place.map(|c| press(c.key, c.shift))].into_iter().flatten().collect();
    }
    // (A keystroke names a shifted symbol as itself, without Shift: ⇧- is "_".)
    let key = k.key.to_ascii_lowercase();
    let (key, shifted) = unshifted(&key);
    let code = evdev(key);
    if code == 0 && k.key != "+" { SmallVec::new() } else { SmallVec::from_slice(&[press(code, m.shift || shifted)]) }
}

/// The key `k` is on as a US keyboard names it, and whether it has Shift:
/// for a program whose person writes its keys in a file ("ctrl+/"), by
/// what they type.
pub fn named(k: &Keystroke) -> (std::borrow::Cow<'static, str>, bool) {
    let key = k.key.to_ascii_lowercase();
    let (base, shifted) = unshifted(&key);
    // (French has & on the 1, without Shift, and a German # is no 3.)
    if let Some(names) = k.names.filter(|n| shifted && n.first.key != evdev(base))
        && let Some(name) = key_name(names.first.key)
    {
        return (name.into(), names.first.shift);
    }
    (base.to_owned().into(), k.modifiers.shift || shifted)
}

/// US keys' shifted symbols and the keys they're on.
const SHIFTED: &[(char, char)] = &[
    ('!', '1'),
    ('@', '2'),
    ('#', '3'),
    ('$', '4'),
    ('%', '5'),
    ('^', '6'),
    ('&', '7'),
    ('*', '8'),
    ('(', '9'),
    (')', '0'),
    ('_', '-'),
    ('+', '='),
    ('{', '['),
    ('}', ']'),
    ('|', '\\'),
    (':', ';'),
    ('"', '\''),
    ('<', ','),
    ('>', '.'),
    ('?', '/'),
    ('~', '`'),
];

/// The key a keystroke's name `key` is on, and whether it took Shift: it names
/// a shifted symbol as itself and drops Shift from it ("_" for ⇧-), so
/// ("-", true); anything else as it is, (key, false).
pub fn unshifted(key: &str) -> (&str, bool) {
    const BASE: [&str; 21] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "-", "=", "[", "]", "\\", ";", "'", ",", ".", "/", "`"];
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => match SHIFTED.iter().position(|(s, _)| *s == c) {
            Some(i) => (BASE[i], true),
            None => (key, false),
        },
        _ => (key, false),
    }
}

/// The symbol Shift types on US key `c` ('-' → '_'), if it has one.
pub fn shifted(c: char) -> Option<char> {
    SHIFTED.iter().find(|(_, base)| *base == c).map(|(s, _)| *s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A terminal app's command chords come with a Shift that isn't
    /// the person's: for the keys a text widget has for the clipboard,
    /// Select All and undoing, it isn't counted; anywhere else, and for
    /// any other key, Shift is Shift.
    #[test]
    fn a_terminal_apps_command_shift_isnt_the_persons() {
        let key = |text: &str| Keystroke::parse(text).unwrap();
        // ⌘V as a terminal app gets it; and as any other app does.
        assert!(!own_shift_in(true, &key("ctrl-shift-v")));
        assert!(!own_shift_in(true, &key("ctrl-v")));
        assert!(own_shift_in(false, &key("ctrl-shift-v")));
        for letter in ["c", "x", "v", "a", "z", "y"] {
            assert!(!own_shift_in(true, &key(&format!("ctrl-shift-{letter}"))), "{letter}");
        }
        // Selecting by words and to a line's end keep their Shift there.
        assert!(own_shift_in(true, &key("ctrl-shift-left")));
        assert!(own_shift_in(true, &key("shift-end")));
        // Shift with a letter and no command key types a capital, as ever; with Alt too it is another chord.
        assert!(own_shift_in(true, &key("shift-v")));
        assert!(own_shift_in(true, &key("ctrl-alt-shift-v")));
        assert!(!own_shift_in(true, &key("v")));
    }

    /// A window with no Close or Quit in its menus closes on ⌘W and has
    /// its app quit on ⌘Q, as the profile has them; in a terminal app's
    /// window, with the Shift app_server adds (⌘W reaches Rex's dialogs
    /// as Ctrl+Shift+W: matched as a plain ⌘W, it did nothing there).
    #[test]
    fn close_and_quit_are_found_as_each_app_gets_them() {
        let key = |text: &str| Keystroke::parse(text).unwrap();
        assert_eq!(closes_or_quits(&key("ctrl-w"), false), Some(Leave::Close));
        assert_eq!(closes_or_quits(&key("ctrl-q"), false), Some(Leave::Quit));
        assert_eq!(closes_or_quits(&key("ctrl-shift-w"), true), Some(Leave::Close));
        assert_eq!(closes_or_quits(&key("ctrl-shift-q"), true), Some(Leave::Quit));
        // Nothing else: a letter, another chord.
        assert_eq!(closes_or_quits(&key("w"), false), None);
        assert_eq!(closes_or_quits(&key("ctrl-e"), true), None);
        assert_eq!(closes_or_quits(&key("ctrl-alt-w"), false), None);
    }

    #[test]
    fn shifted_symbols_are_their_keys_with_shift() {
        assert_eq!(unshifted("_"), ("-", true));
        assert_eq!(unshifted("|"), ("\\", true));
        assert_eq!(unshifted("a"), ("a", false));
        assert_eq!(unshifted("pageup"), ("pageup", false));
        assert_eq!(shifted('2'), Some('@'));
        for (s, base) in SHIFTED {
            assert_eq!(unshifted(&s.to_string()).0, base.to_string());
        }
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::*;

    /// `evdev` is `key_name` the other way round, for every key there
    /// is, whatever its case: as it was when it tried each code in turn.
    #[test]
    fn evdev_is_key_name_backwards() {
        for &(code, name) in KEYS {
            let slow = (1..=111).find(|&c| key_name(c) == Some(name)).unwrap_or(0);
            assert_eq!(evdev(name), slow, "{name}");
            assert_eq!(evdev(&name.to_ascii_uppercase()), slow, "{name} in capitals");
            assert_eq!(key_name(evdev(name)), Some(name));
            assert!((1..=111).contains(&code));
        }
        assert_eq!(evdev("w"), 17);
        assert_eq!(evdev("no such key"), 0);
        assert_eq!(evdev(""), 0);
    }
}
