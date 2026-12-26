//! The Hyper key (`olo_protocol::shortcuts::Hyper`, Preferences ▸
//! Keyboard ▸ Shortcuts): one key that, held, is ⌃⌥⌘ (or ⌃⌥⇧⌘) pressed
//! together, as Raycast's and Karabiner's are. It comes first in
//! `physical_key`, so the keys it makes go where a keyboard's go: Rescue's
//! chord, keyboard hints, the keymap and its shortcuts, the window.
//!
//! The Hyper key itself goes nowhere. Its modifiers (the left Control,
//! Alt and Super, and Shift if chosen) go down only when another key goes
//! down while it is held, just before that key, and come up with the
//! Hyper key. So a Hyper key pressed alone shows apps nothing: Firefox
//! and Electron apps show their menu bar when Alt is tapped alone, and
//! Olo opens the palette when Super is, if the profile says so. Pressed
//! and let go within [`TAP`] with nothing between, it types its tap
//! (Escape, or Caps Lock for Caps Lock).
//!
//! A modifier the person holds as well is counted with the Hyper key's
//! own: it goes down once, and up once both have let go of it. The hold
//! ends with the key that began it, even if the setting changed
//! meanwhile, so nothing is left down.
//!
//! Pure state, tested without a compositor.

use std::time::Instant;

use olo_protocol::shortcuts::{Hyper as Setting, MODIFIER_KEYS};

// (A tap is as quick as the Super key's for the palette.)
use crate::keymap::TAP;

/// The modifiers the Hyper key can hold: the left Control, Alt, Shift and
/// Super, each a bit of `by_hand` and `by_hyper`.
const MODIFIERS: [u32; 4] = [29, 56, 42, 125];

#[derive(Debug, Default)]
pub struct Hyper {
    held: Option<Hold>,
    /// Of [`MODIFIERS`], those the keyboard holds down itself.
    by_hand: u8,
    /// Those the Hyper key holds down.
    by_hyper: u8,
}

/// The Hyper key held now.
#[derive(Debug)]
struct Hold {
    key: u32,
    since: Instant,
    /// What a tap types, as the setting was when it went down.
    tap: Option<u32>,
    /// Its modifiers, as the setting was when it went down.
    modifiers: &'static [u32],
    /// Its modifiers are down: another key went down while it was held.
    pressed: bool,
}

impl Hyper {
    /// `key` from a keyboard (or `PressKeys`), pressed or let go: the keys
    /// to take in its place, in order.
    pub fn feed(&mut self, key: u32, pressed: bool, now: Instant, setting: &Setting) -> Vec<(u32, bool)> {
        let mut out = Vec::new();
        if self.held.as_ref().is_some_and(|h| h.key == key) {
            // (Pressed again while down: a second keyboard's. Ignored.)
            if !pressed && let Some(hold) = self.held.take() {
                if hold.pressed {
                    for &m in hold.modifiers.iter().rev() {
                        self.let_go(m, false, &mut out);
                    }
                } else if now.duration_since(hold.since) < TAP
                    && let Some(tap) = hold.tap
                {
                    out.extend([(tap, true), (tap, false)]);
                }
            }
            return out;
        }
        if pressed && self.held.is_none() && setting.key.code() == Some(key) {
            self.held = Some(Hold { key, since: now, tap: setting.tap_code(), modifiers: setting.modifiers(), pressed: false });
            return out;
        }
        if MODIFIERS.contains(&key) {
            if pressed {
                self.hold_down(key, true, &mut out);
            } else {
                self.let_go(key, true, &mut out);
            }
            return out;
        }
        if pressed
            && !MODIFIER_KEYS.contains(&key)
            && let Some(hold) = self.held.as_mut()
            && !hold.pressed
        {
            hold.pressed = true;
            for &m in hold.modifiers {
                self.hold_down(m, false, &mut out);
            }
        }
        out.push((key, pressed));
        out
    }

    /// Forget everything (`release_every_key`): the keymap and the seat
    /// let go of every key, the Hyper key's modifiers among them.
    pub fn reset(&mut self) {
        *self = Hyper::default();
    }

    fn hold_down(&mut self, key: u32, by_hand: bool, out: &mut Vec<(u32, bool)>) {
        let bit = bit(key);
        if (self.by_hand | self.by_hyper) & bit == 0 {
            out.push((key, true));
        }
        if by_hand {
            self.by_hand |= bit;
        } else {
            self.by_hyper |= bit;
        }
    }

    fn let_go(&mut self, key: u32, by_hand: bool, out: &mut Vec<(u32, bool)>) {
        let bit = bit(key);
        if by_hand {
            self.by_hand &= !bit;
        } else {
            self.by_hyper &= !bit;
        }
        // (A release of a key pressed before Olo was watching goes on too,
        // unless the Hyper key holds it.)
        if (self.by_hand | self.by_hyper) & bit == 0 {
            out.push((key, false));
        }
    }
}

fn bit(modifier: u32) -> u8 {
    MODIFIERS.iter().position(|&m| m == modifier).map_or(0, |i| 1 << i)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use olo_protocol::shortcuts::{HyperKey, HyperTap, KeyboardProfile, Platform};

    use super::*;
    use crate::keymap::{Action, Focus, Keymap, Options, Out};

    const CAPS: u32 = 58;
    const ESC: u32 = 1;
    const H: u32 = 35;
    const L: u32 = 38;
    const CTRL: u32 = 29;
    const ALT: u32 = 56;
    const SHIFT: u32 = 42;
    const SUPER: u32 = 125;

    /// The Hyper key and the keymap after it, as `physical_key` has them.
    struct Rig {
        hyper: Hyper,
        keymap: Keymap,
        setting: Setting,
        profile: KeyboardProfile,
        t: Instant,
    }

    impl Rig {
        fn new(setting: Setting) -> Rig {
            let mut profile = KeyboardProfile::builtin(Platform::Mac);
            profile.hyper = setting;
            let mut keymap = Keymap::default();
            keymap.set_bindings(olo_protocol::shortcuts::bindings(&profile));
            Rig { hyper: Hyper::default(), keymap, setting, profile, t: Instant::now() }
        }

        fn caps(shift: bool, tap: HyperTap) -> Rig {
            Rig::new(Setting { key: HyperKey::CapsLock, shift, tap })
        }

        /// The keys the Hyper key makes of `key`.
        fn keys(&mut self, key: u32, pressed: bool) -> Vec<(u32, bool)> {
            self.t += Duration::from_millis(10);
            self.hyper.feed(key, pressed, self.t, &self.setting)
        }

        /// What comes out of the keymap for them.
        fn feed(&mut self, key: u32, pressed: bool) -> Vec<Out> {
            let opts = Options { palette_on_tap: true, ..Options::from(&olo_protocol::KeyboardSettings { profile: self.profile.clone(), ..Default::default() }) };
            let keys = self.keys(key, pressed);
            keys.into_iter().flat_map(|(k, p)| self.keymap.feed(k, p, self.t, opts, Focus::Other)).collect()
        }
    }

    #[test]
    fn held_its_modifiers_go_down_before_the_next_key_and_up_with_it() {
        let mut r = Rig::caps(false, HyperTap::Nothing);
        assert_eq!(r.keys(CAPS, true), []);
        assert_eq!(r.keys(H, true), [(CTRL, true), (ALT, true), (SUPER, true), (H, true)]);
        assert_eq!(r.keys(H, false), [(H, false)]);
        assert_eq!(r.keys(L, true), [(L, true)]);
        assert_eq!(r.keys(L, false), [(L, false)]);
        assert_eq!(r.keys(CAPS, false), [(SUPER, false), (ALT, false), (CTRL, false)]);
        // With Shift among them.
        let mut r = Rig::caps(true, HyperTap::Nothing);
        r.keys(CAPS, true);
        assert_eq!(r.keys(H, true), [(CTRL, true), (ALT, true), (SHIFT, true), (SUPER, true), (H, true)]);
    }

    #[test]
    fn a_tap_types_its_tap_and_no_modifier() {
        let mut r = Rig::caps(false, HyperTap::Escape);
        r.keys(CAPS, true);
        assert_eq!(r.keys(CAPS, false), [(ESC, true), (ESC, false)]);
        let mut r = Rig::caps(false, HyperTap::Key);
        r.keys(CAPS, true);
        assert_eq!(r.keys(CAPS, false), [(CAPS, true), (CAPS, false)]);
        let mut r = Rig::caps(false, HyperTap::Nothing);
        r.keys(CAPS, true);
        assert_eq!(r.keys(CAPS, false), []);
        // Held past a tap, it changed its mind: nothing.
        let mut r = Rig::caps(false, HyperTap::Escape);
        r.keys(CAPS, true);
        r.t += TAP;
        assert_eq!(r.keys(CAPS, false), []);
        // A modifier key's tap is its own no more, and types nothing.
        let mut r = Rig::new(Setting { key: HyperKey::RightSuper, shift: false, tap: HyperTap::Escape });
        r.keys(126, true);
        assert_eq!(r.keys(126, false), []);
    }

    #[test]
    fn a_modifier_held_as_well_comes_up_once_both_let_go() {
        let mut r = Rig::caps(false, HyperTap::Nothing);
        assert_eq!(r.keys(CTRL, true), [(CTRL, true)]);
        r.keys(CAPS, true);
        assert_eq!(r.keys(H, true), [(ALT, true), (SUPER, true), (H, true)]);
        r.keys(H, false);
        // Control is still the Hyper key's.
        assert_eq!(r.keys(CTRL, false), []);
        assert_eq!(r.keys(CAPS, false), [(SUPER, false), (ALT, false), (CTRL, false)]);
        // And the other way round: the hand's Shift outlasts the Hyper key.
        let mut r = Rig::caps(true, HyperTap::Nothing);
        r.keys(CAPS, true);
        r.keys(H, true);
        assert_eq!(r.keys(SHIFT, true), []);
        assert_eq!(r.keys(CAPS, false), [(SUPER, false), (ALT, false), (CTRL, false)]);
        assert_eq!(r.keys(SHIFT, false), [(SHIFT, false)]);
    }

    #[test]
    fn a_hold_ends_with_its_key_after_the_setting_changed() {
        let mut r = Rig::caps(false, HyperTap::Nothing);
        r.keys(CAPS, true);
        r.keys(H, true);
        r.setting = Setting::default();
        assert_eq!(r.keys(CAPS, false), [(SUPER, false), (ALT, false), (CTRL, false)]);
        // With no Hyper key, Caps Lock is a key like any other.
        assert_eq!(r.keys(CAPS, true), [(CAPS, true)]);
    }

    #[test]
    fn hyper_and_a_key_run_the_shortcut_of_the_keys() {
        let focus_left = Out::Action(Action::Shortcut(olo_protocol::Shortcut::Focus(olo_protocol::Dir::Left)));
        let swap_left = Out::Action(Action::Shortcut(olo_protocol::Shortcut::Swap(olo_protocol::Dir::Left)));
        let mut r = Rig::caps(false, HyperTap::Nothing);
        r.feed(CAPS, true);
        assert!(r.feed(H, true).contains(&focus_left));
        r.feed(H, false);
        r.feed(SHIFT, true);
        assert!(r.feed(H, true).contains(&swap_left));
        let mut r = Rig::caps(true, HyperTap::Nothing);
        r.feed(CAPS, true);
        assert!(r.feed(H, true).contains(&swap_left));
    }

    #[test]
    fn an_unbound_key_reaches_the_window_with_its_modifiers_and_a_tap_with_none() {
        let mut r = Rig::caps(false, HyperTap::Escape);
        let q = 16;
        // Nothing at all for the Hyper key, nor the palette for Super.
        assert_eq!(r.feed(CAPS, true), []);
        assert_eq!(r.feed(CAPS, false), [Out::Key(ESC, true), Out::Key(ESC, false)]);
        r.feed(CAPS, true);
        let down: Vec<Out> = r.feed(q, true);
        // Ctrl, Alt, the command key's Ctrl (the Mac's ⌘), then Q.
        assert!(down.contains(&Out::Key(CTRL, true)) && down.contains(&Out::Key(ALT, true)) && down.contains(&Out::Key(97, true)));
        assert_eq!(down.last(), Some(&Out::Key(q, true)));
        r.feed(q, false);
        let up = r.feed(CAPS, false);
        assert!(!up.contains(&Out::Action(Action::Palette)) && up.contains(&Out::Key(CTRL, false)) && up.contains(&Out::Key(97, false)));
    }
}
