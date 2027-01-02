//! Olo Rescue (`olo_protocol::rescue`): Ctrl+Shift+Super and Delete (or
//! Backspace, a Mac's delete), from anywhere. The chord is read here, on
//! the input thread (app_server's main thread, the compositor's priority),
//! from the keys' physical codes before anything else sees them: before
//! the keymap and its profile (so no remapping, broken or not, hides
//! it), shortcuts other programs took, keyboard hints, the overview, a
//! layer surface that takes every key, or the window with the keyboard.
//!
//! Rescue then, for as long as it lasts:
//!
//! * every window is put away: each display shows a workspace of its
//!   own past the person's (`Rescue::workspace`), and only Rescue's own
//!   layer surfaces are drawn or reached (no Deskbar, desktop, banners,
//!   or a full-screen window, `shows_layer`, `active`);
//! * app_server runs on safe settings (`safe`): each display on its own
//!   at its preferred mode and the scale Olo picks, unrotated, unmirrored,
//!   no VRR, HDR or Vivid colours; night light off, no wallpaper, the
//!   built-in display the main one, a screen too dim to see brightened;
//!   the keyboard's layout and profile kept, its other settings (repeat,
//!   xkb options) and the pointer's as they come; no screen saver;
//! * the person's own settings are what clients read and change
//!   (`told_settings`; `SetSettings` and `ConfigureOutput` change them),
//!   saved as they change, so Preferences shows and fixes what broke,
//!   and they come back, applied, as Rescue ends;
//! * olo-rescue (apps/rescue) covers the displays: a terminal of its
//!   own, the processes, Preferences, and Leave Rescue.
//!
//! Locked, the chord changes the displays (a lock screen must be seen to
//! be unlocked) and olo-rescue comes once the screen is unlocked: Rescue
//! is no way past the lock. Pressed in Rescue, it brings olo-rescue back
//! if it had gone, or once the one before has ended. An app_server
//! restarted in place stays in Rescue (handover.rs), and one started with
//! `OLO_RESCUE` set starts in it.

use std::{
    collections::HashMap,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::Child,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use olo_protocol::{
    DisplaySettings, KeyboardSettings, NightLightMode, Settings, Shortcut,
    rescue::{BACKSPACE, DELETE, NAMESPACE},
};
use olo_sync::Mutex;
use smithay::{
    desktop::LayerSurface,
    output::Output,
    reexports::calloop::{Interest, Mode, PostAction, Readiness, RegistrationToken, generic::Generic},
};
use tracing::{info, warn};

use crate::{
    desktop::display_key,
    keymap::Action,
    state::{AnvilState, Backend},
};

/// Rescue is on (for what draws and finds surfaces, which has no state).
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// olo-rescue, until it has ended and [`rescue_app_is_there`] has waited for
/// it: its number is its own that long.
static CHILD: Mutex<Option<Child>> = Mutex::new(None);
/// Keep the child's PID reserved until the fallback worker has finished using it.
static WAITING_FOR_EXIT: AtomicBool = AtomicBool::new(false);
/// app_server was started with `OLO_RESCUE` set (main.rs).
static START: AtomicBool = AtomicBool::new(false);

/// Start in Rescue (main.rs, from `OLO_RESCUE`).
pub fn start_in_rescue() {
    START.store(true, Ordering::Relaxed);
}

pub fn starts_in_rescue() -> bool {
    START.load(Ordering::Relaxed)
}

/// A screen this dim or dimmer (0–1) is brightened in Rescue.
const TOO_DIM: f32 = 0.25;
const BRIGHTENED: f32 = 0.6;

/// Rescue is on.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// A display `w`×`h` pixels' scale in Rescue: the largest of Olo's
/// usual ones that leaves it at least 1280×800 points, the smallest
/// screen Olo's windows are made for (2× on a 2560×1600 or larger
/// panel, 1× on a 1920×1080 monitor).
pub fn safe_scale(w: i32, h: i32) -> f64 {
    let (w, h) = (w.max(h) as f64, w.min(h) as f64);
    [2.0, 1.5].into_iter().find(|s| w / s >= 1280.0 && h / s >= 800.0).unwrap_or(1.0)
}

/// Whether `layer` is drawn and takes the pointer and keyboard now: any
/// is, but in Rescue only Rescue's own.
pub fn shows_layer(layer: &LayerSurface) -> bool {
    !active() || layer.namespace() == NAMESPACE
}

/// The keys' evdev codes.
const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_RIGHTSHIFT: u32 = 54;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

/// The modifiers held, physically, each of its own bit.
fn bit(key: u32) -> Option<u8> {
    Some(match key {
        KEY_LEFTCTRL => 1,
        KEY_RIGHTCTRL => 2,
        KEY_LEFTSHIFT => 4,
        KEY_RIGHTSHIFT => 8,
        KEY_LEFTMETA => 16,
        KEY_RIGHTMETA => 32,
        _ => return None,
    })
}

/// What a key is to the chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fed {
    /// Nothing: on to the rest.
    Pass,
    /// The chord's Delete going up: nobody sees it.
    Swallow,
    /// The chord: Rescue (and nobody sees the Delete).
    Rescue,
}

/// The chord, followed from the keys' physical codes.
#[derive(Debug, Default)]
pub struct Chord {
    held: u8,
    /// The chord's Delete (or Backspace), still down.
    swallowing: Option<u32>,
}

impl Chord {
    pub fn feed(&mut self, key: u32, pressed: bool) -> Fed {
        if let Some(b) = bit(key) {
            if pressed {
                self.held |= b;
            } else {
                self.held &= !b;
            }
            return Fed::Pass;
        }
        if !pressed && self.swallowing == Some(key) {
            self.swallowing = None;
            return Fed::Swallow;
        }
        let all = self.held & 3 != 0 && self.held & 12 != 0 && self.held & 48 != 0;
        if pressed && all && matches!(key, DELETE | BACKSPACE) {
            self.swallowing = Some(key);
            return Fed::Rescue;
        }
        Fed::Pass
    }

    /// Every key up (the session given back after another took the
    /// seat: what was held then isn't now).
    pub fn reset(&mut self) {
        *self = Chord::default();
    }
}

/// What a keymap action becomes in Rescue: none of what would leave its
/// workspace (another workspace, the overview, Show Desktop, hiding) or
/// open what it doesn't show (the palette, keyboard hints, the emoji
/// picker, Find, a screenshot's selection); switching apps among
/// Rescue's own.
pub fn in_rescue(action: Action) -> Option<Action> {
    use Shortcut as S;
    Some(match action {
        Action::NextApp { back, .. } => Action::NextApp { back, all: false },
        Action::NextWindow { .. } | Action::SwitchDone | Action::SwitchMove { .. } | Action::SwitchPick(_) | Action::SwitchCancel => action,
        // (A group of shortcuts begun: what's picked from it is judged
        // as any shortcut is, when it comes.)
        Action::ChordBegun(_) | Action::ChordEnded | Action::AppCommand(_) => action,
        Action::Palette | Action::Hints | Action::HintsAhead => return None,
        Action::Shortcut(s) => match s {
            S::Overview
            | S::AppOverview
            | S::Palette
            | S::QuickTerminal
            | S::EmojiPicker
            | S::Find
            | S::NextWorkspace
            | S::PreviousWorkspace
            | S::Workspace(_)
            | S::WindowToNextWorkspace
            | S::WindowToPreviousWorkspace
            | S::WindowToWorkspace(_)
            | S::ShowDesktop
            | S::ToggleDeskbar
            | S::Hide
            | S::HideApp
            | S::RestoreOrHide
            | S::ScreenshotRegion
            | S::ScreenshotWindow
            | S::ScreenshotApp => return None,
            S::SwitchApps => Action::Shortcut(S::SwitchAppsHere),
            _ => action,
        },
    })
}

/// The settings Rescue runs on, from the person's `real` ones: what can
/// leave a screen dark, garbled or unreadable, or the keyboard or
/// pointer unusable, as Olo comes; the rest (the look, the keyboard's
/// layout and profile, so it types and its shortcuts are where the hands
/// know them) kept. `main`: the display Rescue shows on; `workspace`:
/// Rescue's own (one past the person's).
pub fn safe(real: &Settings, main: Option<String>, scales: &[(String, f64)], workspace: u32) -> Settings {
    let d = Settings::default();
    let mut s = real.clone();
    // Each display on its own, at its preferred mode (udev and
    // `enter_rescue`) and the scale Olo picks, unrotated, no VRR, HDR or
    // Vivid; brightness is kept as it is (`set_settings`).
    // (And the displays modeset at a restart, as ever: `keep_modes` off.)
    s.display = DisplaySettings { scale: d.display.scale, main, outputs: Default::default(), keep_modes: false, fits_new: real.display.fits_new };
    for (key, scale) in scales {
        s.display.outputs.entry(key.clone()).or_default().scale = Some(*scale);
    }
    s.appearance.night_light.mode = NightLightMode::Off;
    s.wallpaper = None;
    let k = &real.keyboard;
    let mut terminal_apps = k.terminal_apps.clone();
    // Its terminal's ⌃C is the shell's, ⌘C copies.
    terminal_apps.push(olo_protocol::rescue::APP_ID.into());
    s.keyboard = KeyboardSettings {
        layout: k.layout.clone(),
        variant: k.variant.clone(),
        profile: k.profile.clone(),
        profiles: k.profiles.clone(),
        swap_alt_super: k.swap_alt_super.clone(),
        terminal_apps,
        browser_apps: k.browser_apps.clone(),
        ..d.keyboard
    };
    s.touchpad = d.touchpad;
    s.mouse_speed = d.mouse_speed;
    s.mice = d.mice;
    s.focus_follows_mouse = d.focus_follows_mouse;
    s.tiling.default_mode = d.tiling.default_mode;
    s.tiling.modes.retain(|m| m.workspace != workspace);
    s.workspace_count = workspace + 1;
    s.screen_saver.enabled = false;
    s
}

/// Rescue, while it's on.
#[derive(Debug)]
pub struct Rescue {
    /// The person's own settings: what clients read and change meanwhile
    /// (saved as they change), and what comes back.
    pub real: Settings,
    /// Rescue's workspace, one past the person's.
    pub workspace: u32,
    /// The workspace each display showed, by its key.
    pub(crate) before: HashMap<String, u32>,
    /// The saved modes before Rescue, in case the driver rejects a change.
    pub(crate) modes: HashMap<String, olo_protocol::Mode>,
    pub since: Instant,
    /// olo-rescue was wanted while the one before was still there, and
    /// starts once that has ended.
    again: bool,
}

impl Rescue {
    pub(crate) fn new(real: Settings, workspace: u32, before: HashMap<String, u32>) -> Self {
        let modes = real.display.outputs.iter().filter_map(|(key, entry)| Some((key.clone(), entry.mode.clone()?))).collect();
        Self { real, workspace, before, modes, since: Instant::now(), again: false }
    }
}

impl<B: Backend + 'static> AnvilState<B> {
    /// The chord: Rescue, or (in it) olo-rescue back if it had gone.
    pub fn rescue_chord(&mut self) {
        info!("the Rescue keys");
        if self.rescue.is_some() {
            if !self.lock.locked() {
                self.start_rescue_app();
            }
            return;
        }
        self.enter_rescue();
    }

    pub fn enter_rescue(&mut self) {
        self.enter_rescue_from(None);
    }

    /// Into Rescue, with the workspace each display showed before it
    /// (`before`: as the app_server before this one had it), or as they
    /// are now.
    pub fn enter_rescue_from(&mut self, before: Option<HashMap<String, u32>>) {
        if self.rescue.is_some() {
            return;
        }
        let t = Instant::now();
        // (A swipe going on is called off, a window's too: its fingers do
        // nothing more in Rescue.)
        self.swipe_interrupted();
        if self.overview.is_some() {
            self.close_overview(None);
        }
        self.hints.close();
        // (A held letter's accents too, and the keys they took: `accents`.)
        self.accents_reset();
        // (The first key typed in Rescue would be Preferences' new shortcut.)
        self.cancel_shortcut_recording();
        let real = self.settings.clone();
        let workspace = real.workspace_count.max(1);
        let shown: Vec<Output> = self.space.outputs().cloned().collect();
        let before = before.unwrap_or_else(|| shown.iter().map(|o| (display_key(o), self.showing(o))).collect());
        // On the built-in display, if there's one.
        let main = shown.iter().find(|o| crate::power::is_internal(&o.name())).or(shown.first()).map(display_key);
        // Every display lights in Rescue (each on its own, none switched
        // off or mirroring: `safe`), so each has its preferred mode first,
        // and the scale for it: one switched off with an odd mode saved
        // too.
        let lighting: Vec<Output> = self.space.outputs().chain(self.mirrors.iter()).cloned().collect();
        for o in &lighting {
            self.set_rescue_mode(o, None);
        }
        let scales: Vec<(String, f64)> = lighting.iter().filter_map(|o| Some((display_key(o), o.current_mode().map(|m| safe_scale(m.size.w, m.size.h))?))).collect();
        self.apply_settings(safe(&real, main, &scales, workspace));
        // A display that lit only now (switched off, or mirroring, until
        // Rescue's settings) joined the desktop after the others had
        // their scale: Rescue's for it too.
        let lit: Vec<Output> = self.space.outputs().filter(|o| !shown.contains(o)).cloned().collect();
        for o in &lit {
            self.apply_output_settings(o);
        }
        if !lit.is_empty() {
            let pointer = self.pointer.current_location();
            crate::shell::fixup_positions(&mut self.space, &self.settings.display, pointer);
        }
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for o in &outputs {
            // Every window put away: a workspace of nothing.
            self.switch_workspace_then(o, workspace, crate::desktop::WorkspaceSwitch::EnterRescue);
            self.set_safe_color(o);
        }
        ACTIVE.store(true, Ordering::Relaxed);
        // A trial resolution cannot be the fallback if the driver
        // refuses a change after Rescue or a reload.
        let mut rescue = Rescue::new(real, workspace, before);
        self.settings_writer.rescue_modes(&mut rescue.modes);
        self.rescue = Some(rescue);
        self.keyboard_capture_soon();
        // (Now that Rescue is on: its keys are Olo's own, not the person's commands.)
        self.bind_shortcuts();
        self.brighten_for_rescue();
        self.tell_workspaces();
        self.power_changed();
        self.ipc.broadcast(olo_protocol::Event::OutputsChanged { outputs: self.output_infos() });
        // (Its displays' modes and scales: where windows go there too.)
        self.tell_usable_areas();
        self.backend_data.wake(None);
        if !self.lock.locked() {
            self.start_rescue_app();
        }
        info!(took_ms = t.elapsed().as_secs_f64() * 1e3, displays = outputs.len(), "Olo Rescue");
    }

    pub fn leave_rescue(&mut self) {
        let Some(mut r) = self.rescue.take() else { return };
        self.keyboard_capture_soon();
        ACTIVE.store(false, Ordering::Relaxed);
        stop_rescue_app();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let last = r.real.workspace_count.max(1) - 1;
        for o in &outputs {
            let back = r.before.get(&display_key(o)).copied().unwrap_or(0).min(last);
            // What was opened in Rescue goes along, onto the workspace the
            // display showed.
            let here: Vec<_> = self.space.elements().filter(|w| self.window_output(w).as_ref() == Some(o) && !w.meta().pip.get()).cloned().collect();
            for w in &here {
                self.move_to_workspace(w, back);
            }
            self.switch_workspace_on(o, back);
        }
        // apply_settings lays out windows and configures lock surfaces.
        // Restore every mode first so both get the final size.
        // A panel hidden by the lid keeps its saved rate. For a visible
        // panel, apply Saver to the live mode even if the restore fails.
        let mut reselect_panel = self.power.capped_panel().is_none();
        for o in &outputs {
            let (key, name) = (display_key(o), o.name());
            let saved = r.real.display.config(&key, &name).unwrap_or_default();
            let previous = r.modes.get(&key).or_else(|| r.modes.get(&name));
            let waiting = crate::desktop::waiting_mode(o);
            let chosen = waiting.as_ref().or(saved.mode.as_ref());
            if !self.set_rescue_mode(o, chosen) && chosen != previous {
                // A new choice gets its first real test here. Keep the old
                // preference even if memory is too tight to apply it now.
                self.set_rescue_mode(o, previous);
                crate::desktop::forget_mode_choice(o);
                if waiting.is_none() {
                    r.real.display.config_mut(&key, &name).mode = previous.cloned();
                }
            }
            // The first OutputsChanged can come from Battery Saver
            // while the settings are applied. Include the restored white.
            if let Err(e) = self.apply_display_color(o, &saved) {
                warn!(output = o.name(), "colors: {e}");
            }
            reselect_panel |= self.power.capped_panel() == Some(name.as_str());
        }
        self.apply_settings_with_modes(r.real, reselect_panel);
        for o in &outputs {
            if self.settings.display.config(&display_key(o), &o.name()).and_then(|c| c.vrr) == Some(true)
                && let Err(e) = self.backend_data.set_vrr(o, true)
            {
                warn!(output = o.name(), "VRR: {e}");
            }
        }
        // (With the brightness Rescue left.)
        self.settings_writer.save(&self.settings);
        self.tell_workspaces();
        self.power_changed();
        self.ipc.broadcast(olo_protocol::Event::SettingsChanged { settings: self.told_settings() });
        self.ipc.broadcast(olo_protocol::Event::OutputsChanged { outputs: self.output_infos() });
        self.tell_usable_areas();
        self.backend_data.wake(None);
        info!(secs = r.since.elapsed().as_secs(), "left Olo Rescue");
    }

    /// `o` at `mode` (None: its preferred one), if it isn't already.
    fn set_rescue_mode(&mut self, o: &Output, mode: Option<&olo_protocol::Mode>) -> bool {
        let want = match mode {
            Some(m) => smithay::output::Mode { size: (m.width, m.height).into(), refresh: m.refresh },
            None => match o.preferred_mode() {
                Some(m) => m,
                None => return false,
            },
        };
        if o.current_mode() == Some(want) {
            return true;
        }
        if !self.backend_data.supports_mode(o, want) {
            return false;
        }
        if let Err(e) = self.backend_data.set_mode(o, want) {
            warn!(output = o.name(), "could not set the display mode: {e}");
            return false;
        }
        self.backend_data.reset_buffers(o);
        true
    }

    /// `o` in SDR, Accurate, without VRR (the safe settings have no
    /// colours of their own: `apply_color` reads them so).
    fn set_safe_color(&mut self, o: &Output) {
        if let Err(e) = self.apply_color(o) {
            warn!(output = o.name(), "colors: {e}");
        }
        if self.backend_data.vrr(o) == Some(true)
            && let Err(e) = self.backend_data.set_vrr(o, false)
        {
            warn!(output = o.name(), "VRR: {e}");
        }
    }

    /// A screen too dim to see, brightened (kept so after Rescue too).
    fn brighten_for_rescue(&mut self) {
        if self.power.brightness.is_some_and(|b| b <= TOO_DIM) {
            self.set_brightness(BRIGHTENED);
        }
        let names: Vec<String> = self.space.outputs().map(|o| o.name()).filter(|n| !self.power.default_panel(n)).collect();
        for n in names {
            if self.power.display_brightness(&n).is_some_and(|b| b <= TOO_DIM)
                && let Err(e) = self.set_output_brightness(&n, BRIGHTENED)
            {
                warn!(output = n, "brightness: {e}");
            }
        }
    }

    /// Start olo-rescue, unless it's running: one that Rescue ended as it
    /// was left can take seconds to go, and the next starts then. It asks
    /// rtkit for Rescue's priority itself as it starts (`RESCUE_NICE`),
    /// before its threads.
    pub fn start_rescue_app(&mut self) {
        // Tests may start only the private stand-in.
        #[cfg(test)]
        let Some(mut cmd) = tests::command() else { return };
        let there = rescue_app_is_there();
        if let Some(r) = &mut self.rescue {
            r.again = there;
        }
        if there {
            return;
        }
        let program = olo_protocol::rescue::PROGRAM;
        #[cfg(not(test))]
        let mut cmd = {
            let Some(path) = olo_xdg::find_program(program) else {
                warn!(program, "not installed: Rescue has its safe settings, and nothing to show");
                return;
            };
            std::process::Command::new(path)
        };
        crate::realtime::start_off_kept(&mut cmd);
        if let Some(socket) = &self.socket_name {
            cmd.env("WAYLAND_DISPLAY", socket);
        }
        match cmd.spawn() {
            Ok(child) => {
                info!(pid = child.id(), "olo-rescue started");
                #[cfg(not(test))]
                let end = rustix::process::pidfd_open(rustix::process::Pid::from_child(&child), rustix::process::PidfdFlags::empty());
                #[cfg(test)]
                let end = tests::exit_fd();
                if let Err(e) = end.map_err(|e| e.to_string()).and_then(|end| self.watch_rescue_end(end)) {
                    warn!("cannot watch the olo-rescue pidfd: {e}");
                    if let Err(e) = self.watch_rescue_on_worker(child.id()) {
                        // Leave can still stop the child. The next chord checks for its exit.
                        warn!("cannot watch olo-rescue on a worker: {e}");
                    }
                }
                *CHILD.lock().unwrap() = Some(child);
            }
            Err(e) => warn!(program, %e, "could not start"),
        }
    }

    fn watch_rescue_end(&self, end: OwnedFd) -> Result<RegistrationToken, String> {
        let ended = |_: Readiness, _: &mut _, state: &mut Self| {
            state.rescue_app_ended();
            Ok(PostAction::Remove)
        };
        self.handle.insert_source(Generic::new(end, Interest::READ, Mode::Level), ended).map_err(|e| e.to_string())
    }

    fn watch_rescue_on_worker(&self, pid: u32) -> Result<(), String> {
        let (end, wake) = UnixStream::pair().map_err(|e| e.to_string())?;
        let token = self.watch_rescue_end(end.into())?;
        WAITING_FOR_EXIT.store(true, Ordering::Release);
        if let Err(e) = wait_for_rescue(pid, wake) {
            WAITING_FOR_EXIT.store(false, Ordering::Release);
            self.handle.remove(token);
            return Err(e.to_string());
        }
        Ok(())
    }

    /// The next olo-rescue, where it was wanted while this one was still
    /// there. (Locked, it comes as the screen is unlocked. One that ends by
    /// itself is back with the keys, not over and over.)
    fn rescue_app_ended(&mut self) {
        if !rescue_app_is_there() && !self.lock.locked() && self.rescue.as_ref().is_some_and(|r| r.again) {
            self.start_rescue_app();
        }
    }

    /// The settings clients are told and read: the person's own, in
    /// Rescue too, with the look as it is now (what's worked out of it).
    pub fn told_settings(&self) -> Settings {
        let mut told = match &self.rescue {
            None => self.settings.clone(),
            Some(r) => {
                let mut s = r.real.clone();
                s.appearance.effective_theme = self.settings.appearance.effective_theme;
                s.appearance.night_light_active = self.settings.appearance.night_light_active;
                s.keyboard.command_keys = self.settings.keyboard.command_keys.clone();
                s
            }
        };
        // (The Always private list written out, Olo's own too: a client
        // that sends back what it was told, Preferences' Revert, sends
        // that list, where a list left out keeps the one app_server has.)
        told.always_private = Some(told.always_private_apps());
        told
    }

    /// The person's settings saved (in Rescue, their own, not Rescue's)
    /// and told.
    pub fn settings_changed(&mut self) {
        self.settings_writer.save(self.rescue.as_ref().map_or(&self.settings, |r| &r.real));
        self.ipc.broadcast(olo_protocol::Event::SettingsChanged { settings: self.told_settings() });
    }
}

/// Wait without reaping so Leave can still signal the child safely. Closing
/// the socket wakes the event loop, which owns both the signal and the wait.
fn wait_for_rescue(pid: u32, wake: UnixStream) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::FAIL.get() == Some(tests::Failure::Worker) {
        return Err(std::io::Error::from_raw_os_error(libc::EAGAIN));
    }
    std::thread::Builder::new().name("rescue-exit".into()).spawn(move || {
        loop {
            let mut info = std::mem::MaybeUninit::uninit();
            // SAFETY: waitid fills info. WNOWAIT leaves the child in CHILD.
            if unsafe { libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), libc::WEXITED | libc::WNOWAIT) } == 0 {
                break;
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                warn!("cannot wait for olo-rescue: {e}");
                break;
            }
        }
        WAITING_FOR_EXIT.store(false, Ordering::Release);
        drop(wake);
    })?;
    Ok(())
}

/// Only the event loop reaps olo-rescue, under the same lock as stop_rescue_app.
fn rescue_app_is_there() -> bool {
    let mut child = CHILD.lock().unwrap();
    let Some(running) = child.as_mut() else { return false };
    if WAITING_FOR_EXIT.load(Ordering::Acquire) {
        return true;
    }
    let status = running.try_wait();
    match &status {
        Ok(None) => return true,
        Err(e) if e.raw_os_error() != Some(libc::ECHILD) => {
            warn!("cannot check olo-rescue: {e}");
            return true;
        }
        _ => {}
    }
    info!(pid = running.id(), ?status, "olo-rescue ended");
    *child = None;
    false
}

/// olo-rescue asked to go (Rescue over).
fn stop_rescue_app() {
    if let Some(child) = &*CHILD.lock().unwrap() {
        // SAFETY: a signal to our own child, not waited for yet.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, PartialEq)]
    pub(super) enum Failure {
        Pidfd,
        Registration,
        Worker,
    }

    thread_local! {
        pub(super) static FAIL: std::cell::Cell<Option<Failure>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn command() -> Option<std::process::Command> {
        use std::process::{Command, Stdio};
        FAIL.get()?;
        let mut cmd = Command::new("/bin/cat");
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        Some(cmd)
    }

    pub(super) fn exit_fd() -> rustix::io::Result<std::os::fd::OwnedFd> {
        if FAIL.get() == Some(Failure::Registration) {
            // epoll refuses to register this descriptor.
            Ok(std::fs::File::open("/dev/null").unwrap().into())
        } else {
            Err(rustix::io::Errno::PERM)
        }
    }

    #[cfg(feature = "udev")]
    #[test]
    fn reverting_a_preview_in_rescue_restores_the_choice_used_on_exit() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{ModePreview, OutputConfig};
        isolated("rescue::tests::reverting_a_preview_in_rescue_restores_the_choice_used_on_exit", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            rig.state.lock_screen();
            rig.state.rescue_chord();
            rig.state.backend_data.allow_resolution_change = true;
            let panel = rig.panels[0].clone();
            let safe = panel.current_mode().unwrap();
            let saved = smithay::output::Mode { size: (1744, 972).into(), refresh: 60_000 };
            let trial = smithay::output::Mode { size: (1280, 800).into(), refresh: 60_000 };
            let config = |m: smithay::output::Mode| OutputConfig { mode: Some(olo_protocol::Mode { width: m.size.w, height: m.size.h, refresh: m.refresh }), ..Default::default() };
            panel.add_mode(saved);
            panel.add_mode(trial);
            let question = |revert| Some(ModePreview { id: [11; 16], revert });
            rig.state.configure_output("DSI-1", config(saved)).unwrap();
            let (prefs, _peer) = crate::ipc::Conn::test_pair();
            let attachment = rig.state.output_infos().into_iter().find(|o| o.name == "DSI-1").unwrap().attachment.unwrap();
            let edit = |mode, revert, refresh_only| olo_protocol::OutputEdit::Configure { config: config(mode), preview: question(revert), refresh_only, source: None };
            rig.state.edit_output("DSI-1", attachment, edit(trial, false, false), &prefs).unwrap();
            // The refresh menu uses the resolution shown in Rescue, not
            // the safe mode on screen.
            let faster = smithay::output::Mode { refresh: 120_000, ..trial };
            panel.add_mode(faster);
            let rate = |mode| edit(mode, false, true);
            rig.state.edit_output("DSI-1", attachment, rate(faster), &prefs).unwrap();
            assert!(rig.state.edit_output("DSI-1", attachment, rate(safe), &prefs).is_err());
            assert_eq!(panel.current_mode(), Some(safe));
            assert_eq!(rig.state.output_infos().into_iter().find(|o| o.name == "DSI-1").unwrap().current_mode, config(faster).mode);
            crate::test_panels::settled();
            assert_eq!(crate::desktop::load_settings().display.config(&display_key(&panel), "DSI-1").unwrap().mode, config(saved).mode);
            rig.state.edit_output("DSI-1", attachment, edit(safe, true, false), &prefs).unwrap();
            assert_eq!(panel.current_mode(), Some(safe));

            // A dock can report its monitor's name after the choice. Until
            // then the new size is on the connector, away from the old profile.
            let monitor = rig.attach_as("DP-1", 1920, 1200, ("Studio", "Panel", "17"));
            for mode in [saved, trial, faster] {
                monitor.add_mode(mode);
            }
            rig.state.configure_output("DP-1", config(saved)).unwrap();
            crate::desktop::guess_monitor(&monitor);
            let dock = rig.state.output_infos().into_iter().find(|o| o.name == "DP-1").unwrap().attachment.unwrap();
            rig.state.edit_output("DP-1", dock, edit(trial, false, false), &prefs).unwrap();
            let shown = rig.state.output_infos().into_iter().find(|o| o.name == "DP-1").unwrap();
            assert_eq!(shown.current_mode, config(trial).mode);
            assert!(rig.state.edit_output("DP-1", dock, rate(saved), &prefs).is_err());
            rig.state.edit_output("DP-1", dock, rate(faster), &prefs).unwrap();
            assert_eq!(rig.state.output_infos().into_iter().find(|o| o.name == "DP-1").unwrap().current_mode, config(faster).mode);
            rig.state.ipc_closed(&prefs);
            assert_eq!(rig.state.output_infos().into_iter().find(|o| o.name == "DP-1").unwrap().current_mode, config(saved).mode);
            rig.detach("DP-1");
            rig.state.leave_rescue();
            assert_eq!(panel.current_mode(), Some(saved));
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn leaving_rescue_while_locked_announces_the_restored_mode_first() {
        first_mode_after_rescue("rescue::tests::leaving_rescue_while_locked_announces_the_restored_mode_first", false);
    }

    #[cfg(feature = "udev")]
    #[test]
    fn leaving_rescue_with_saver_announces_the_final_scale_and_capped_rate() {
        first_mode_after_rescue("rescue::tests::leaving_rescue_with_saver_announces_the_final_scale_and_capped_rate", true);
    }

    #[cfg(feature = "udev")]
    fn first_mode_after_rescue(case: &str, limit_refresh: bool) {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{
            Event, EventKind, Mode, OutputConfig, Reply, Request,
            power_mode::{Mode as PowerMode, Modes, State},
        };
        use std::io::{BufRead, BufReader};

        isolated(case, || {
            let mut rig = Rig::start();
            let modes = Modes { active: PowerMode::PowerSaver, available: PowerMode::ALL.to_vec(), degraded: None, drivers: vec![] };
            rig.state.apply_power_policy(State { modes: Some(modes), ..Default::default() });
            crate::color::init(&rig.panels[0], Default::default(), false);
            let _locker = rig.locker();
            rig.state.lock_screen();
            rig.state.rescue_chord();
            rig.state.backend_data.allow_resolution_change = true;
            let fast = smithay::output::Mode { size: (1744, 972).into(), refresh: 120_000 };
            rig.panels[0].add_mode(fast);
            rig.panels[0].add_mode(smithay::output::Mode { refresh: 60_000, ..fast });
            let mode = Mode { width: 1744, height: 972, refresh: 120_000 };
            let config = OutputConfig { mode: Some(mode.clone()), scale: Some(1.5), rotation: Some(90), sdr_nits: Some(272.), ..Default::default() };
            rig.state.configure_output("DSI-1", config).unwrap();

            let (watcher, peer) = crate::ipc::Conn::test_pair();
            let mut settings = rig.state.told_settings();
            settings.power.choose(PowerMode::PowerSaver, |c| c.limit_refresh = Some(limit_refresh));
            assert_eq!(rig.state.handle_ipc(Request::SetSettings { settings }, &watcher), Some(Reply::Ok));
            rig.state.ipc.subscribe(&watcher, Some(vec![EventKind::Outputs]));
            rig.state.leave_rescue();
            peer.set_nonblocking(true).unwrap();
            let first = BufReader::new(peer).lines().next().unwrap().unwrap();
            let Reply::Event { event: Event::OutputsChanged { outputs } } = serde_json::from_str(&first).unwrap() else { panic!("expected the displays") };
            let panel = outputs.iter().find(|o| o.name == "DSI-1").unwrap();
            let expected = if limit_refresh { Mode { refresh: 60_000, ..mode } } else { mode };
            assert_eq!((panel.current_mode.as_ref(), panel.scale, panel.rotation), (Some(&expected), 1.5, 90));
            assert_eq!(panel.sdr_nits, 272.);
            let saved = rig.state.told_settings().display.config(&display_key(&rig.panels[0]), "DSI-1").unwrap();
            assert_eq!(saved.sdr_nits, Some(272.));
            rig.state.apply_power_policy(State::default());
            assert_eq!(rig.panels[0].current_mode(), Some(fast));
        });
    }

    #[cfg(feature = "udev")]
    mod watcher {
        use super::*;
        use crate::test_panels::{HANG_GUARD, Rig, isolated, ready};
        use rustix::process::{Pid, WaitOptions, waitpid};
        use smithay::wayland::session_lock::SessionLockHandler;
        use std::{
            io::{Read, Write},
            os::fd::AsRawFd,
        };

        struct Cleanup;

        impl Drop for Cleanup {
            fn drop(&mut self) {
                FAIL.set(None);
                let child = CHILD.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(mut child) = child {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        fn responsive() -> Pid {
            let pipes = CHILD.lock().unwrap().as_mut().map(|c| (Pid::from_child(c), c.stdin.take(), c.stdout.take()));
            let (pid, Some(mut input), Some(mut output)) = pipes.expect("Rescue lost its window") else { panic!("expected a new Rescue child") };
            input.write_all(b"r").unwrap();
            assert!(ready(output.as_raw_fd(), HANG_GUARD.as_millis() as i32));
            let mut reply = [0];
            output.read_exact(&mut reply).unwrap();
            assert_eq!(reply, *b"r");
            CHILD.lock().unwrap().as_mut().unwrap().stdin = Some(input);
            pid
        }

        fn reaped(pid: Pid) {
            assert!(matches!(waitpid(Some(pid), WaitOptions::NOHANG), Err(rustix::io::Errno::CHILD)));
        }

        fn exercise(case: &str, failure: Failure) {
            isolated(case, || {
                let mut rig = Rig::start();
                let _cleanup = Cleanup;
                FAIL.set(Some(failure));
                rig.state.rescue_chord();
                let first = responsive();
                assert!(WAITING_FOR_EXIT.load(Ordering::Acquire));
                // Request another window before the first exits normally.
                rig.state.rescue_chord();
                assert!(rig.state.rescue.as_ref().unwrap().again);
                drop(CHILD.lock().unwrap().as_mut().unwrap().stdin.take());
                rig.until("no replacement after exit", |_| CHILD.lock().unwrap().as_ref().is_some_and(|c| Pid::from_child(c) != first));
                reaped(first);
                let next = responsive();
                rig.state.leave_rescue();
                rig.state.rescue_chord();
                rig.until("Rescue did not return after Leave", |_| CHILD.lock().unwrap().as_ref().is_some_and(|c| Pid::from_child(c) != next));
                reaped(next);
                let back = responsive();
                rig.state.leave_rescue();
                rig.until("Leave did not reap Rescue", |_| CHILD.lock().unwrap().is_none());
                reaped(back);

                rig.state.lock_screen();
                rig.state.rescue_chord();
                assert!(CHILD.lock().unwrap().is_none());
                rig.state.unlock();
                let last = responsive();
                rig.state.leave_rescue();
                rig.until("Rescue survived Leave after unlock", |_| CHILD.lock().unwrap().is_none());
                reaped(last);
            });
        }

        #[test]
        fn rescue_survives_a_missing_pidfd() {
            exercise("rescue::tests::watcher::rescue_survives_a_missing_pidfd", Failure::Pidfd);
        }

        #[test]
        fn rescue_survives_failed_registration() {
            exercise("rescue::tests::watcher::rescue_survives_failed_registration", Failure::Registration);
        }

        #[test]
        fn rescue_survives_a_failed_worker() {
            failed_worker("rescue::tests::watcher::rescue_survives_a_failed_worker", |pid| rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()));
        }

        #[test]
        fn rescue_survives_a_failed_worker_without_pidfds() {
            failed_worker("rescue::tests::watcher::rescue_survives_a_failed_worker_without_pidfds", |_| Err(rustix::io::Errno::PERM));
        }

        fn failed_worker(case: &str, observe: impl FnOnce(Pid) -> rustix::io::Result<OwnedFd>) {
            isolated(case, || {
                let mut rig = Rig::start();
                let _cleanup = Cleanup;
                FAIL.set(Some(Failure::Worker));
                rig.state.rescue_chord();
                let pid = responsive();
                assert!(!WAITING_FOR_EXIT.load(Ordering::Acquire));
                rig.state.rescue_chord();
                let current = CHILD.lock().unwrap().as_ref().map(Pid::from_child);
                assert_eq!(current, Some(pid));
                // Observe the exit without reaping. Only the next chord can
                // notice it when both the pidfd and the worker failed.
                let exit = observe(pid);
                rig.state.leave_rescue();
                if let Ok(exit) = exit {
                    assert!(ready(exit.as_raw_fd(), HANG_GUARD.as_millis() as i32), "Rescue did not exit");
                } else {
                    let child = pid.as_raw_nonzero().get();
                    rig.until("Rescue did not exit", |_| {
                        // SAFETY: waitid fills our siginfo for this child.
                        // WNOHANG leaves it zero until exit. WNOWAIT leaves
                        // the next chord to reap it.
                        unsafe {
                            let mut info = std::mem::zeroed::<libc::siginfo_t>();
                            if libc::waitid(libc::P_PID, child as _, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) == 0 {
                                return info.si_pid() == child;
                            }
                        }
                        let error = std::io::Error::last_os_error();
                        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted, "waitid: {error}");
                        false
                    });
                }
                rig.state.rescue_chord();
                assert_ne!(responsive(), pid);
                reaped(pid);
            });
        }
    }

    #[test]
    fn the_chord_from_any_side_and_its_delete_unseen() {
        let mut c = Chord::default();
        // Delete alone, or with only some of them: nothing.
        assert_eq!(c.feed(DELETE, true), Fed::Pass);
        assert_eq!(c.feed(DELETE, false), Fed::Pass);
        c.feed(KEY_LEFTCTRL, true);
        c.feed(KEY_RIGHTSHIFT, true);
        assert_eq!(c.feed(DELETE, true), Fed::Pass);
        assert_eq!(c.feed(DELETE, false), Fed::Pass);
        // With Super too (either side): Rescue, and its Delete's going
        // up seen by nobody.
        c.feed(KEY_RIGHTMETA, true);
        assert_eq!(c.feed(DELETE, true), Fed::Rescue);
        assert_eq!(c.feed(DELETE, false), Fed::Swallow);
        // A Mac's delete (Backspace) does too.
        assert_eq!(c.feed(BACKSPACE, true), Fed::Rescue);
        assert_eq!(c.feed(BACKSPACE, false), Fed::Swallow);
        // Let go of Shift: not any more.
        c.feed(KEY_RIGHTSHIFT, false);
        assert_eq!(c.feed(DELETE, true), Fed::Pass);
    }

    #[test]
    fn safe_settings_keep_the_keyboard_layout_and_drop_what_breaks_a_screen() {
        let mut real = Settings::default();
        real.keyboard.layout = "de".into();
        real.keyboard.options = "caps:none".into();
        real.keyboard.repeat_delay_ms = 1;
        real.appearance.night_light.mode = NightLightMode::On;
        real.wallpaper = Some("/nowhere.png".into());
        real.workspace_count = 4;
        let c = real.display.config_mut("Some Monitor 1", "DP-1");
        c.scale = Some(4.0);
        c.rotation = Some(90);
        c.hdr = Some(true);
        c.mirror = Some("eDP-1".into());
        let s = safe(&real, Some("eDP-1".into()), &[("eDP-1".into(), 2.0)], 4);
        assert_eq!(s.keyboard.layout, "de");
        assert_eq!(s.keyboard.options, KeyboardSettings::default().options);
        assert_eq!(s.keyboard.repeat_delay_ms, KeyboardSettings::default().repeat_delay_ms);
        assert!(s.keyboard.terminal_apps.iter().any(|a| a == olo_protocol::rescue::APP_ID));
        assert_eq!(s.appearance.night_light.mode, NightLightMode::Off);
        assert_eq!(s.wallpaper, None);
        assert_eq!(s.display.outputs.len(), 1);
        assert_eq!(s.display.scale_for("Some Monitor 1", "DP-1"), Settings::default().display.scale);
        assert_eq!(s.display.rotation_for("Some Monitor 1", "DP-1"), 0);
        assert_eq!(s.display.config("Some Monitor 1", "DP-1").and_then(|c| c.hdr), None);
        assert_eq!(s.display.main.as_deref(), Some("eDP-1"));
        assert_eq!(s.workspace_count, 5);
        assert!(!s.screen_saver.enabled);
        // What has nothing to do with seeing and typing is the person's.
        assert_eq!(s.appearance.theme, real.appearance.theme);
        assert_eq!(s.security, real.security);
    }

    /// What every key and every frame pay for Rescue: the chord followed
    /// (each key), and whether it's on (each layer surface, each frame
    /// and pointer move). `cargo test --release -p app_server --lib
    /// rescue_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn rescue_cost() {
        let keys = [KEY_LEFTCTRL, 30, 31, KEY_LEFTSHIFT, 32, DELETE, 14, 57];
        let mut c = Chord::default();
        let n = 10_000_000u32;
        let t = std::time::Instant::now();
        let mut fired = 0u32;
        for i in 0..n {
            let k = keys[i as usize % keys.len()];
            fired += (std::hint::black_box(&mut c).feed(std::hint::black_box(k), i % 2 == 0) == Fed::Rescue) as u32;
        }
        eprintln!("a key through the chord: {:.2} ns ({fired})", t.elapsed().as_nanos() as f64 / n as f64);
        let t = std::time::Instant::now();
        let mut on = 0u32;
        for _ in 0..n {
            on += std::hint::black_box(active()) as u32;
        }
        eprintln!("whether Rescue is on: {:.2} ns ({on})", t.elapsed().as_nanos() as f64 / n as f64);
    }

    #[test]
    fn each_display_at_a_scale_that_fits_rescue() {
        assert_eq!(safe_scale(3840, 2400), 2.0);
        assert_eq!(safe_scale(2560, 1600), 2.0);
        assert_eq!(safe_scale(5120, 2880), 2.0);
        assert_eq!(safe_scale(2560, 1440), 1.5);
        assert_eq!(safe_scale(1920, 1080), 1.0);
        // Turned on its side too.
        assert_eq!(safe_scale(1600, 2560), 2.0);
    }

    #[test]
    fn rescue_keeps_to_its_workspace() {
        assert_eq!(in_rescue(Action::Shortcut(Shortcut::NextWorkspace)), None);
        assert_eq!(in_rescue(Action::Shortcut(Shortcut::Overview)), None);
        assert_eq!(in_rescue(Action::Palette), None);
        assert_eq!(in_rescue(Action::NextApp { back: false, all: true }), Some(Action::NextApp { back: false, all: false }));
        assert_eq!(in_rescue(Action::Shortcut(Shortcut::CloseWindow)), Some(Action::Shortcut(Shortcut::CloseWindow)));
    }
}
