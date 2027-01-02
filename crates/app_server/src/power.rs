//! Power: turning the displays off and sleeping when idle, caffeinated
//! mode, apps that ask to stay awake (zwp_idle_inhibit), the displays'
//! brightness (the built-in one's backlight; an external one's own kernel
//! backlight, as Apple silicon gives a Studio Display, or its USB control,
//! olo_system::hid_monitor) and the brightness / volume keys.
//! Each display starts at the brightness kept for it, or full.
//!
//! Hardware is only touched when app_server is the real session
//! (`Backend::IS_SESSION`); elsewhere (headless tests, nested) the backlight
//! is simulated and sleep is only logged. Everything that talks to the
//! system runs on a worker thread, never the compositor's.

use std::{
    sync::{
        Arc,
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use olo_protocol::{Event, PowerStatus};
use olo_system::backlight::{Backlight, Backlights};
use smithay::reexports::{
    calloop,
    wayland_server::{Resource, protocol::wl_surface::WlSurface},
};
use tracing::{info, warn};

use crate::state::{AnvilState, Backend};

/// How often idleness is checked.
pub const TICK: Duration = Duration::from_secs(5);
/// Looking away this long, the built-in display dims (to [`DIM_TO`] of
/// its brightness): a glance aside doesn't.
const DIM_AFTER: Duration = Duration::from_secs(8);
const DIM_TO: f32 = 0.3;
/// One press of a brightness or volume key.
const STEP: f32 = 1.0 / 16.0;
/// After the displays change, how long to keep looking for their USB
/// brightness controls (USB can show up after the picture).
const LOOK_FOR: Duration = Duration::from_secs(30);

/// evdev codes of the keys handled here.
pub mod keys {
    pub const MUTE: u32 = 113;
    pub const VOLUME_DOWN: u32 = 114;
    pub const VOLUME_UP: u32 = 115;
    pub const BRIGHTNESS_DOWN: u32 = 224;
    pub const BRIGHTNESS_UP: u32 = 225;
    pub const KBD_TOGGLE: u32 = 228;
    pub const KBD_DOWN: u32 = 229;
    pub const KBD_UP: u32 = 230;
    /// A laptop's microphone key (a ThinkPad's F4).
    pub const MIC_MUTE: u32 = 248;
    /// The display key (a ThinkPad's F7): Preferences ▸ Display.
    pub const SWITCH_VIDEO_MODE: u32 = 227;
    /// The airplane key (a ThinkPad's F8, through Intel's HID events):
    /// every radio off, or back on.
    pub const RFKILL: u32 = 247;
    /// The notification centre key (a ThinkPad's F9): the notifications'
    /// history.
    pub const NOTIFICATION_CENTER: u32 = 444;
    /// Mission Control (an Apple keyboard's F3): the overview. A ThinkPad
    /// T460s's F11, the key with a window grid on it, sends it too.
    pub const SCALE: u32 = 120;
    /// Spotlight (an Apple keyboard's F4): the command palette. A ThinkPad
    /// T460s's F10, the magnifier key, sends it too.
    pub const SEARCH: u32 = 217;
    /// The settings key (a ThinkPad T460s's F9, the gear key):
    /// Preferences.
    pub const CONFIG: u32 = 171;
    /// The file manager key (a ThinkPad T460s's F12): Tracker's home
    /// folder.
    pub const FILE: u32 = 144;
    /// A sleep key (logind's to act on but for Olo's inhibitor, held so
    /// the Do Not Disturb key of Apple's row (a Magic Keyboard's, a
    /// MacBook's own), which sends it, doesn't suspend the computer):
    /// asleep, as logind would.
    pub const SLEEP: u32 = 142;
    /// The emoji key (an ASUS ProArt PX13's F8): the emoji picker.
    pub const EMOJI_PICKER: u32 = 585;
    /// The camera key as HID's usage tables have it (Linux's
    /// KEY_CAMERA_ACCESS_TOGGLE; 587 and 588 are its enable and disable,
    /// which Olo doesn't take). Olo's root service switches the cameras
    /// (apps/camera-key); app_server takes the key and shows what came of
    /// it. An ASUS laptop's sends KEY_CAMERA instead (asus_keys.rs).
    pub const CAMERA_ACCESS_TOGGLE: u32 = 589;
    /// The playback keys, on an Apple keyboard's F7 to F9, a Logitech MX
    /// Keys' F8 to F10 and most other keyboards. In the person's session
    /// each goes to a player on the session bus
    /// (`olo_system::media::Remote`).
    pub const NEXT_SONG: u32 = 163;
    pub const PLAY_PAUSE: u32 = 164;
    pub const PREVIOUS_SONG: u32 = 165;
    /// A Bluetooth headset's stop, play and pause, as BlueZ passes them
    /// on (AVRCP), and the same keys on some keyboards.
    pub const STOP_CD: u32 = 166;
    pub const PLAY_CD: u32 = 200;
    pub const PAUSE_CD: u32 = 201;
    pub const PLAY: u32 = 207;

    /// The keys for the computer's own hardware: the built-in display's
    /// backlight, the keyboard's light, the radios, the cameras and
    /// sleep. They do nothing while a remote device has the session
    /// (`media_key`). The device's brightness keys changed the backlight
    /// of a display kept dark for it, and the airplane and sleep keys cut
    /// the device off with nobody at the computer to bring it back. Olo's
    /// root service reads the camera key from the computer's own keyboard
    /// only, so the device's press showed an outcome for a press it never
    /// saw. The volume and microphone keys still work for the device:
    /// they change the session's sound settings, which Deskbar's sound
    /// menu changes for the device as well. So do the playback keys,
    /// which play and pause the session's players.
    pub const THE_COMPUTERS: [u32; 8] = [BRIGHTNESS_DOWN, BRIGHTNESS_UP, KBD_TOGGLE, KBD_DOWN, KBD_UP, RFKILL, SLEEP, CAMERA_ACCESS_TOGGLE];
}

/// The login screen's layer surfaces' namespace (apps/greeter's windows).
pub(crate) const LOGIN_LAYER: &str = "login";
/// The Palette's namespace (apps/palette), and the emoji picker's
/// (apps/emoji-picker): each takes every key while it shows.
pub(crate) const PALETTE_LAYER: &str = "palette";
pub(crate) const EMOJI_PICKER_LAYER: &str = "emoji-picker";

/// How old a camera outcome may be and still be this press's, when the
/// service is followed only from this press on (`watch_camera`).
const CAMERA_RECENT: std::time::Duration = std::time::Duration::from_secs(2);

enum Job {
    /// Hold an inhibitor (also against the lid switch with `lid`), or
    /// none.
    Caffeinate {
        on: bool,
        lid: bool,
    },
    /// Hold or release logind's lid switch for a connected external display,
    /// renewing it when logind has come back.
    LidSwitch {
        hold: bool,
        renew: bool,
    },
    Brightness(Arc<Backlight>, u32),
    Monitor(Arc<olo_system::hid_monitor::HidMonitor>, f32),
    KeyboardBacklight(u32),
    Suspend,
    Volume(f32),
    ToggleMute,
    /// The microphone key: mute the microphone in use, or unmute it.
    ToggleMicMute,
    /// The airplane key: every radio off, or back on.
    ToggleAirplane,
    /// The camera key pressed where Olo's service isn't installed: said,
    /// with the cameras as they are.
    CameraUnserved,
    /// Look for brightness controls for these connectors.
    FindDisplays(Vec<BrightnessOutput>),
}

/// The kernel identifies a connector by both its card and its name.
/// Its Wayland name can have a suffix to distinguish two cards.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DrmConnector {
    pub card: u32,
    pub name: String,
}

impl DrmConnector {
    pub(crate) fn edid_bytes(&self) -> Option<Vec<u8>> {
        let path = format!("/sys/class/drm/card{}-{}/edid", self.card, self.name);
        std::fs::read(path).ok().filter(|b| b.len() >= 128)
    }

    pub(crate) fn edid(&self) -> Option<olo_system::edid::Edid> {
        olo_system::edid::parse(&self.edid_bytes()?)
    }
}

/// The output name used in settings, and its connector on a DRM seat.
type BrightnessOutput = (String, Option<DrmConnector>);

#[derive(PartialEq)]
enum PrimaryPanel {
    Automatic,
    Output(String),
    /// The marked panel is away. Another card can still have a panel
    /// with the same kernel connector name.
    Absent,
}

impl PrimaryPanel {
    fn matches(&self, connector: &str) -> bool {
        match self {
            Self::Automatic => is_internal(connector),
            Self::Output(name) => name == connector,
            Self::Absent => false,
        }
    }
}

/// A display with its own brightness control, separate from the default.
#[derive(PartialEq)]
struct DisplayLevel {
    output: String,
    level: f32,
    control: Control,
}

/// Both the DRM scan and mapped outputs supply full names such as "DP-1".
/// Virtual outputs and writeback buffers can stay connected after unplug.
/// Remote Desktop's display (`REMOTE-1`) is no monitor either: with it,
/// a closed lid still sleeps the computer.
pub(crate) fn is_outside_connector(connector: &str) -> bool {
    !is_internal(connector) && connector != olo_protocol::remote_desktop::OUTPUT && !matches!(connector.split('-').next(), Some("Virtual" | "Writeback"))
}

/// Whether a connector is the built-in panel.
pub fn is_internal(connector: &str) -> bool {
    #[cfg(feature = "udev")]
    if crate::headless::INTERNAL_OUTPUT.get().is_some_and(|name| name.split(',').any(|panel| panel == connector)) {
        return true;
    }
    ["eDP", "LVDS", "DSI"].iter().any(|p| connector.starts_with(p))
}

/// The bottom of the built-in display's brightness is off (Ben,
/// 2026-11-12: "putting the screen on min brightness should turn the
/// screen off: right now it just gets dim but not off"), as a
/// MacBook's: the last step down switches the panel off, and it stays
/// off until its brightness is raised again (the key, a slider, an
/// agent), or until the displays have slept for idleness and someone
/// touches the computer again (`panel_back_on`). It isn't the display
/// asleep: nothing locks, its windows stay where they are, other
/// displays are untouched.
pub fn off_at(level: f32) -> bool {
    level <= 0.0
}

/// A display in HDR shows light as it's sent, and a panel's backlight
/// does nothing there (the ThinkPad's OLED ignored it): its brightness is
/// where SDR's white is, everything that isn't HDR, on even steps of
/// light (a log scale from `MIN_SDR_NITS`, level 0, to `MAX_SDR_NITS`,
/// level 1). The keys, a slider and an agent all move that, and it is
/// what the display's brightness is said to be (Ben, 2026-11-17: "the
/// brightness settings on my builtin monitor are broken i can't turn
/// them up or down ... i change it and then it just goes back to what
/// it was": in HDR Preferences' slider moved the backlight, which did
/// nothing, and then showed the level it had before).
pub fn sdr_level(nits: f32) -> f32 {
    use olo_protocol::color::{MAX_SDR_NITS, MIN_SDR_NITS};
    let (lo, hi) = (MIN_SDR_NITS.ln(), MAX_SDR_NITS.ln());
    ((nits.clamp(MIN_SDR_NITS, MAX_SDR_NITS).ln() - lo) / (hi - lo)).clamp(0.0, 1.0)
}

/// [`sdr_level`] the other way: SDR's white at brightness `level`, in
/// whole cd/m².
pub fn sdr_nits_at(level: f32) -> f32 {
    use olo_protocol::color::{MAX_SDR_NITS, MIN_SDR_NITS};
    let (lo, hi) = (MIN_SDR_NITS.ln(), MAX_SDR_NITS.ln());
    (lo + (hi - lo) * level.clamp(0.0, 1.0)).exp().round()
}

/// Whether `output` is drawn in HDR now.
pub fn in_hdr(output: &smithay::output::Output) -> bool {
    matches!(crate::color::drawing(output), crate::color::Drawing::Hdr { .. })
}

/// A brightness kept as off isn't how a session starts: nobody should
/// sit down to a dark screen and not know why. The first step instead.
pub fn starting_level(kept: f32) -> f32 {
    if off_at(kept) { STEP } else { kept }
}

pub struct Power {
    pub policy: olo_protocol::power_mode::State,
    pub policy_tx: Option<Sender<crate::power_modes::Change>>,
    panel_before_saver: Option<(String, smithay::output::Mode)>,
    interactive_boost: bool,
    /// Dimmed by the power mode's dimming at rest (not by looking away):
    /// what leaving such a mode undoes.
    dimmed_at_rest: bool,
    last_activity: Instant,
    /// Whether something held the saver and sleep off at the last look
    /// (`look_at_holds`).
    was_kept_awake: bool,
    caffeinated: bool,
    /// When a timed caffeinated stretch ends.
    caffeinated_until: Option<SystemTime>,
    caffeinated_lid: bool,
    display_asleep: bool,
    /// Input woke the displays, or undid their dimming, while a remote
    /// device kept the computer's own dark (`power_activity`): the
    /// panel's and the keyboard's lights are set at the first input once
    /// the displays are back (`remote_leave` makes one).
    unlit: bool,
    /// The built-in display is switched off, its brightness at the
    /// bottom (`off_at`).
    panel_off: bool,
    /// The laptop's lid is closed; logind handles sleep when no outside
    /// display holds the lid switch.
    lid_closed: bool,
    /// Whether an external display was connected at the last lid-switch job.
    lid_external: bool,
    /// Whether the worker's last lid-switch job held logind's inhibitor.
    lid_ok: Arc<std::sync::atomic::AtomicBool>,
    /// Sleep was asked for in this idle stretch (don't ask again).
    slept: bool,
    inhibitors: Vec<(WlSurface, usize)>,
    /// IPC connections keeping the screens awake while they stay open
    /// (`Request::KeepAwake`), and why.
    pub keep_awake: Vec<(std::rc::Rc<crate::ipc::Conn>, String)>,
    /// IPC connections keeping only the computer from sleeping for
    /// idleness while they stay open (`Request::KeepAwake` with
    /// `sleep_only`), and why. The screens dim, turn off and lock as
    /// usual.
    keep_from_sleep: Vec<(std::rc::Rc<crate::ipc::Conn>, String)>,
    /// When a `keep_from_sleep` hold was last seen, at a tick. Sleep for
    /// idleness counts from this or the last input, whichever is later,
    /// so the computer doesn't sleep at the first tick after the hold
    /// lets go (a Remote Desktop service restarted by an upgrade).
    kept_from_sleep_at: Option<Instant>,
    /// A local rule can name the default brightness target. This does
    /// not change which screens are physically built in.
    primary: PrimaryPanel,
    backlight: Option<Control>,
    /// Perceived brightness, 0–1 (simulated when there is no backlight to drive).
    pub brightness: Option<f32>,
    /// The keyboard's backlight, and its level (simulated likewise).
    keyboard: Option<olo_system::backlight::Backlight>,
    keyboard_level: Option<f32>,
    /// The level before a toggle turned it off.
    keyboard_was: f32,
    /// The keyboard light's levels as its hardware changes them by itself
    /// (`Backlight::watch_hw_changed`: an ASUS laptop's light key, which
    /// the kernel handles); taken by state set-up.
    pub keyboard_changed: Option<calloop::channel::Channel<u32>>,
    /// Simulated volume and mute (not the session), for the indicator.
    volume: Option<(f32, bool)>,
    /// Key indicators from the power and settings workers.
    feedback: calloop::channel::Sender<crate::osd::Indicator>,
    pub volume_feedback: Option<calloop::channel::Channel<crate::osd::Indicator>>,
    /// The microphone key's muting, pretended (headless: no sound server).
    pub mic_muted: bool,
    /// Airplane mode as simulated without a session (tests).
    pub airplane: bool,
    /// The cameras off, as simulated without a session (tests).
    pub camera_off: bool,
    /// Whether the camera service's outcomes are followed
    /// (`watch_camera`).
    camera_watched: bool,
    /// Where the playback keys' commands go: the session bus's players
    /// (session only; a test gives it a bus of its own).
    pub(crate) media: Option<olo_system::media::Remote>,
    /// The presence sensor: the channel its watcher tells the loop on
    /// (the session's), the watcher's stop while it watches (only while
    /// a setting wants it), what it said last, and since when the person
    /// is away.
    pub presence_tx: Option<calloop::channel::Sender<olo_system::presence::Presence>>,
    pub presence_rx: Option<calloop::channel::Channel<olo_system::presence::Presence>>,
    presence_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub present: Option<olo_system::presence::Presence>,
    away_lock: Option<(u32, calloop::RegistrationToken)>,
    /// Since when the person in front looks away, and whether the built-in
    /// display is dimmed for it (`dim_when_looking_away`).
    looked_away_since: Option<Instant>,
    pub(crate) dimmed: bool,
    jobs: Option<Sender<Job>>,
    pub(crate) displays_found: Option<calloop::channel::Channel<Displays>>,
    others: Vec<DisplayLevel>,
    /// The connectors when we last looked, and since when they are so.
    looked: (Vec<BrightnessOutput>, Instant),
    /// A brightness changed and is yet to be saved.
    unsaved: bool,
}

impl std::fmt::Debug for Power {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Power").field("status", &self.status()).finish()
    }
}

impl Power {
    pub fn new(is_session: bool) -> Power {
        let (presence_tx, presence_rx) = if is_session {
            let (tx, rx) = calloop::channel::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (keyboard, keyboard_level, keyboard_changed) = if is_session {
            let k = olo_system::backlight::keyboard();
            // Armed before the level is read: a change between the two
            // reaches the channel, and nothing is lost to the gap.
            let changed = k.as_ref().and_then(|k| {
                let (tx, rx) = calloop::channel::channel();
                k.watch_hw_changed(move |raw| tx.send(raw).is_ok()).map(|()| rx)
            });
            let level = k.as_ref().and_then(|k| k.level());
            (k, level, changed)
        } else {
            (None, Some(0.5), None)
        };
        let lid_ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (feedback, feedback_rx) = calloop::channel::channel();
        let (jobs, volume, displays_found) = if is_session {
            let (tx, rx) = channel();
            let feedback = feedback.clone();
            let (found, found_rx) = calloop::channel::channel();
            let lid_ok = lid_ok.clone();
            std::thread::Builder::new().name("power".into()).spawn(move || worker(rx, feedback, found, LID_INHIBIT_RETRY, olo_system::power::LidSwitch::default(), lid_ok)).expect("thread");
            (Some(tx), None, Some(found_rx))
        } else {
            (None, Some((0.5, false)), None)
        };
        Power {
            policy: if is_session { Default::default() } else { crate::power_modes::simulated() },
            policy_tx: None,
            panel_before_saver: None,
            interactive_boost: false,
            dimmed_at_rest: false,
            last_activity: Instant::now(),
            was_kept_awake: false,
            caffeinated: false,
            caffeinated_until: None,
            caffeinated_lid: false,
            display_asleep: false,
            unlit: false,
            panel_off: false,
            lid_closed: false,
            lid_external: false,
            lid_ok,
            looked_away_since: None,
            dimmed: false,
            slept: false,
            inhibitors: Vec::new(),
            keep_awake: Vec::new(),
            keep_from_sleep: Vec::new(),
            kept_from_sleep_at: None,
            primary: PrimaryPanel::Automatic,
            backlight: (!is_session).then_some(Control::Simulated),
            brightness: (!is_session).then_some(1.0),
            keyboard,
            keyboard_level,
            keyboard_was: 0.5,
            keyboard_changed,
            volume,
            feedback,
            volume_feedback: Some(feedback_rx),
            mic_muted: false,
            airplane: false,
            camera_off: false,
            camera_watched: false,
            media: is_session.then(olo_system::media::Remote::session).flatten(),
            presence_tx,
            presence_rx,
            presence_stop: None,
            present: None,
            away_lock: None,
            jobs,
            displays_found,
            others: Vec::new(),
            looked: (Vec::new(), Instant::now()),
            unsaved: false,
        }
    }

    /// Whether the displays are lit: not asleep, not dimmed, and the
    /// built-in one not switched off at the bottom of its brightness.
    pub fn lit(&self) -> bool {
        self.brightness.is_some() && self.awake() && !self.dimmed
    }

    /// Whether the displays are awake: not asleep, and the built-in one
    /// not switched off (dimmed is still awake).
    pub fn awake(&self) -> bool {
        !self.display_asleep && !self.panel_off && !self.lid_closed
    }

    pub(crate) fn save_brightness_later(&mut self) {
        self.unsaved = true
    }

    pub(crate) fn default_panel(&self, connector: &str) -> bool {
        self.primary.matches(connector)
    }

    pub(crate) fn capped_panel(&self) -> Option<&str> {
        self.panel_before_saver.as_ref().map(|(name, _)| name.as_str())
    }

    /// The panel's chosen mode while Battery Saver limits its refresh.
    pub(crate) fn uncapped_mode(&self, name: &str, live: smithay::output::Mode) -> smithay::output::Mode {
        match &self.panel_before_saver {
            Some((panel, mode)) if name == panel && mode.size == live.size && live.refresh <= 60_000 => *mode,
            _ => live,
        }
    }

    pub(crate) fn brightness_for(&self, connector: &str) -> Option<f32> {
        if self.default_panel(connector) { self.brightness } else { self.display_brightness(connector) }
    }

    /// The level of an independently controlled screen.
    pub fn display_brightness(&self, connector: &str) -> Option<f32> {
        self.others.iter().find(|e| e.output == connector).map(|e| e.level)
    }

    fn send(&self, job: Job) {
        if let Some(tx) = &self.jobs {
            let _ = tx.send(job);
        }
    }

    fn apply_brightness(&self, level: f32) {
        if let Some(b) = &self.backlight {
            b.set_level(self, level);
        }
    }

    fn apply_keyboard(&self, level: f32) {
        if let Some(k) = &self.keyboard {
            self.send(Job::KeyboardBacklight(olo_system::backlight::to_raw(level, k.max)));
        }
    }

    /// For the app_server after this one (`handover`): caffeinated, until
    /// when (seconds since the epoch), and with the lid closed too.
    pub fn caffeine_handover(&self) -> (bool, Option<u64>, bool) {
        (self.caffeinated, self.caffeinated_until.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()), self.caffeinated_lid)
    }

    pub fn caffeinated(&self) -> bool {
        self.caffeinated
    }

    pub fn status(&self) -> PowerStatus {
        PowerStatus {
            policy: self.policy.clone(),
            caffeinated: self.caffeinated,
            idle_seconds: self.last_activity.elapsed().as_secs(),
            display_asleep: self.display_asleep,
            dimmed: self.dimmed,
            app_inhibitors: (self.inhibitors.len() + self.keep_awake.len()) as u32,
            brightness: self.brightness,
            panel_off: self.panel_off,
            screen_saver: false,
            caffeinated_until: self.caffeinated_until.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()),
            caffeinated_lid: self.caffeinated_lid,
            keyboard_backlight: self.keyboard_level,
            locked: false,
            rescue: false,
            auto_approve_until: None,
            auto_approve_rejected: false,
            seat: false,
        }
    }

    pub fn display_asleep(&self) -> bool {
        self.display_asleep
    }

    /// Something holds the saver, its password lock and sleep off.
    pub fn kept_awake(&self) -> bool {
        self.caffeinated || !self.inhibitors.is_empty() || !self.keep_awake.is_empty() || unattended()
    }

    /// The last input, or when something last kept the computer awake.
    pub fn last_input(&self) -> Instant {
        self.last_activity
    }

    /// After a reload, keep counting idle time from the last input.
    pub(crate) fn restore_last_input(&mut self, at: Instant) {
        self.last_activity = at;
    }

    /// Tests: as if nothing had been touched for `idle`.
    #[cfg(test)]
    pub(crate) fn test_idle_for(&mut self, idle: Duration) {
        self.last_activity = Instant::now() - idle;
    }

    /// Tests: as if this much time had gone by without input.
    #[cfg(test)]
    pub(crate) fn test_later(&mut self, by: Duration) {
        self.last_activity -= by;
    }

    /// Tests: as if the displays had gone to sleep for idleness.
    #[cfg(test)]
    pub(crate) fn test_displays_asleep(&mut self) {
        self.display_asleep = true;
    }

    #[cfg(test)]
    pub(crate) fn displays_asleep(&self) -> bool {
        self.display_asleep
    }
}

/// The lid-switch inhibitor the power worker drives: logind's on this
/// host, a scripted one in tests.
trait LidInhibitor {
    fn held(&self) -> bool;
    fn sync(&mut self, wanted: bool, renew: bool) -> Result<(), String>;
}

impl LidInhibitor for olo_system::power::LidSwitch {
    fn held(&self) -> bool {
        olo_system::power::LidSwitch::held(self)
    }

    fn sync(&mut self, wanted: bool, renew: bool) -> Result<(), String> {
        olo_system::power::LidSwitch::sync(self, wanted, renew).map_err(|e| e.to_string())
    }
}

/// What the worker keeps between jobs.
struct Worker<L> {
    inhibitor: Option<olo_system::power::StayAwake>,
    lid_switch: L,
    /// Whether logind's lid switch is to be held for an external display.
    lid_wanted: bool,
    /// Whether a held lid switch still needs to be replaced after logind returned.
    lid_renew: bool,
    /// How many retries of the lid switch have been scheduled.
    lid_retries: u8,
    lid_ok: Arc<std::sync::atomic::AtomicBool>,
    feedback: calloop::channel::Sender<crate::osd::Indicator>,
    found: calloop::channel::Sender<Displays>,
    /// Displays we could not read (said once).
    warned: std::collections::HashSet<std::path::PathBuf>,
}

fn worker<L: LidInhibitor>(
    rx: Receiver<Job>,
    feedback: calloop::channel::Sender<crate::osd::Indicator>,
    found: calloop::channel::Sender<Displays>,
    retry_delay: Duration,
    lid_switch: L,
    lid_ok: Arc<std::sync::atomic::AtomicBool>,
) {
    // The sleep key is Olo's (power.rs `keys::SLEEP`): the Do Not Disturb
    // key of Apple's row (a Magic Keyboard's, a MacBook's own) sends it,
    // and logind would suspend on it. Held for the session (let go if
    // app_server goes).
    let _sleep_key = olo_system::power::inhibit("handle-suspend-key", "Olo", "Olo handles the sleep key (an Apple keyboard's Do Not Disturb sends it)", true)
        .map_err(|e| warn!("can't take the sleep key from logind: {e}"))
        .ok();
    // The power button too: logind shut down on a press; Olo does what
    // Preferences ▸ Keyboard says (power_button.rs). Held for the session.
    let _power_key =
        olo_system::power::inhibit("handle-power-key", "Olo", "Olo handles the power button (Preferences ▸ Keyboard)", true).map_err(|e| warn!("can't take the power button from logind: {e}")).ok();
    let mut w = Worker { inhibitor: None, lid_switch, lid_wanted: false, lid_renew: false, lid_retries: 0, lid_ok, feedback, found, warned: Default::default() };
    let mut retry: Option<Instant> = None;
    loop {
        let job = match retry {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(job) => Some(job),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    retry = None;
                    None
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(job) => Some(job),
                Err(_) => break,
            },
        };
        if let Some(mut job) = job {
            // Only the newest brightness matters (a held key repeats).
            loop {
                let same = |a: &Job, b: &Job| match (a, b) {
                    (Job::Brightness(x, _), Job::Brightness(y, _)) => x == y,
                    (Job::Monitor(x, _), Job::Monitor(y, _)) => x == y,
                    _ => false,
                };
                if !matches!(job, Job::Brightness(..) | Job::Monitor(..)) {
                    break;
                }
                match rx.try_recv() {
                    Ok(next) if same(&job, &next) => job = next,
                    Ok(next) => {
                        run(job, &mut w);
                        job = next;
                    }
                    Err(_) => break,
                }
            }
            run(job, &mut w);
        } else {
            let result = w.lid_switch.sync(w.lid_wanted, w.lid_renew);
            w.lid_ok.store(result.is_ok(), std::sync::atomic::Ordering::Relaxed);
            if let Err(e) = result {
                warn!("power: {e}");
            } else {
                w.lid_renew = false;
                w.lid_retries = 0;
            }
        }
        if w.lid_wanted && (!w.lid_switch.held() || w.lid_renew) && w.lid_retries < LID_INHIBIT_RETRIES {
            if retry.is_none() {
                let wait = retry_delay.saturating_mul(1u32 << w.lid_retries.min(4)).min(LID_INHIBIT_MAX_WAIT);
                retry = Some(Instant::now() + wait);
                w.lid_retries += 1;
            }
        } else {
            retry = None;
        }
    }
}

/// A write carries the device that supplied its range. A late udev
/// record cannot redirect an already queued slider change.
#[derive(Clone, PartialEq)]
enum Control {
    Backlight(Arc<Backlight>),
    Hid(Arc<olo_system::hid_monitor::HidMonitor>),
    Simulated,
}

impl Control {
    fn set_level(&self, power: &Power, level: f32) {
        match self {
            Self::Backlight(b) => power.send(Job::Brightness(b.clone(), olo_system::backlight::to_raw(level, b.max))),
            Self::Hid(m) => power.send(Job::Monitor(m.clone(), level)),
            Self::Simulated => {}
        }
    }
}

/// The worker supplies the default panel and the independent controls
/// together. Only the power worker opens devices.
pub(crate) struct Displays {
    connectors: Vec<BrightnessOutput>,
    primary: PrimaryPanel,
    backlight: Option<Control>,
    others: Vec<DisplayLevel>,
}

impl Displays {
    fn backlights(connectors: Vec<BrightnessOutput>, lights: Backlights) -> Self {
        let panels = connectors.iter().filter(|(name, _)| is_internal(name)).map(|(name, drm)| (name.as_str(), drm.as_ref().map(|port| (port.card, port.name.as_str()))));
        let marked = lights.primary_connector().is_some();
        let (primary, backlight) = match lights.internal_for(panels) {
            Some((name, b)) => (PrimaryPanel::Output(name.to_owned()), b.level().map(|_| Control::Backlight(Arc::new(b.clone())))),
            None if marked => (PrimaryPanel::Absent, None),
            None => (PrimaryPanel::Automatic, None),
        };
        let mut others = Vec::new();
        for (name, drm) in &connectors {
            if is_internal(name) && (!marked || primary.matches(name)) {
                continue;
            }
            let light = match drm {
                Some(port) => lights.for_output(name, port.card, &port.name),
                None => lights.for_connector(name),
            };
            if let Some(b) = light
                && let Some(level) = b.level()
            {
                others.push(DisplayLevel { output: name.clone(), level, control: Control::Backlight(Arc::new(b.clone())) });
            }
        }
        Self { connectors, primary, backlight, others }
    }

    /// Prefer a connector's kernel backlight. On Apple silicon the
    /// Studio Display accepts USB writes without changing the picture.
    fn add_monitors(&mut self, warned: &mut std::collections::HashSet<std::path::PathBuf>) {
        let mut monitors: Option<Vec<olo_system::hid_monitor::HidMonitor>> = None;
        for (name, drm) in &self.connectors {
            if is_internal(name) || self.others.iter().any(|e| &e.output == name) {
                continue;
            }
            let Some(maker) = drm.as_ref().and_then(DrmConnector::edid).map(|e| e.maker) else { continue };
            let monitors = monitors.get_or_insert_with(olo_system::hid_monitor::all);
            let Some(i) = monitors.iter().position(|m| m.edid_vendor() == Some(maker.as_str())) else { continue };
            let m = monitors.remove(i);
            match m.level() {
                Ok(level) => self.others.push(DisplayLevel { output: name.clone(), level, control: Control::Hid(Arc::new(m)) }),
                Err(e) if warned.insert(m.path.clone()) => {
                    warn!(path = %m.path.display(), "can't read the display's brightness: {e} (is data/udev/70-olo-displays.rules installed?)");
                }
                Err(_) => {}
            }
        }
    }
}

/// How long the worker waits before taking logind's lid switch again
/// after logind refused it (a service restarting, a bus not up yet).
const LID_INHIBIT_RETRY: Duration = Duration::from_secs(5);
/// How many retries the worker makes before waiting for the next display
/// or wake report.
const LID_INHIBIT_RETRIES: u8 = 5;
const LID_INHIBIT_MAX_WAIT: Duration = Duration::from_secs(60);

fn run<L: LidInhibitor>(job: Job, w: &mut Worker<L>) {
    use olo_system::{audio, backlight, power};
    let Worker { inhibitor, lid_switch, lid_wanted, lid_renew, lid_retries, lid_ok, feedback, found, warned } = w;
    let volume_key = matches!(job, Job::Volume(_) | Job::ToggleMute);
    let r: Result<(), String> = match job {
        Job::Caffeinate { on: true, lid } => power::stay_awake(lid).map(|locks| *inhibitor = Some(locks)).map_err(|e| e.to_string()),
        Job::Caffeinate { on: false, .. } => {
            *inhibitor = None;
            Ok(())
        }
        Job::LidSwitch { hold, renew } => {
            *lid_wanted = hold;
            *lid_retries = 0;
            if !hold {
                *lid_renew = false;
            } else if renew {
                *lid_renew = true;
            }
            let result = lid_switch.sync(*lid_wanted, *lid_renew);
            lid_ok.store(result.is_ok(), std::sync::atomic::Ordering::Relaxed);
            if result.is_ok() {
                *lid_renew = false;
            }
            result
        }
        Job::Brightness(b, raw) => b.set_raw(raw).map_err(|e| e.to_string()),
        Job::Monitor(m, level) => m.set_level(level).map_err(|e| e.to_string()),
        Job::KeyboardBacklight(raw) => match backlight::keyboard() {
            Some(b) => b.set_raw(raw).map_err(|e| e.to_string()),
            None => Ok(()),
        },
        Job::Suspend => power::suspend().map_err(|e| e.to_string()),
        Job::Volume(delta) => audio::volume()
            .and_then(|v| {
                audio::set_volume((v.level + delta).clamp(0.0, 1.0))?;
                if v.muted { audio::set_muted(false) } else { Ok(()) }
            })
            .map_err(|e| e.to_string()),
        Job::ToggleMute => audio::toggle_mute().map_err(|e| e.to_string()),
        Job::ToggleMicMute => audio::toggle_input_mute().map(|muted| _ = feedback.send(crate::osd::Indicator::Microphone { muted })).map_err(|e| e.to_string()),
        Job::ToggleAirplane => olo_system::rfkill::toggle_airplane().map(|on| _ = feedback.send(crate::osd::Indicator::Airplane { on })).map_err(|e| e.to_string()),
        Job::CameraUnserved => {
            warn!("camera key: Olo's camera service isn't installed (Olo Doctor installs it)");
            let key = crate::osd::CameraKey::unserved(std::path::Path::new("/sys"), std::path::Path::new(olo_system::camera::RUN));
            let _ = feedback.send(crate::osd::Indicator::Camera(key));
            Ok(())
        }
        Job::FindDisplays(connectors) => {
            let mut result = Displays::backlights(connectors, Backlights::discover());
            result.add_monitors(warned);
            let _ = found.send(result);
            Ok(())
        }
    };
    if let Err(e) = r {
        warn!("power: {e}");
    }
    if volume_key && let Ok(v) = audio::volume() {
        let _ = feedback.send(crate::osd::Indicator::Volume { level: v.level, muted: v.muted });
    }
}

/// A screen nobody sits at (an agent's: `OLO_SCREEN`) is never idle: no
/// saver, no blanking, no sleep and no lock, whatever its settings say.
/// olo-screen writes them so, but the "agent" screen started its saver
/// five minutes after an in-place restart, then locked itself with the
/// person's lock screen, and stayed locked through every restart after
/// (2026-11-07). Its lock comes only when asked for (`Request::Lock`).
pub(crate) fn unattended() -> bool {
    static UNATTENDED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *UNATTENDED.get_or_init(|| std::env::var_os("OLO_SCREEN").is_some_and(|s| !s.is_empty()))
}

impl<B: Backend> AnvilState<B> {
    pub fn select_power_mode(&mut self, mode: olo_protocol::power_mode::Mode) -> Result<(), String> {
        if !self.power.policy.modes.as_ref().is_some_and(|m| m.available.contains(&mode)) {
            return Err("This power mode is unavailable".into());
        }
        if let Some(tx) = &self.power.policy_tx {
            return tx.send(crate::power_modes::Change::Select(mode)).map_err(|_| "The power service has stopped".into());
        }
        let mut policy = self.power.policy.clone();
        if let Some(m) = &mut policy.modes {
            m.active = mode;
        }
        self.apply_power_policy(policy);
        Ok(())
    }

    pub fn apply_power_policy(&mut self, policy: olo_protocol::power_mode::State) {
        self.power.policy = policy;
        self.apply_mode_choices();
        self.power_changed();
    }

    /// The power mode in use, if it is known.
    fn mode(&self) -> Option<olo_protocol::power_mode::Mode> {
        self.power.policy.modes.as_ref().map(|m| m.active)
    }

    /// Whether the mode in use keeps the built-in display to 60 Hz, dims
    /// it at rest, and favours the app in front after input: as the mode
    /// comes, or as the person chose for it (`PowerSettings::modes`).
    fn limits_refresh(&self) -> bool {
        self.mode().is_some_and(|m| self.settings.power.limits_refresh(m))
    }

    fn dims_at_rest(&self) -> bool {
        self.mode().is_some_and(|m| self.settings.power.dims_at_rest(m))
    }

    fn boosts_after_input(&self) -> bool {
        self.mode().is_some_and(|m| self.settings.power.boosts_after_input(m))
    }

    /// What the mode in use does in the session, put in force: after the
    /// mode changed, and after the person changed what a mode does.
    pub fn apply_mode_choices(&mut self) {
        if self.power.interactive_boost && !self.boosts_after_input() {
            self.power.interactive_boost = false;
            crate::realtime::burst(false);
        }
        // (It does nothing where the display is already as wanted.)
        self.apply_saver_refresh();
        if self.power.dimmed_at_rest && !self.dims_at_rest() {
            self.power.dimmed_at_rest = false;
            if self.power.dimmed {
                self.undim("the power mode no longer dims at rest");
            }
        }
    }

    /// Cap only the panel's refresh, at the chosen resolution. Its saved
    /// display mode always describes what the person wants after Saver.
    pub fn apply_saver_refresh(&mut self) {
        // Remote Desktop takes the computer's displays out of the
        // layout. Keep the capped panel's mode until it comes back.
        if self.power.capped_panel().is_some_and(|name| self.remote_desktop.hidden.iter().any(|o| o.name() == name)) {
            return;
        }
        // Mirroring can change which panel comes first. Keep following
        // the one we capped, even if it now mirrors another display.
        let limited = self.limits_refresh();
        let capped_panel = self.power.capped_panel().and_then(|name| self.connected_outputs().find(|o| o.name() == name).cloned());
        if capped_panel.is_none() {
            self.power.panel_before_saver = None;
            if !limited {
                return;
            }
        }
        let Some(panel) = capped_panel.or_else(|| self.connected_outputs().find(|o| is_internal(&o.name())).cloned()) else { return };
        let Some(now) = panel.current_mode() else { return };
        let want = if limited {
            if now.refresh <= 60_000 {
                return;
            }
            // (A viewer's own size is listed only at the rate it has now.)
            let at_60 = smithay::output::Mode { refresh: 60_000, ..now };
            let listed = panel.modes().into_iter().filter(|m| m.size == now.size && m.refresh <= 60_000).max_by_key(|m| m.refresh);
            let Some(capped) = listed.or_else(|| self.backend_data.supports_mode(&panel, at_60).then_some(at_60)) else { return };
            capped
        } else {
            let Some((_, previous)) = self.power.panel_before_saver.as_ref() else { return };
            let previous = *previous;
            if previous.size != now.size || !self.backend_data.supports_mode(&panel, previous) {
                self.power.panel_before_saver = None;
                return;
            }
            previous
        };
        if let Err(e) = self.backend_data.set_mode(&panel, want) {
            warn!(?e, "could not apply panel refresh policy");
        } else {
            if limited {
                self.power.panel_before_saver = Some((panel.name(), now));
            } else {
                self.power.panel_before_saver = None;
            }
            self.backend_data.reset_buffers(&panel);
            self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
        }
    }

    /// Once Rescue has restored the capped panel's mode, choose the
    /// panel to cap from the new layout.
    pub(crate) fn apply_restored_mode_choices(&mut self) {
        self.power.panel_before_saver = None;
        self.apply_mode_choices();
    }

    /// An accepted mode replaces only this panel's earlier choice.
    pub fn panel_mode_chosen(&mut self, name: &str) {
        self.power.panel_before_saver.take_if(|(saved, _)| saved.as_str() == name);
        self.apply_saver_refresh();
    }

    /// Watch the presence sensor while a setting wants it (locking when
    /// the person walks away, waking when they come back), not otherwise:
    /// the watcher waits on the sensor's buffer, which says only changes.
    pub fn presence_settings(&mut self) {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        self.update_away_lock();
        let s = &self.settings.power;
        let want = self.away_delay() > 0 || s.wake_on_return || s.dim_when_looking_away;
        let p = &mut self.power;
        match (want, p.presence_stop.is_some()) {
            (true, false) => {
                let Some(tx) = p.presence_tx.clone() else { return };
                let stop = Arc::new(AtomicBool::new(false));
                let stopped = stop.clone();
                if olo_system::presence::watch(move |now| !stopped.load(Ordering::Relaxed) && tx.send(now).is_ok()).is_some() {
                    info!("watching the presence sensor");
                    p.presence_stop = Some(stop);
                } else {
                    info!("no presence sensor to watch (or Olo's rule isn't installed)");
                }
            }
            (false, true) => {
                if let Some(stop) = p.presence_stop.take() {
                    stop.store(true, Ordering::Relaxed);
                }
                (p.present, p.looked_away_since) = (None, None);
                if p.dimmed {
                    self.undim("dimming when looking away was turned off");
                }
            }
            _ => {}
        }
    }

    /// The sensor said where the person looks: the built-in display dimmed
    /// once they've looked away for [`DIM_AFTER`], back as they look again.
    /// Not while they give a talk from it (Viewer's Present): a speaker
    /// looks at the room, and at notes that must stay readable. (Walking
    /// away still locks the screen: `update_away_lock`.)
    fn attention_changed(&mut self, now: olo_system::presence::Presence) {
        let on = self.settings.power.dim_when_looking_away;
        if !(on && now.present && now.attentive == Some(false)) {
            self.power.looked_away_since = None;
            // (Gone, they come back to it dimmed; looking, it's back.)
            if self.power.dimmed && (now.attentive == Some(true) || !on) {
                self.undim("the person looks at the screen again");
            }
            return;
        }
        if self.power.looked_away_since.is_some() {
            return;
        }
        self.power.looked_away_since = Some(Instant::now());
        let _ = self.handle.insert_source(calloop::timer::Timer::from_duration(DIM_AFTER), move |_, _, state| {
            state.still_looking_away();
            calloop::timer::TimeoutAction::Drop
        });
    }

    /// [`DIM_AFTER`] has passed since they looked away: dims the display
    /// if they still do.
    fn still_looking_away(&mut self) {
        let p = &self.power;
        if p.looked_away_since.is_some_and(|t| t.elapsed() >= DIM_AFTER) && self.settings.power.dim_when_looking_away && !p.display_asleep && !p.dimmed && !self.presenting() {
            self.dim();
        }
    }

    /// Whether a talk is given on this desktop. Asked as the display is
    /// about to dim, never otherwise.
    fn presenting(&self) -> bool {
        self.socket_name.as_deref().is_some_and(|display| olo_protocol::presenting::on(display).is_some())
    }

    fn dim(&mut self) {
        let p = &mut self.power;
        p.dimmed = true;
        if let Some(level) = p.brightness {
            p.apply_brightness(level * DIM_TO);
        }
        self.dim_hdr_panel();
        info!("the person looks away: the display dimmed");
        self.power_changed();
    }

    fn dim_hdr_panel(&mut self) {
        let panel = self.connected_outputs().find(|o| self.power.default_panel(&o.name()) && in_hdr(o)).cloned();
        if let Some(panel) = panel {
            if let Err(e) = self.apply_color(&panel) {
                warn!(?e, "could not adjust panel white");
            }
            self.backend_data.wake(Some(std::slice::from_ref(&panel)));
        }
    }

    fn undim(&mut self, why: &str) {
        let p = &mut self.power;
        p.dimmed = false;
        p.looked_away_since = None;
        if let Some(level) = p.brightness
            && !p.display_asleep
        {
            p.apply_brightness(level);
        }
        self.dim_hdr_panel();
        info!("{why}: the display's brightness back");
        self.power_changed();
    }

    /// The presence sensor said something new.
    pub fn presence_changed(&mut self, now: olo_system::presence::Presence) {
        let s = self.settings.power.clone();
        self.power.present = Some(now);
        self.attention_changed(now);
        self.update_away_lock();
        if now.present && s.wake_on_return && self.power.display_asleep {
            info!("the person came back: displays awake");
            self.power_activity();
        }
    }

    fn away_delay(&self) -> u32 {
        if self.settings.security.automatic_locking() { self.settings.power.lock_when_away_seconds } else { 0 }
    }

    /// Changing the delay or resuming automatic locks starts a fresh wait.
    /// An unrelated settings save must not postpone an existing deadline.
    fn update_away_lock(&mut self) {
        let delay = self.away_delay();
        let away = self.power.present.is_some_and(|p| !p.present);
        if let Some((seconds, timer)) = self.power.away_lock {
            if away && seconds == delay {
                return;
            }
            self.handle.remove(timer);
            self.power.away_lock = None;
        }
        if !away || delay == 0 || self.lock.locked() {
            return;
        }
        let timer = calloop::timer::Timer::from_duration(Duration::from_secs(delay.into()));
        if let Ok(token) = self.handle.insert_source(timer, |_, _, state| {
            state.away_timeout();
            calloop::timer::TimeoutAction::Drop
        }) {
            self.power.away_lock = Some((delay, token));
        }
    }

    fn away_timeout(&mut self) {
        if self.power.away_lock.take().is_some() && self.away_delay() > 0 && !self.lock.locked() {
            info!("the person walked away");
            self.lock_screen();
        }
    }

    pub fn power_status(&self) -> olo_protocol::PowerStatus {
        // (The built-in display in HDR: its brightness is SDR's white.)
        let hdr = self.connected_outputs().find(|o| self.power.default_panel(&o.name()) && in_hdr(o)).map(|o| sdr_level(crate::color::applied(o).sdr_nits));
        // While a remote device is connected, neither of the computer's
        // own lights is offered: Preferences shows no slider for them
        // (REMOTE-1 has no brightness, nor the device's keyboard a light
        // Olo can set), and a request to set them is refused (`ipc`).
        let dark = self.remote_desktop.holds();
        olo_protocol::PowerStatus {
            brightness: hdr.or(self.power.brightness).filter(|_| !dark),
            keyboard_backlight: self.power.keyboard_level.filter(|_| !dark),
            screen_saver: self.saver.running(),
            locked: self.lock.locked(),
            rescue: self.rescue.is_some(),
            auto_approve_until: self.auto_approve_until(),
            seat: B::IS_SESSION,
            ..self.power.status()
        }
    }

    pub fn power_changed(&mut self) {
        self.look_at_holds();
        self.follow_sensors();
        self.send_power_change(self.power_status());
        self.remote_desktop_follow_lock();
    }

    /// Where the last thing that kept the computer awake has let go since
    /// the last look, the idle time counts from now, and so does the
    /// password lock's delay. Nobody came back, so a saver that runs stays.
    /// (Leaving the "Don't fade" corner is input, which has set the idle
    /// time itself: `saver_activity` looks at the lock.)
    fn look_at_holds(&mut self) {
        let kept = self.power.kept_awake();
        let let_go = std::mem::replace(&mut self.power.was_kept_awake, kept) && !kept;
        if let_go && !self.in_never_fade_corner() {
            self.power.last_activity = Instant::now();
        }
        self.time_saver_lock();
    }

    pub(crate) fn send_power_change(&mut self, status: PowerStatus) {
        self.backend_data.wake(None);
        self.ipc.broadcast(Event::PowerChanged { status });
    }

    /// One timer per interaction, with no per-input IPC. Move the deadline
    /// forward using the activity timestamp the idle policy already keeps.
    fn boost_interaction(&mut self) {
        if !B::IS_SESSION || self.power.interactive_boost || !self.boosts_after_input() {
            return;
        }
        const TAIL: Duration = Duration::from_millis(200);
        self.power.interactive_boost = true;
        crate::realtime::burst(true);
        let _ = self.handle.insert_source(calloop::timer::Timer::from_duration(TAIL), |_, _, state| {
            if !state.power.interactive_boost {
                return calloop::timer::TimeoutAction::Drop;
            }
            let elapsed = state.power.last_activity.elapsed();
            if elapsed < TAIL {
                return calloop::timer::TimeoutAction::ToDuration(TAIL - elapsed);
            }
            state.power.interactive_boost = false;
            crate::realtime::burst(false);
            calloop::timer::TimeoutAction::Drop
        });
    }

    /// Any input: the user is here.
    pub fn power_activity(&mut self) {
        self.boost_interaction();
        let seat = self.seat.clone();
        self.idle_notifier_state.notify_activity(&seat);
        // (A remote device's input wakes none of the computer's own
        // displays, nor its keyboard's light: `remote_desktop`. What it
        // would have lit is lit at the first input once they are back,
        // which the device's leaving makes: the panel stayed dim and the
        // keyboard dark after it. The curtain lights the panel itself
        // while it shows, `curtain_backlight`: input of the device's
        // under it lit the keyboard's light too.)
        let dark = self.remote_desktop.holds();
        let p = &mut self.power;
        p.last_activity = Instant::now();
        let relight = !dark && std::mem::take(&mut p.unlit);
        // (Whoever touches it now may not be who left it: below.)
        let came_back = p.display_asleep || p.slept || relight;
        p.slept = false;
        p.unlit |= dark && (came_back || p.dimmed);
        // (Touching anything is looking: dimmed, it's back.)
        if p.dimmed {
            p.dimmed = false;
            p.looked_away_since = None;
            if let Some(level) = p.brightness
                && !p.display_asleep
                && !dark
            {
                p.apply_brightness(level);
            }
            self.dim_hdr_panel();
            info!("input: the display's brightness back");
            self.power_changed();
        }
        let p = &mut self.power;
        if p.display_asleep {
            p.display_asleep = false;
            if !dark {
                if let Some(level) = p.brightness {
                    p.apply_brightness(level);
                }
                if let Some(level) = p.keyboard_level {
                    p.apply_keyboard(level);
                }
                info!("displays awake");
                self.backend_data.set_displays_on(true);
            }
            self.power_changed();
        } else if relight {
            if let Some(level) = p.brightness {
                p.apply_brightness(level);
            }
            if let Some(level) = p.keyboard_level {
                p.apply_keyboard(level);
            }
        }
        if came_back && !dark {
            self.panel_back_on();
        }
        self.saver_activity();
    }

    /// The built-in display, switched off at the bottom of its
    /// brightness, back on at the first step. Off lasts while whoever
    /// chose it is there: once the displays have slept for idleness (or
    /// the computer was put to sleep for it: `slept`), the first touch
    /// brings the panel back with them, so nobody comes back to a dark
    /// screen and can't tell why. (A sleep the person asked for, the lid
    /// or the power button, isn't known here: it comes back as it was.)
    fn panel_back_on(&mut self) {
        if !self.power.panel_off {
            return;
        }
        let internal = self.connected_outputs().find(|o| self.power.default_panel(&o.name())).cloned();
        match internal {
            Some(o) if in_hdr(&o) => self.step_sdr_white(&o, STEP),
            _ => self.set_brightness(STEP),
        }
    }

    /// The built-in display's backlight as the curtain over a remote
    /// session goes up (`up`) or down (`remote_desktop`). Once the
    /// displays have slept for idleness, their backlight is at 0 and a
    /// key at the computer showed the curtain unlit: it is lit at the
    /// kept brightness while the curtain shows, and back at 0 as it goes.
    /// The device's input since they slept wakes them for the session
    /// but leaves the backlight as it was (`unlit`), so that counts too:
    /// the curtain stayed dark after it. (Awake and never dimmed, the
    /// backlight was never put out.)
    pub(crate) fn curtain_backlight(&self, up: bool) {
        let p = &self.power;
        if !p.display_asleep && !p.unlit {
            return;
        }
        match (up, p.brightness) {
            (true, Some(level)) => p.apply_brightness(level),
            (true, None) => {}
            (false, _) => p.apply_brightness(0.0),
        }
    }

    /// Every [`TICK`]: turn displays off or sleep if idle long enough.
    pub fn power_tick(&mut self) {
        self.ensure_locker();
        self.power_displays_tick();
        self.saver_tick();
        let saver = self.settings.screen_saver.clone();
        if self.in_never_fade_corner() {
            self.power.last_activity = Instant::now();
        }
        let before = self.power.inhibitors.len() + self.power.keep_awake.len();
        self.power.inhibitors.retain(|(s, _)| s.is_alive());
        self.power.keep_awake.retain(|(c, _)| !c.is_dead());
        let pruned = self.power.inhibitors.len() + self.power.keep_awake.len() != before;
        self.power.keep_from_sleep.retain(|(c, _)| !c.is_dead());
        self.auto_approve_tick();
        if self.power.caffeinated_until.is_some_and(|t| SystemTime::now() >= t) {
            info!("caffeinated time is up");
            self.set_caffeinated(false, None, false);
        }
        self.look_at_holds();
        let settings = self.settings.power.clone();
        let dims_at_rest = self.dims_at_rest();
        let p = &mut self.power;
        let awake = p.kept_awake();
        if awake {
            p.last_activity = Instant::now();
        }
        // Programs watching for idle (ext-idle-notify) aren't told while
        // something keeps the machine awake.
        self.idle_notifier_state.set_is_inhibited(awake);
        let p = &mut self.power;
        let idle = p.last_activity.elapsed();
        let mut changed = pruned;
        let mut lock = false;
        let mut went_dark = false;
        let minutes = |m: u32| Duration::from_secs(m as u64 * 60);
        // On the lock screen nobody is working, so the displays go off a
        // minute after the last input. While the screen saver draws over
        // the lock screen, Power's own time applies instead: the saver locks
        // after more than a minute idle, so the lock screen's minute would
        // turn the displays off on the next tick, five seconds into the saver.
        let (display_off, sleep) = settings.idle_minutes(p.policy.on_battery);
        let display_off = if self.lock.locked() && !self.saver.running() { 1 } else { display_off };
        let saver_dim = dims_at_rest && !awake && !p.dimmed && !p.display_asleep && !p.panel_off && idle >= Duration::from_secs(30);
        if saver_dim {
            p.dimmed_at_rest = true;
            p.dimmed = true;
            if let Some(level) = p.brightness {
                p.apply_brightness(level * DIM_TO);
            }
            changed = true;
        }
        if display_off > 0 && idle >= minutes(display_off) && !p.display_asleep {
            p.display_asleep = true;
            // (The curtain over a remote session stays lit while it shows,
            // and goes dark as it goes: `curtain_backlight`.)
            if !self.remote_desktop.curtain_up() {
                p.apply_brightness(0.0);
            }
            if p.keyboard.is_some() {
                p.send(Job::KeyboardBacklight(0));
            }
            info!(?idle, "displays asleep");
            changed = true;
            went_dark = true;
            lock = settings.lock_on_display_off;
        }
        let display_asleep = p.display_asleep;
        if !p.keep_from_sleep.is_empty() {
            p.kept_from_sleep_at = Some(Instant::now());
        }
        let sleep_idle = p.kept_from_sleep_at.map_or(idle, |at| idle.min(at.elapsed()));
        if sleep > 0 && sleep_idle >= minutes(sleep) && !p.slept {
            p.slept = true;
            if p.jobs.is_some() {
                info!(?idle, "sleeping");
                p.send(Job::Suspend);
            } else {
                info!(?idle, "would sleep now (not the session)");
            }
        }
        // (A window programs watch is lost as the displays fall asleep:
        // input could wake them before the next tick.)
        if went_dark {
            self.sight_tick();
            // The key that wakes them goes on to whatever takes keys. The
            // guide its shortcut put up would take it and place a window.
            self.snap_put_away();
        }
        if display_asleep {
            self.stop_screen_saver();
        } else if saver.enabled && saver.run_minutes > 0 && idle >= minutes(saver.run_minutes) {
            self.start_screen_saver(crate::saver::Start::Idle);
        }
        lock |= self.time_saver_lock();
        if lock && self.settings.security.automatic_locking() && !self.lock.locked() {
            self.lock_screen();
        }
        if saver_dim {
            self.dim_hdr_panel();
        }
        // (The curtain over a remote session goes dark by itself.)
        if went_dark && !self.remote_desktop.curtain_up() {
            self.backend_data.set_displays_on(false);
        }
        if changed {
            self.power_changed();
        }
    }

    /// Caffeinated mode on (until turned off, or for `minutes`; through
    /// lid closes with `lid`) or off.
    pub fn set_caffeinated(&mut self, on: bool, minutes: Option<u32>, lid: bool) {
        let until = minutes.filter(|_| on).map(|m| SystemTime::now() + Duration::from_secs(m as u64 * 60));
        let lid = on && lid;
        let p = &mut self.power;
        if p.caffeinated == on && p.caffeinated_lid == lid && until.is_none() && p.caffeinated_until.is_none() {
            return;
        }
        if p.caffeinated != on || p.caffeinated_lid != lid {
            p.send(Job::Caffeinate { on, lid });
        }
        p.caffeinated = on;
        p.caffeinated_lid = lid;
        p.caffeinated_until = until;
        info!(on, ?minutes, lid, "caffeinated");
        if on {
            self.power_activity();
        }
        self.power_changed();
    }

    /// `output`'s brightness as it shows: in HDR, SDR's white
    /// ([`sdr_level`]), else its backlight's or its own control's.
    pub fn level_of(&self, output: &smithay::output::Output) -> Option<f32> {
        if in_hdr(output) {
            return Some(sdr_level(crate::color::applied(output).sdr_nits));
        }
        self.power.brightness_for(&output.name())
    }

    /// The built-in display's brightness (kept for it), as the person
    /// sets it.
    pub fn set_brightness(&mut self, level: f32) {
        self.set_brightness_by(level, true);
    }

    /// The built-in display's brightness, set by the person (`chosen`: the
    /// keys, the slider) or by the room's light (sensors.rs).
    pub fn set_brightness_by(&mut self, level: f32, chosen: bool) {
        let level = level.clamp(0.0, 1.0);
        let internal = self.connected_outputs().find(|o| self.power.default_panel(&o.name())).cloned();
        if chosen && let Some(o) = &internal {
            self.brightness_chosen(&o.name(), level);
        }
        // In HDR its backlight does nothing: SDR's white, as the keys
        // move ([`sdr_level`]).
        if let Some(o) = internal.as_ref().filter(|o| in_hdr(o)) {
            self.set_sdr_level(&o.clone(), level);
            return;
        }
        let Some(_) = self.power.brightness else { return };
        self.power.brightness = Some(level);
        if !self.power.display_asleep {
            self.power.apply_brightness(level);
        }
        if let Some(o) = internal {
            self.keep_brightness(&o, level);
        }
        self.set_panel_off(off_at(level));
        self.power_changed();
        // A display's brightness is part of what's said of the displays
        // (`OutputInfo::brightness`): whoever shows it is told. (Untold,
        // Preferences' slider went back to the level it had before.)
        self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
    }

    /// SDR's white at `level` as the person set it (the keys, the slider):
    /// on the sensors' panel, while it follows the light, a fade under way
    /// ends and their bias from the light is kept, as without HDR
    /// (`brightness_chosen`). Without this, a key in HDR was undone by
    /// the next change of the light.
    fn set_sdr_level_chosen(&mut self, output: &smithay::output::Output, level: f32) {
        self.brightness_chosen(&output.name(), level.clamp(0.0, 1.0));
        self.set_sdr_level(output, level);
    }

    /// The brightness of a display in HDR: SDR's white at `level`
    /// ([`sdr_nits_at`]), kept for the display; the built-in panel's
    /// bottom is off here too (in HDR its backlight isn't what's moved,
    /// and the least of SDR's white is still light).
    fn set_sdr_level(&mut self, output: &smithay::output::Output, level: f32) {
        let key = crate::desktop::display_key(output);
        self.settings.display.config_mut(&key, &output.name()).sdr_nits = Some(sdr_nits_at(level));
        if let Err(e) = self.apply_color(output) {
            warn!("SDR's white on {}: {e}", output.name());
        }
        // Saved on the next tick (keys repeat, a slider is dragged).
        self.power.save_brightness_later();
        if self.power.default_panel(&output.name()) {
            self.set_panel_off(off_at(level));
            self.power_changed();
        }
        self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
        self.remote_displays_changed();
    }

    /// The built-in display switched off (its brightness at the bottom),
    /// or back on.
    fn set_panel_off(&mut self, off: bool) {
        if self.power.panel_off == off {
            return;
        }
        self.power.panel_off = off;
        // (A monitor set to Off lights while this panel is dark, if no
        // other screen is lit: `apply_mirroring`. It also syncs the panel.)
        self.apply_mirroring();
        self.sync_lid_panel();
        // (Locked: the keyboard to the password box, which moved.)
        self.lock_guard_focus();
    }

    /// Whether `output` is dark whatever it is set to: the built-in
    /// panel the brightness slider has put at the bottom. Such a screen
    /// isn't counted as lit. (Not one under the closed lid: with every
    /// monitor set to Off, closing it leaves no screen the person chose,
    /// and the computer sleeps as logind has it, no monitor lit.)
    pub(crate) fn dark_anyway(&self, output: &smithay::output::Output) -> bool {
        let name = output.name();
        is_internal(&name) && self.power.panel_off && self.power.default_panel(&name)
    }

    /// Backlights still belong to their connectors while the lid hides them.
    fn connected_outputs(&self) -> impl Iterator<Item = &smithay::output::Output> {
        self.space.outputs().chain(self.mirrors.iter()).chain(self.lid_hidden.iter())
    }

    /// Turning off the last active monitor can make logind suspend a
    /// laptop whose lid is already closed. Keep the inhibitor until unplug.
    pub(crate) fn sync_lid_inhibit(&mut self) {
        self.set_lid_inhibit(false);
    }

    /// Take logind's lid switch again: logind dropped the old lock when
    /// it restarted, and the switch has to be held before the next lid press.
    pub(crate) fn reassert_lid_inhibit(&mut self) {
        self.set_lid_inhibit(true);
    }

    /// Feed logind's lid reports and wake/return refreshes into the
    /// compositor's event loop.
    pub(crate) fn watch_lid_events(&mut self, lid_rx: smithay::reexports::calloop::channel::Channel<bool>, again_rx: smithay::reexports::calloop::channel::Channel<()>) {
        if let Err(e) = self.handle.insert_source(lid_rx, |event, _, state| {
            if let smithay::reexports::calloop::channel::Event::Msg(closed) = event {
                state.lid_changed(closed);
            }
        }) {
            warn!("can't receive lid changes: {e}");
        }
        if let Err(e) = self.handle.insert_source(again_rx, |event, _, state| {
            if let smithay::reexports::calloop::channel::Event::Msg(()) = event {
                state.reassert_lid_inhibit();
            }
        }) {
            warn!("can't receive logind returns: {e}");
        }
    }

    fn set_lid_inhibit(&mut self, renew: bool) {
        let external = self.backend_data.external_connector_connected() || self.connected_outputs().any(|o| is_outside_connector(&o.name()));
        let confirmed = self.power.lid_ok.load(std::sync::atomic::Ordering::Relaxed);
        if renew || self.power.lid_external != external || !confirmed {
            self.power.lid_external = external;
            self.power.send(Job::LidSwitch { hold: external, renew });
        }
    }

    pub fn lid_changed(&mut self, closed: bool) {
        if self.power.lid_closed != closed {
            self.power.lid_closed = closed;
            self.displays_changed();
            // (Which screen stays lit with every monitor Off depends on
            // the lid too: `remap_mirrors`.)
            self.apply_mirroring();
        }
    }

    pub fn sync_lid_panel(&mut self) {
        // One lid covers every panel. The brightness slider controls only
        // the default one, even before discovery has named its connector.
        let panels: Vec<_> = self.connected_outputs().filter(|o| is_internal(&o.name())).cloned().collect();
        let default = panels.iter().find(|o| self.power.default_panel(&o.name()));
        for output in &panels {
            // (Dark, too, while switched off in Preferences ▸ Display:
            // neither the lid opening nor the brightness brings it back.)
            let dark = self.power.lid_closed || (self.power.panel_off && Some(output) == default) || self.displays_off.contains(output);
            self.set_output_on(output, !dark);
        }
    }

    /// `output` switched on or off. Switched off, a window shown on it
    /// that programs watch is lost at once (`sight_tick`): on again
    /// before the next tick, it would have been missed.
    /// Whether it was: a display whose picture can't be cleared stays
    /// on (`Backend::set_output_on`).
    pub fn set_output_on(&mut self, output: &smithay::output::Output, on: bool) -> bool {
        let done = self.backend_data.set_output_on(output, on);
        if !on && done {
            self.sight_tick();
        }
        done
    }

    pub fn lid_closed(&self) -> bool {
        self.power.lid_closed
    }

    /// SDR's white was set for `output` in cd/m² (Preferences'
    /// "Everything else's brightness"): in HDR that is its brightness, so
    /// the built-in panel, switched off at the bottom of it, is back on
    /// with any light above the least, and the power status says the
    /// level.
    pub fn sdr_white_set(&mut self, output: &smithay::output::Output) {
        if !self.power.default_panel(&output.name()) || !in_hdr(output) {
            return;
        }
        if !off_at(sdr_level(crate::color::applied(output).sdr_nits)) {
            self.set_panel_off(false);
        }
        self.power_changed();
    }

    /// Any display's brightness, by connector (kept for it).
    pub fn set_output_brightness(&mut self, connector: &str, level: f32) -> Result<(), String> {
        self.set_output_brightness_by(connector, level, true)
    }

    /// `connector`'s brightness, set by the person (`chosen`: the keys,
    /// the slider) or by the room's light (sensors.rs).
    pub fn set_output_brightness_by(&mut self, connector: &str, level: f32, chosen: bool) -> Result<(), String> {
        let level = level.clamp(0.0, 1.0);
        // In HDR, any display's is SDR's white: what the keys move.
        let hdr = self.connected_outputs().find(|o| o.name() == connector && in_hdr(o)).cloned();
        if let Some(o) = hdr {
            if chosen {
                self.set_sdr_level_chosen(&o, level);
            } else {
                self.set_sdr_level(&o, level);
            }
            return Ok(());
        }
        if self.power.default_panel(connector) && self.power.brightness.is_some() {
            self.set_brightness_by(level, chosen);
            return Ok(());
        }
        if chosen {
            self.brightness_chosen(connector, level);
        }
        let Some(e) = self.power.others.iter_mut().find(|e| e.output == connector) else {
            return Err(format!("{connector}'s brightness can't be set from here"));
        };
        e.level = level;
        let control = e.control.clone();
        control.set_level(&self.power, level);
        let output = self.connected_outputs().find(|o| o.name() == connector).cloned();
        if let Some(o) = output {
            self.keep_brightness(&o, level);
        }
        self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
        self.remote_displays_changed();
        Ok(())
    }

    fn keep_brightness(&mut self, o: &smithay::output::Output, level: f32) {
        let key = crate::desktop::display_key(o);
        let name = o.name();
        self.settings.display.config_mut(&key, &name).brightness = Some(level);
        if let Some(r) = &mut self.rescue {
            // GetSettings reads the person's own settings even while Rescue is open.
            r.real.display.config_mut(&key, &name).brightness = Some(level);
        }
        self.power.save_brightness_later();
    }

    /// Start discovery when a display arrives, then retry on the existing
    /// power ticks while USB devices and udev records catch up.
    pub(crate) fn discover_brightness(&mut self) {
        let mut names: Vec<_> = self.connected_outputs().map(|o| (o.name(), o.user_data().get::<DrmConnector>().cloned())).collect();
        names.sort();
        if names == self.power.looked.0 {
            return;
        }
        self.power.others.retain(|e| names.iter().any(|(name, _)| *name == e.output));
        self.power.looked = (names, Instant::now());
        self.apply_saver_refresh();
        self.find_brightness();
    }

    fn find_brightness(&mut self) {
        let connectors = self.power.looked.0.clone();
        if self.power.jobs.is_some() {
            self.power.send(Job::FindDisplays(connectors));
        } else {
            // Name the simulated panel too, so discovery restores its
            // saved level when a headless session reloads.
            let names = connectors.iter().map(|(name, _)| name);
            let primary = names.clone().find(|name| is_internal(name)).cloned();
            let others = names.filter(|name| Some(*name) != primary.as_ref()).map(|name| DisplayLevel { output: name.clone(), level: 1.0, control: Control::Simulated }).collect();
            let primary = primary.map_or(PrimaryPanel::Automatic, PrimaryPanel::Output);
            self.displays_found(Displays { connectors, primary, backlight: Some(Control::Simulated), others });
        }
    }

    fn power_displays_tick(&mut self) {
        if self.power.jobs.is_some() && !self.power.looked.0.is_empty() && self.power.looked.1.elapsed() <= LOOK_FOR + TICK {
            self.find_brightness();
        }
        self.save_pending_brightness();
    }

    /// Batch slider drags and repeated key presses until the next power tick or a clean exit.
    pub(crate) fn save_pending_brightness(&mut self) {
        if std::mem::take(&mut self.power.unsaved) {
            self.settings_writer.save(self.rescue.as_ref().map_or(&self.settings, |r| &r.real));
        }
    }

    /// Keep a level changed by the user during discovery. Restore saved
    /// levels only for new controls or a changed panel assignment.
    pub(crate) fn displays_found(&mut self, found: Displays) {
        if found.connectors != self.power.looked.0 {
            return;
        }
        let mut changed = false;
        if found.primary != self.power.primary || found.backlight != self.power.backlight {
            self.set_panel_off(false);
            self.power.primary = found.primary;
            self.power.backlight = found.backlight;
            self.power.brightness = None;
            if self.power.backlight.is_some() {
                let output = self.connected_outputs().find(|o| self.power.default_panel(&o.name()));
                let level = output.map(|o| starting_level(self.settings.display.brightness_for(&crate::desktop::display_key(o), &o.name())));
                self.power.brightness = level;
                if let Some(level) = level
                    && !self.power.display_asleep
                {
                    self.power.apply_brightness(if self.power.dimmed { level * DIM_TO } else { level });
                }
            }
            self.power_changed();
            changed = true;
        }
        let mut others = found.others;
        for e in &mut others {
            if let Some(old) = self.power.others.iter().find(|old| old.output == e.output && old.control == e.control) {
                e.level = old.level;
                continue;
            }
            let Some(o) = self.connected_outputs().find(|o| o.name() == e.output) else { continue };
            let kept = self.settings.display.brightness_for(&crate::desktop::display_key(o), &e.output);
            let level = if is_internal(&e.output) { starting_level(kept) } else { kept };
            if (level - e.level).abs() > 0.005 {
                e.control.set_level(&self.power, level);
            }
            e.level = level;
        }
        if others != self.power.others {
            self.power.others = others;
            changed = true;
        }
        if changed {
            self.ipc.broadcast(Event::OutputsChanged { outputs: self.output_infos() });
            self.remote_displays_changed();
        }
    }

    /// Keep the screens awake while `conn` stays open (`KeepAwake`). With
    /// `sleep_only`, keep only the computer from sleeping for idleness:
    /// the screens dim, turn off and lock on their own timers, and
    /// nothing wakes them now.
    pub fn keep_awake(&mut self, conn: &std::rc::Rc<crate::ipc::Conn>, why: String, sleep_only: bool) {
        if sleep_only {
            info!(why, "kept from sleeping by a program");
            self.power.keep_from_sleep.push((conn.clone(), why));
            return;
        }
        info!(why, "kept awake by a program");
        self.power.keep_awake.push((conn.clone(), why));
        self.power_activity();
        self.power_changed();
    }

    /// An IPC connection closed: what it kept awake isn't.
    pub fn ipc_closed(&mut self, conn: &std::rc::Rc<crate::ipc::Conn>) {
        if self.approving.as_ref().is_some_and(|check| std::rc::Rc::ptr_eq(&check.conn, conn)) {
            self.approving = None;
        }
        if let Some(a) = self.auto_approve.as_mut() {
            a.cancel_unlock(conn);
        }
        self.display_trials_closed(conn);
        self.grabs_closed(conn);
        self.roster_closed(conn);
        self.input_closed(conn);
        self.ipc.put_down.closed(conn);
        self.key_repeat_forget(conn);
        let before = self.power.keep_awake.len();
        self.power.keep_awake.retain(|(c, _)| !std::rc::Rc::ptr_eq(c, conn));
        if self.power.keep_awake.len() != before {
            self.power_changed();
        }
        self.power.keep_from_sleep.retain(|(c, _)| !std::rc::Rc::ptr_eq(c, conn));
    }

    /// A connection that owned its synthetic input ended
    /// (`Request::OwnInput`): what it still had down is let go, the last
    /// pressed first, as its own letting go would have been taken.
    pub fn input_closed(&mut self, conn: &std::rc::Rc<crate::ipc::Conn>) {
        let Some(at) = self.ipc.owned_input.iter().position(|(who, _)| std::rc::Rc::ptr_eq(who, conn)) else { return };
        let (_, held) = self.ipc.owned_input.swap_remove(at);
        let hand = crate::swipe::Hand::Owner(std::rc::Rc::downgrade(conn));
        self.cancel_owned_touches(&hand);
        if !held.is_empty() {
            info!(held = held.len(), "a connection that owned its input ended with it down: let go");
            for what in held.into_iter().rev() {
                self.deliver_synthetic(what.release(), hand.clone(), None);
            }
            self.backend_data.wake(None);
        }
    }

    pub fn idle_inhibit(&mut self, surface: WlSurface, on: bool) {
        // A surface can have several independent inhibitor objects.
        // Count it once for Deskbar until the last object is destroyed.
        let held = &mut self.power.inhibitors;
        let index = held.iter().position(|(s, _)| *s == surface);
        if on {
            if let Some(i) = index {
                held[i].1 += 1;
                return;
            }
            held.push((surface, 1));
            self.power_activity();
        } else if let Some(i) = index {
            held[i].1 -= 1;
            if held[i].1 != 0 {
                return;
            }
            held.swap_remove(i);
        } else {
            return;
        }
        self.power_changed();
    }

    /// A surface is gone. A program that ends without destroying its
    /// inhibitor says no more than this.
    pub fn inhibitor_gone(&mut self, surface: &WlSurface) {
        if let Some(i) = self.power.inhibitors.iter().position(|(s, _)| s == surface) {
            self.power.inhibitors.swap_remove(i);
            self.power_changed();
        }
    }

    /// Brightness, volume and playback keys, and the keys that open a
    /// program. True if `key` was one (then it is not passed to clients;
    /// both press and release are taken).
    pub fn media_key(&mut self, key: u32, pressed: bool) -> bool {
        // (While a remote device has the session, the computer's own
        // keyboard reaches nothing: these keys are the device's, or a
        // program's synthetic ones.)
        if self.remote_desktop.holds() && keys::THE_COMPUTERS.contains(&key) {
            return true;
        }
        if self.playback_key(key, pressed) {
            return true;
        }
        // The keys that open a program (or the overview) open nothing where
        // programs mustn't open (`program_key_live`). The others,
        // brightness, volume and the playback keys, are as useful there.
        let opens_a_program = matches!(key, keys::SWITCH_VIDEO_MODE | keys::EMOJI_PICKER | keys::NOTIFICATION_CENTER | keys::SCALE | keys::SEARCH | keys::CONFIG | keys::FILE);
        // One of these goes to a program that captured the keyboard, as its
        // letters do. So does its release, wherever the keyboard is by then.
        if opens_a_program && (pressed && self.keymap.captured() || self.keymap.is_held(&[key])) {
            return false;
        }
        // (Release keyboard capture can't be on one of the others, as it
        // would never work: `shortcuts::release_keys` knows them by the
        // same list.)
        if !opens_a_program && !olo_protocol::shortcuts::HARDWARE_KEYS.contains(&key) {
            return false;
        }
        let action: fn(&mut Self) = match key {
            keys::BRIGHTNESS_UP => |s| s.step_brightness(STEP),
            keys::BRIGHTNESS_DOWN => |s| s.step_brightness(-STEP),
            keys::VOLUME_UP => |s| s.volume_key(Job::Volume(STEP)),
            keys::VOLUME_DOWN => |s| s.volume_key(Job::Volume(-STEP)),
            keys::MUTE => |s| s.volume_key(Job::ToggleMute),
            keys::MIC_MUTE => |s| s.volume_key(Job::ToggleMicMute),
            keys::RFKILL => |s| s.volume_key(Job::ToggleAirplane),
            keys::CAMERA_ACCESS_TOGGLE => |s| s.camera_key(),
            keys::SWITCH_VIDEO_MODE => |s| s.spawn_program("olo-preferences", &["display"]),
            keys::EMOJI_PICKER => |s| s.spawn_program("olo-emoji-picker", &["--toggle"]),
            keys::NOTIFICATION_CENTER => |s| s.spawn_program("olo-notifications", &["--history"]),
            keys::SCALE => |s| s.toggle_overview(),
            keys::SEARCH => |s| s.spawn_program("olo-palette", &["--toggle"]),
            keys::CONFIG => |s| s.spawn_program("olo-preferences", &[]),
            keys::FILE => |s| s.spawn_program("olo-tracker", &[]),
            keys::SLEEP => |s| {
                if s.power.jobs.is_some() {
                    s.power.send(Job::Suspend);
                } else {
                    info!("sleep key (simulated: not the session)");
                }
            },
            keys::KBD_UP => |s| s.step_keyboard(STEP),
            keys::KBD_DOWN => |s| s.step_keyboard(-STEP),
            keys::KBD_TOGGLE => |s| {
                let Some(level) = s.power.keyboard_level else { return };
                let next = if level > 0.0 {
                    s.power.keyboard_was = level;
                    0.0
                } else {
                    s.power.keyboard_was.max(STEP)
                };
                s.set_keyboard_backlight(next);
                s.show_indicator(crate::osd::Indicator::KeyboardBacklight(next));
            },
            _ => return false,
        };
        if pressed && opens_a_program {
            // (A group of shortcuts waiting for its second key waits no
            // more: the key was no part of it.)
            self.chord_let_go();
        }
        if pressed && (!opens_a_program || self.program_key_live(key)) {
            action(self);
        }
        true
    }

    /// A playback key's command, sent to the player it is for. True if
    /// `key` was one and was taken. Outside the person's session no player
    /// is followed, because a headless screen without a bus of its own
    /// shares the person's bus, and a key there would stop their music.
    /// The window with the keyboard gets the key there.
    fn playback_key(&self, key: u32, pressed: bool) -> bool {
        use olo_system::media::Command;
        let command = match key {
            keys::PLAY_PAUSE => Command::PlayPause,
            keys::PLAY_CD | keys::PLAY => Command::Play,
            keys::PAUSE_CD => Command::Pause,
            keys::STOP_CD => Command::Stop,
            keys::NEXT_SONG => Command::Next,
            keys::PREVIOUS_SONG => Command::Previous,
            _ => return false,
        };
        let Some(remote) = &self.power.media else { return false };
        if pressed {
            remote.send(command);
        }
        true
    }

    /// Bluetooth headphones told whether music plays, and their play and
    /// pause sent to the player as the playback keys are, while the
    /// setting is on (Preferences ▸ Bluetooth). Only in the person's
    /// session, and only while it has the seat, as the keys are: BlueZ
    /// gives headphones one player, so a session left in the background
    /// (another person's) would take their play and pause from the one in
    /// front.
    pub fn headphones_settings(&mut self) {
        let on = self.settings.headphones_pause() && self.backend_data.has_the_seat() && !crate::desktop::greeter_session();
        if let Some(remote) = &mut self.power.media {
            remote.headphones(on);
        }
    }

    /// Whether `key` may open its program or the overview. Not where
    /// command shortcuts can't start (`keyboard_free_for`): over the lock
    /// screen, in the login screen's session or in Olo Rescue, nor while
    /// a layer, a menu or a window that inhibits shortcuts has the
    /// keyboard. The Palette's and the emoji picker's own keys still put
    /// them away. Nor while a login layer shows, whether or not the
    /// session says it is the login screen's.
    fn program_key_live(&self, key: u32) -> bool {
        let own = match key {
            keys::SEARCH => Some(PALETTE_LAYER),
            keys::EMOJI_PICKER => Some(EMOJI_PICKER_LAYER),
            _ => None,
        };
        self.keyboard_free_for(own) && !self.space.outputs().any(|o| smithay::desktop::layer_map_for_output(o).layers().any(|l| l.namespace() == LOGIN_LAYER))
    }

    /// The camera key. Olo's root service read the same press from the
    /// keyboard and switches the cameras (apps/camera-key): app_server
    /// only shows what came of it, as the service records it. Where the
    /// service isn't followed yet (installed since Olo started), it's
    /// followed from now, this press's outcome included; where it isn't
    /// installed, that's said. Pretended without a session.
    pub fn camera_key(&mut self) {
        if self.power.jobs.is_none() {
            self.power.camera_off = !self.power.camera_off;
            info!(off = self.power.camera_off, "camera key (simulated)");
            let outcome = if self.power.camera_off { olo_system::camera::Outcome::Off } else { olo_system::camera::Outcome::On };
            self.show_indicator(crate::osd::Indicator::Camera(crate::osd::CameraKey::Did(outcome)));
            return;
        }
        if self.power.camera_watched || self.watch_camera(true) {
            return;
        }
        self.power.send(Job::CameraUnserved);
    }

    /// At start: the camera service's outcomes followed, where it's
    /// installed (the session's only).
    pub fn follow_camera_service(&mut self) {
        if self.power.jobs.is_some() {
            self.watch_camera(false);
        }
    }

    /// Follows the camera service's outcomes (`camera::watch`), each shown
    /// as the indicator; `recent` shows one written in the last moments
    /// too (a press the service took before this began). False where the
    /// service isn't installed.
    pub fn watch_camera(&mut self, recent: bool) -> bool {
        let (tx, rx) = calloop::channel::channel();
        let run = std::path::Path::new(olo_system::camera::RUN);
        if let Err(e) = olo_system::camera::watch(run, recent.then_some(CAMERA_RECENT), move |press, outcome| tx.send((press, outcome)).is_ok()) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!("the camera service's outcomes can't be followed ({e})");
            }
            return false;
        }
        let inserted = self.handle.insert_source(rx, |event, _, state| {
            if let calloop::channel::Event::Msg((press, outcome)) = event {
                info!(press, ?outcome, "camera key");
                state.show_indicator(crate::osd::Indicator::Camera(crate::osd::CameraKey::Did(outcome)));
            }
        });
        self.power.camera_watched = inserted.is_ok();
        self.power.camera_watched
    }

    /// Toggle the manual setting under the same lock as Deskbar's menu.
    /// A second key press sees the result of the first.
    pub fn toggle_do_not_disturb(&mut self) {
        let feedback = self.power.feedback.clone();
        olo_kit_base::notify::settings::edit(
            |n| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                n.dnd = !(n.dnd && n.dnd_until.is_none_or(|t| now < t));
                n.dnd_until = None;
            },
            move |result| {
                if let Ok(n) = result {
                    let _ = feedback.send(crate::osd::Indicator::DoNotDisturb { on: n.dnd });
                }
            },
        );
    }

    /// The brightness keys: the display under the pointer if we can set
    /// its brightness, else the built-in one. A display in HDR has its
    /// SDR white moved instead (`step_sdr_white`).
    fn step_brightness(&mut self, delta: f32) {
        // Snap to the step grid so up then down returns exactly.
        let step = |level: f32| (((level + delta) / STEP).round() * STEP).clamp(0.0, 1.0);
        let pointer = self.pointer.current_location();
        let under_output = self.space.output_under(pointer).next().cloned();
        let internal = self.connected_outputs().find(|o| self.power.default_panel(&o.name())).cloned();
        let hdr = in_hdr;
        if let Some(o) = under_output.as_ref().filter(|o| hdr(o)) {
            return self.step_sdr_white(&o.clone(), delta);
        }
        let under = under_output.map(|o| o.name());
        if under.as_deref().is_none_or(|n| self.power.display_brightness(n).is_none())
            && let Some(o) = internal.filter(|o| hdr(o))
        {
            return self.step_sdr_white(&o, delta);
        }
        if let Some(name) = under
            && let Some(level) = self.power.display_brightness(&name)
        {
            let level = step(level);
            let _ = self.set_output_brightness(&name, level);
            self.show_indicator(crate::osd::Indicator::Brightness(level));
        } else if let Some(level) = self.power.brightness {
            let level = step(level);
            self.set_brightness(level);
            self.show_indicator(crate::osd::Indicator::Brightness(level));
        }
    }

    /// In HDR a display shows light as it's sent, and the built-in
    /// panel's backlight does nothing (the ThinkPad's OLED ignored it):
    /// the brightness keys move SDR's white instead, everything that isn't
    /// HDR, as Preferences' "Everything else's brightness" does, by even
    /// steps of light (a log scale from `MIN_SDR_NITS` to `MAX_SDR_NITS`),
    /// shown on the brightness indicator and kept for the display.
    fn step_sdr_white(&mut self, output: &smithay::output::Output, delta: f32) {
        let level = sdr_level(crate::color::applied(output).sdr_nits);
        let level = (((level + delta) / STEP).round() * STEP).clamp(0.0, 1.0);
        self.set_sdr_level_chosen(output, level);
        self.show_indicator(crate::osd::Indicator::Brightness(level));
    }

    /// A keyboard-light key: a step of the light's own where it has few
    /// (`backlight::step`), else a sixteenth.
    fn step_keyboard(&mut self, delta: f32) {
        if let Some(level) = self.power.keyboard_level {
            let max = self.power.keyboard.as_ref().map_or(0, |k| k.max);
            let level = olo_system::backlight::step(level, delta > 0.0, max, STEP);
            self.set_keyboard_backlight(level);
            self.show_indicator(crate::osd::Indicator::KeyboardBacklight(level));
        }
    }

    pub(crate) fn listen_to_keyboard_light(&mut self) {
        if let Some(changed) = self.power.keyboard_changed.take() {
            let _ = self.handle.insert_source(changed, |event, _, state| {
                if let calloop::channel::Event::Msg(raw) = event {
                    state.keyboard_changed_by_hardware(raw);
                }
            });
        }
    }

    /// The keyboard's light changed by its hardware (`raw`, of its own
    /// levels): kept as the level, so waking the displays doesn't put the
    /// one before back, and shown as the light keys show theirs.
    pub fn keyboard_changed_by_hardware(&mut self, raw: u32) {
        let Some(k) = &self.power.keyboard else { return };
        // (Without a level, the first read failed: this one is the first
        // Olo knows.)
        let before = self.power.keyboard_level;
        // (Olo's own writes come back as the same raw level: nothing new.)
        if before.is_some_and(|before| olo_system::backlight::to_raw(before, k.max) == raw) {
            return;
        }
        let level = olo_system::backlight::to_level(raw, k.max);
        info!(raw, "the keyboard's light changed by its hardware");
        if let Some(before) = before.filter(|before| *before > 0.0) {
            self.power.keyboard_was = before;
        }
        self.power.keyboard_level = Some(level);
        self.show_indicator(crate::osd::Indicator::KeyboardBacklight(level));
        self.power_changed();
    }

    pub fn set_keyboard_backlight(&mut self, level: f32) {
        let Some(_) = self.power.keyboard_level else { return };
        let level = level.clamp(0.0, 1.0);
        self.power.keyboard_level = Some(level);
        if !self.power.display_asleep {
            self.power.apply_keyboard(level);
        }
        self.power_changed();
    }

    fn volume_key(&mut self, job: Job) {
        if self.power.jobs.is_some() {
            self.power.send(job);
        } else if matches!(job, Job::ToggleMicMute) {
            // Not the session: pretend.
            self.power.mic_muted = !self.power.mic_muted;
            info!(muted = self.power.mic_muted, "microphone key (simulated)");
            self.show_indicator(crate::osd::Indicator::Microphone { muted: self.power.mic_muted });
        } else if matches!(job, Job::ToggleAirplane) {
            // Not the session: the radios are left alone; pretend.
            self.power.airplane = !self.power.airplane;
            info!(on = self.power.airplane, "airplane key (simulated)");
            self.show_indicator(crate::osd::Indicator::Airplane { on: self.power.airplane });
        } else if let Some((level, muted)) = self.power.volume {
            // Not the session: the sound server is left alone; pretend.
            let v = match job {
                Job::Volume(d) => (((level + d) / STEP).round() * STEP).clamp(0.0, 1.0),
                _ => level,
            };
            // A volume key unmutes, as the sound server does.
            let muted = match job {
                Job::ToggleMute => !muted,
                _ => false,
            };
            self.power.volume = Some((v, muted));
            info!(level = v, muted, "volume key (simulated)");
            self.show_indicator(crate::osd::Indicator::Volume { level: v, muted });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "udev")]
    #[test]
    fn a_surface_stays_awake_until_its_last_inhibitor_goes() {
        use crate::{input_handler::touch_input_tests::Window, test_panels::{Rig, isolated}};
        use smithay::wayland::idle_inhibit::IdleInhibitHandler;

        isolated("power::tests::a_surface_stays_awake_until_its_last_inhibitor_goes", || {
            let mut rig = Rig::start();
            let _window = Window::framed(&mut rig, 0);
            let surface = rig.state.space.elements().next().unwrap().wl_surface().unwrap().into_owned();
            rig.state.inhibit(surface.clone());
            rig.state.inhibit(surface.clone());
            assert_eq!(rig.state.power_status().app_inhibitors, 1);
            rig.state.uninhibit(surface.clone());
            assert_eq!(rig.state.power_status().app_inhibitors, 1);
            rig.state.uninhibit(surface);
            assert_eq!(rig.state.power_status().app_inhibitors, 0);
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_capped_preview_needs_keep_before_the_panel_can_speed_up_again() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{
            ModePreview, OutputConfig, OutputEdit, Reply, Request,
            power_mode::{Mode, Modes, State},
        };
        isolated("power::tests::a_capped_preview_needs_keep_before_the_panel_can_speed_up_again", || {
            let mut rig = Rig::start();
            let panel = rig.panels[0].clone();
            let slow = panel.current_mode().unwrap();
            let fast = smithay::output::Mode { refresh: 120_000, ..slow };
            panel.add_mode(fast);
            let attachment = rig.state.output_infos().into_iter().find(|o| o.name == panel.name()).unwrap().attachment.unwrap();
            for keep in [false, true] {
                let (prefs, _peer) = crate::ipc::Conn::test_pair();
                let modes = Modes { active: Mode::PowerSaver, available: Mode::ALL.to_vec(), degraded: None, drivers: vec![] };
                rig.state.apply_power_policy(State { modes: Some(modes), ..Default::default() });
                let config = OutputConfig { mode: Some(olo_protocol::Mode { width: fast.size.w, height: fast.size.h, refresh: fast.refresh }), ..Default::default() };
                let id = [19; 16];
                let try_it = OutputEdit::Configure { config, preview: Some(ModePreview { id, revert: false }), refresh_only: true, source: None };
                assert_eq!(rig.state.handle_ipc(try_it.request(panel.name(), Some(attachment)), &prefs), Some(Reply::Ok));
                assert_eq!(panel.current_mode(), Some(slow));
                if keep {
                    assert_eq!(rig.state.handle_ipc(Request::KeepOutputPreview { name: panel.name(), attachment, id }, &prefs), Some(Reply::Ok));
                }
                rig.state.ipc_closed(&prefs);
                rig.state.apply_power_policy(State::default());
                assert_eq!(panel.current_mode(), Some(if keep { fast } else { slow }));
            }
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_rejected_refresh_restore_can_retry_at_the_same_resolution() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::power_mode::{Mode, Modes, State};
        isolated("power::tests::a_rejected_refresh_restore_can_retry_at_the_same_resolution", || {
            let mut rig = Rig::start();
            let panel = rig.panels[0].clone();
            let slow = panel.current_mode().unwrap();
            let fast = smithay::output::Mode { refresh: 120_000, ..slow };
            panel.add_mode(fast);
            panel.change_current_state(Some(fast), None, None, None);
            let saver = || State { modes: Some(Modes { active: Mode::PowerSaver, available: Mode::ALL.to_vec(), degraded: None, drivers: vec![] }), ..Default::default() };
            rig.state.apply_power_policy(saver());
            assert_eq!(panel.current_mode(), Some(slow));
            rig.state.backend_data.refused_refresh = Some(fast.refresh);
            rig.state.apply_power_policy(State::default());
            assert_eq!(panel.current_mode(), Some(slow));
            rig.state.backend_data.refused_refresh = None;
            rig.state.apply_mode_choices();
            assert_eq!(panel.current_mode(), Some(fast));

            rig.state.apply_power_policy(saver());
            let smaller = smithay::output::Mode { size: (slow.size.w - 100, slow.size.h).into(), ..slow };
            panel.add_mode(smaller);
            panel.change_current_state(Some(smaller), None, None, None);
            rig.state.backend_data.allow_resolution_change = true;
            rig.state.apply_power_policy(State::default());
            assert_eq!(panel.current_mode(), Some(smaller), "restoring a refresh rate must not undo a resolution change");
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn saver_restores_the_panel_that_became_a_mirror() {
        mirror_during_saver("power::tests::saver_restores_the_panel_that_became_a_mirror", false);
    }

    #[cfg(feature = "udev")]
    #[test]
    fn saver_keeps_each_panels_rate_after_mirroring_in_rescue() {
        mirror_during_saver("power::tests::saver_keeps_each_panels_rate_after_mirroring_in_rescue", true);
    }

    #[cfg(feature = "udev")]
    #[test]
    fn saver_restores_the_panel_hidden_by_the_lid_during_rescue() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::power_mode::{Mode, Modes, State};

        isolated("power::tests::saver_restores_the_panel_hidden_by_the_lid_during_rescue", || {
            let mut rig = Rig::start();
            let panel = rig.panels[0].clone();
            let slow = panel.current_mode().unwrap();
            let fast = smithay::output::Mode { refresh: 120_000, ..slow };
            panel.add_mode(fast);
            let mode = olo_protocol::Mode { width: fast.size.w, height: fast.size.h, refresh: fast.refresh };
            rig.state.configure_output(&panel.name(), olo_protocol::OutputConfig { mode: Some(mode), ..Default::default() }).unwrap();
            assert_eq!(panel.current_mode(), Some(fast));
            let modes = Modes { active: Mode::PowerSaver, available: Mode::ALL.to_vec(), degraded: None, drivers: vec![] };
            rig.state.apply_power_policy(State { modes: Some(modes.clone()), ..Default::default() });
            assert_eq!(panel.current_mode(), Some(slow));

            let monitor = rig.attach("DP-1");
            rig.state.lid_changed(true);
            assert!(rig.state.lid_hidden.contains(&panel));
            rig.state.enter_rescue();
            assert!(rig.state.space.outputs().eq([&monitor]));
            rig.state.leave_rescue();
            rig.state.lid_changed(false);
            assert!(rig.state.space.outputs().any(|o| o == &panel));
            assert_eq!(panel.current_mode(), Some(slow));
            rig.state.apply_power_policy(State::default());
            assert_eq!(panel.current_mode(), Some(fast));

            // On the next trip the panel changes resolution under the
            // closed lid. Restoring its old rate must not undo that change.
            rig.state.apply_power_policy(State { modes: Some(modes), ..Default::default() });
            assert_eq!(panel.current_mode(), Some(slow));
            rig.state.lid_changed(true);
            rig.state.enter_rescue();
            assert!(rig.state.lid_hidden.contains(&panel));
            let smaller = smithay::output::Mode { size: (slow.size.w - 100, slow.size.h).into(), ..slow };
            panel.add_mode(smaller);
            panel.change_current_state(Some(smaller), None, None, None);
            rig.state.backend_data.allow_resolution_change = true;
            rig.state.leave_rescue();
            rig.state.lid_changed(false);
            assert!(rig.state.space.outputs().any(|o| o == &panel));
            assert_eq!(panel.current_mode(), Some(smaller));
            rig.state.apply_power_policy(State::default());
            assert_eq!(panel.current_mode(), Some(smaller));
        });
    }

    #[cfg(feature = "udev")]
    fn mirror_during_saver(case: &str, in_rescue: bool) {
        use crate::{
            desktop::display_key,
            test_panels::{Rig, isolated},
        };
        use olo_protocol::{
            Mode, OutputConfig, Reply, Request,
            power_mode::{Mode as PowerMode, Modes, State},
        };

        isolated(case, || {
            let mut rig = Rig::start();
            let [first, second] = &rig.panels;
            let slow = first.current_mode().unwrap();
            let fast = smithay::output::Mode { refresh: 120_000, ..slow };
            for panel in &rig.panels {
                panel.add_mode(fast);
            }
            let mode = Mode { width: fast.size.w, height: fast.size.h, refresh: fast.refresh };
            rig.state.configure_output(&first.name(), OutputConfig { mode: Some(mode), ..Default::default() }).unwrap();
            assert_eq!((first.current_mode(), second.current_mode()), (Some(fast), Some(slow)));
            let modes = Modes { active: PowerMode::PowerSaver, available: PowerMode::ALL.to_vec(), degraded: None, drivers: vec![] };
            rig.state.apply_power_policy(State { modes: Some(modes), ..Default::default() });
            assert_eq!((first.current_mode(), second.current_mode()), (Some(slow), Some(slow)));

            if in_rescue {
                rig.state.enter_rescue();
            }
            let mut settings = rig.state.told_settings();
            settings.display.config_mut(&display_key(first), &first.name()).mirror = Some(display_key(second));
            if !in_rescue {
                settings.power.choose(PowerMode::PowerSaver, |c| c.limit_refresh = Some(false));
            }
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(Request::SetSettings { settings }, &conn), Some(Reply::Ok));
            if in_rescue {
                rig.state.leave_rescue();
                assert_eq!((first.current_mode(), second.current_mode()), (Some(fast), Some(slow)));
                rig.state.apply_power_policy(State::default());
            }
            assert_eq!(crate::render::mirror_source(first).as_ref(), Some(second));
            assert_eq!((first.current_mode(), second.current_mode()), (Some(fast), Some(slow)));
        });
    }

    #[cfg(feature = "udev")]
    /// A speaker looks at the room: the built-in display, with their notes
    /// on it, stays bright through a talk, and dims as ever without one.
    #[test]
    fn a_speaker_who_looks_at_the_room_keeps_their_notes_lit() {
        use crate::test_panels::{Rig, isolated};
        isolated("power::tests::a_speaker_who_looks_at_the_room_keeps_their_notes_lit", || {
            let mut rig = Rig::start();
            let display = olo_protocol::recording::this_display();
            rig.state.socket_name = Some(display);
            rig.state.settings.power.dim_when_looking_away = true;
            let away = olo_system::presence::Presence { present: true, attentive: Some(false) };
            let looks_away = |rig: &mut Rig| {
                rig.state.presence_changed(olo_system::presence::Presence { attentive: Some(true), ..away });
                rig.state.presence_changed(away);
                let since = rig.state.power.looked_away_since.as_mut().expect("they look away");
                *since = since.checked_sub(DIM_AFTER).expect("a clock older than the wait");
                rig.state.still_looking_away();
                rig.state.power.dimmed
            };
            olo_protocol::presenting::begin("Talk.md").expect("say a talk is under way");
            assert!(!looks_away(&mut rig), "dimmed in the middle of a talk");
            olo_protocol::presenting::end();
            assert!(looks_away(&mut rig), "not dimmed with no talk");
        });
    }

    /// A closed lid stays ignored by logind while an external display is
    /// connected, including after the displays sleep for idleness or one
    /// is switched off in Preferences; only the last external display
    /// unplugged releases it.
    #[cfg(feature = "udev")]
    #[test]
    fn an_external_display_holds_the_lid_switch_through_display_sleep_and_unplug() {
        use crate::test_panels::{Rig, isolated};
        use smithay::reexports::drm::control::connector::Interface;
        isolated("power::tests::an_external_display_holds_the_lid_switch_through_display_sleep_and_unplug", || {
            let mut rig = Rig::start();
            let (tx, rx) = channel();
            rig.state.power.jobs = Some(tx);
            rig.state.displays_changed();
            let holds = |rx: &Receiver<Job>| {
                rx.try_iter()
                    .filter_map(|job| match job {
                        Job::LidSwitch { hold, renew } => Some((hold, renew)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert!(holds(&rx).is_empty(), "no external display at first");
            for interface in [Interface::Virtual, Interface::Writeback] {
                let name = format!("{}-1", interface.as_str());
                rig.attach(&name);
                assert!(holds(&rx).is_empty(), "{name} has no external display to keep awake");
            }
            rig.state.backend_data.extra_external_connector = true;
            rig.state.displays_changed();
            assert_eq!(holds(&rx), [(true, false)], "a connectionless outside connector holds the lid switch");
            rig.state.backend_data.extra_external_connector = false;
            rig.state.displays_changed();
            assert_eq!(holds(&rx), [(false, false)], "the connectionless connector gone releases it");
            rig.attach("DP-1");
            rig.attach("DP-2");
            assert_eq!(holds(&rx), [(true, false)], "external displays hold the lid switch");
            rig.state.power.lid_ok.store(false, std::sync::atomic::Ordering::Relaxed);
            rig.state.displays_changed();
            assert_eq!(holds(&rx), [(true, false)], "a failed inhibitor is retried on the next display report");
            rig.state.power.lid_ok.store(true, std::sync::atomic::Ordering::Relaxed);
            for name in ["DP-1", "DP-2"] {
                rig.state.configure_output(name, olo_protocol::OutputConfig { enabled: Some(false), mirror: Some(String::new()), ..Default::default() }).unwrap();
                assert!(holds(&rx).is_empty(), "switching {name} off sends no release");
            }
            rig.state.displays_changed();
            assert!(holds(&rx).is_empty(), "external displays switched off still hold it");
            rig.state.reassert_lid_inhibit();
            assert_eq!(holds(&rx), [(true, true)], "logind returning renews the held switch");
            rig.state.lid_changed(true);
            assert!(holds(&rx).is_empty(), "an ordinary lid change does not renew it");
            rig.state.settings.power.display_off_minutes = 1;
            rig.state.settings.power.battery_display_off_minutes = None;
            rig.state.settings.power.lock_on_display_off = false;
            rig.state.power.last_activity = Instant::now() - Duration::from_secs(120);
            rig.state.power_tick();
            assert!(rig.state.power.display_asleep);
            assert!(holds(&rx).is_empty(), "turning the displays off sends no release");
            rig.state.plug_display("DP-2", false).unwrap();
            assert!(holds(&rx).is_empty(), "the other external display still holds it");
            rig.state.plug_display("DP-1", false).unwrap();
            assert_eq!(holds(&rx), [(false, false)]);
        });
    }

    struct ScriptedLidSwitch {
        held: bool,
        outcomes: std::collections::VecDeque<bool>,
        events: std::sync::mpsc::Sender<(bool, bool, bool)>,
    }

    impl LidInhibitor for ScriptedLidSwitch {
        fn held(&self) -> bool {
            self.held
        }

        fn sync(&mut self, wanted: bool, renew: bool) -> Result<(), String> {
            if !wanted {
                if self.held {
                    self.held = false;
                    self.events.send((false, false, false)).unwrap();
                }
                return Ok(());
            }
            if self.held && !renew {
                return Ok(());
            }
            let fail = self.outcomes.pop_front().unwrap_or(false);
            self.events.send((true, renew, fail)).unwrap();
            if fail {
                return Err("logind is busy".into());
            }
            self.held = true;
            Ok(())
        }
    }

    /// Lid reports and logind-return refreshes reach the compositor's
    /// handlers through the channels state registers.
    #[cfg(feature = "udev")]
    #[test]
    fn lid_channel_events_reach_the_power_jobs() {
        use crate::test_panels::{HANG_GUARD, Rig, isolated};
        isolated("power::tests::lid_channel_events_reach_the_power_jobs", || {
            let mut rig = Rig::start();
            let (tx, rx) = channel();
            rig.state.power.jobs = Some(tx);
            rig.attach("DP-1");
            let holds = |rx: &Receiver<Job>| {
                rx.try_iter()
                    .filter_map(|job| match job {
                        Job::LidSwitch { hold, renew } => Some((hold, renew)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(holds(&rx), [(true, false)]);
            let (lid_tx, lid_rx) = calloop::channel::channel();
            let (again_tx, again_rx) = calloop::channel::channel();
            rig.state.watch_lid_events(lid_rx, again_rx);
            let deadline = Instant::now() + HANG_GUARD;
            lid_tx.send(true).unwrap();
            while !rig.state.lid_closed() {
                assert!(Instant::now() < deadline, "the lid report did not reach the compositor");
                rig.step();
            }
            assert!(holds(&rx).is_empty(), "an ordinary lid change does not renew the inhibitor");
            again_tx.send(()).unwrap();
            let mut got = Vec::new();
            while got.is_empty() {
                assert!(Instant::now() < deadline, "the logind return did not reach the compositor");
                rig.step();
                got.extend(holds(&rx));
            }
            assert_eq!(got, [(true, true)], "the logind return renews the inhibitor");
        });
    }

    /// The power worker retries a failed lid-switch inhibitor, renews it
    /// after logind returns, clears the renewal flag, and drops the lock
    /// when the last external display leaves.
    #[cfg(feature = "udev")]
    #[test]
    fn the_worker_retries_and_releases_the_lid_switch_inhibitor() {
        use crate::test_panels::{HANG_GUARD, isolated};
        isolated("power::tests::the_worker_retries_and_releases_the_lid_switch_inhibitor", || {
            let (tx, rx) = channel();
            let (events_tx, events_rx) = std::sync::mpsc::channel();
            let (feedback, _feedback_rx) = calloop::channel::channel();
            let (found, _found_rx) = calloop::channel::channel();
            let lid = ScriptedLidSwitch { held: false, outcomes: [true, false, true, false].into(), events: events_tx };
            let worker_thread = std::thread::spawn(move || worker(rx, feedback, found, Duration::from_millis(5), lid, Arc::new(std::sync::atomic::AtomicBool::new(true))));
            let next = |what: &str| events_rx.recv_timeout(HANG_GUARD).unwrap_or_else(|_| panic!("timed out waiting for {what}"));

            tx.send(Job::LidSwitch { hold: true, renew: false }).unwrap();
            assert_eq!(next("the failed first take"), (true, false, true));
            assert_eq!(next("the retried first take"), (true, false, false));

            tx.send(Job::LidSwitch { hold: true, renew: true }).unwrap();
            assert_eq!(next("the failed renewal"), (true, true, true));
            assert_eq!(next("the retried renewal"), (true, true, false));

            // Holding without renewing after a successful renewal must not ask
            // logind again: it proves the renewal flag was cleared.
            tx.send(Job::LidSwitch { hold: true, renew: false }).unwrap();
            tx.send(Job::LidSwitch { hold: false, renew: false }).unwrap();
            assert_eq!(next("the release"), (false, false, false), "no extra logind call came after renewal");

            drop(tx);
            worker_thread.join().unwrap();
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn never_pauses_idle_locks_but_the_displays_and_saver_still_work() {
        use crate::test_panels::{Rig, isolated};
        isolated("power::tests::never_pauses_idle_locks_but_the_displays_and_saver_still_work", || {
            for (never, blank) in [(true, true), (true, false), (false, true), (false, false)] {
                let mut rig = Rig::start();
                let _locker = rig.locker();
                let state = &mut rig.state;
                let (server, _saver) = std::os::unix::net::UnixStream::pair().unwrap();
                let peer = state.display_handle.insert_client(server, Arc::new(crate::state::ClientState::default())).unwrap();
                if !blank {
                    state.saver.use_test_saver(peer.id());
                }
                state.settings.security.never_lock_by_itself = Some(never);
                state.settings.power.display_off_minutes = if blank { 1 } else { 0 };
                state.settings.power.battery_display_off_minutes = None;
                state.settings.power.lock_on_display_off = true;
                let saver = &mut state.settings.screen_saver;
                saver.enabled = !blank;
                saver.run_minutes = 1;
                saver.lock = true;
                saver.set_lock_delay(60);
                if !blank {
                    state.saver.started_earlier(Duration::from_secs(120));
                }
                state.power.last_activity = Instant::now() - Duration::from_secs(180);
                state.power_tick();
                assert_eq!(state.lock.locked(), !never);
                assert_eq!(state.power.display_asleep, blank);
                assert_eq!(state.saver.running(), !blank);
            }
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn the_dont_fade_corner_keeps_both_displays_awake_at_the_seam() {
        use crate::test_panels::{Rig, WIDTH, isolated};
        isolated("power::tests::the_dont_fade_corner_keeps_both_displays_awake_at_the_seam", || {
            let mut rig = Rig::start();
            let state = &mut rig.state;
            state.settings.screen_saver.enabled = false;
            state.settings.screen_saver.never_fade = Some(olo_protocol::Corner::TopRight);
            state.settings.power.display_off_minutes = 1;
            state.settings.power.battery_display_off_minutes = None;
            state.settings.power.lock_on_display_off = false;
            for (x, asleep) in [(WIDTH - 1, false), (WIDTH / 2, true)] {
                state.warp_pointer((f64::from(x), 0.0).into());
                state.power.last_activity = Instant::now() - Duration::from_secs(180);
                state.power_tick();
                assert_eq!(state.power.display_asleep, asleep);
            }
        });
    }

    /// The saver keeps drawing after its password lock until Power's time
    /// turns the displays off. Once someone is back on the lock screen, the
    /// lock screen's minute applies.
    #[cfg(feature = "udev")]
    #[test]
    fn the_saver_draws_over_its_lock_until_the_displays_turn_off() {
        use crate::test_panels::{Rig, isolated};
        isolated("power::tests::the_saver_draws_over_its_lock_until_the_displays_turn_off", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let state = &mut rig.state;
            let (server, _saver) = std::os::unix::net::UnixStream::pair().unwrap();
            let peer = state.display_handle.insert_client(server, Arc::new(crate::state::ClientState::default())).unwrap();
            state.saver.use_test_saver(peer.id());
            state.settings.security.never_lock_by_itself = Some(false);
            state.settings.power.display_off_minutes = 5;
            state.settings.power.battery_display_off_minutes = None;
            let saver = &mut state.settings.screen_saver;
            saver.enabled = true;
            saver.run_minutes = 2;
            saver.lock = true;
            saver.set_lock_delay(0);
            state.power.last_activity = Instant::now() - Duration::from_secs(120);
            state.power_tick();
            assert!(state.lock.locked());
            // The next tick, five seconds on.
            state.power_tick();
            assert!(state.saver.running(), "the saver ended a tick after it locked");
            assert!(!state.power.display_asleep);
            state.power.last_activity = Instant::now() - Duration::from_secs(300);
            state.power_tick();
            assert!(state.power.display_asleep);
            assert!(!state.saver.running());
            state.power_activity();
            assert!(!state.power.display_asleep);
            state.power.last_activity = Instant::now() - Duration::from_secs(61);
            state.power_tick();
            assert!(state.power.display_asleep, "the lock screen keeps its minute");
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_disconnected_controller_releases_keys_without_waking_the_displays() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{Reply, Request, SyntheticEvent as S};
        isolated("power::tests::a_disconnected_controller_releases_keys_without_waking_the_displays", || {
            let mut rig = Rig::start();
            let state = &mut rig.state;
            state.settings.security.never_lock_by_itself = Some(true);
            state.settings.power.display_off_minutes = 1;
            state.settings.power.battery_display_off_minutes = None;
            state.settings.power.lock_on_display_off = false;
            state.settings.screen_saver.enabled = false;
            let (owner, _peer) = crate::ipc::Conn::test_pair();
            assert_eq!(state.handle_ipc(Request::OwnInput, &owner), Some(Reply::Ok));
            let events = vec![S::Key { key: 42, pressed: true }, S::Keysym { keysym: u32::from('A'), pressed: true }];
            assert_eq!(state.handle_ipc(Request::Synthetic { events }, &owner), Some(Reply::Ok));
            let keyboard = state.seat.get_keyboard().unwrap();
            assert!(keyboard.modifier_state().shift);
            let idle_since = Instant::now() - Duration::from_secs(65);
            state.power.last_activity = idle_since;
            state.power_tick();
            assert!(state.power.display_asleep);
            state.ipc_closed(&owner);
            assert!(!keyboard.modifier_state().shift);
            assert!(state.power.display_asleep);
            assert_eq!(state.power.last_activity, idle_since);
        });
    }

    /// A hold on sleep alone (`KeepAwake` with `sleep_only`, Remote
    /// Desktop's) keeps the computer from sleeping for idleness and leaves
    /// the displays and the lock to their timers. Remote Desktop held the
    /// screens' own `KeepAwake`, so while it was on the displays never
    /// turned off and the screen never locked by itself. A copy restarted
    /// under the lock screen lit the dark displays again and kept them lit
    /// (2026-12-23). Once the hold lets go, sleep waits its full time
    /// from then.
    #[cfg(feature = "udev")]
    #[test]
    fn a_hold_on_sleep_alone_lets_the_displays_turn_off_and_lock() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{Reply, Request};
        isolated("power::tests::a_hold_on_sleep_alone_lets_the_displays_turn_off_and_lock", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let (tx, rx) = std::sync::mpsc::channel();
            let state = &mut rig.state;
            state.power.jobs = Some(tx);
            state.settings.security.never_lock_by_itself = Some(false);
            let power = &mut state.settings.power;
            (power.display_off_minutes, power.battery_display_off_minutes) = (5, None);
            (power.sleep_minutes, power.battery_sleep_minutes, power.sleep_on_battery_only) = (15, None, false);
            power.lock_on_display_off = true;
            let slept = |rx: &Receiver<Job>| rx.try_iter().filter(|job| matches!(job, Job::Suspend)).count();
            let hold = |state: &mut AnvilState<_>| {
                let (conn, _peer) = crate::ipc::Conn::test_pair();
                assert_eq!(state.handle_ipc(Request::KeepAwake { why: "Remote Desktop".into(), sleep_only: true }, &conn), Some(Reply::Ok));
                conn
            };

            let first = hold(state);
            state.power.last_activity = Instant::now() - Duration::from_secs(5 * 60);
            state.power_tick();
            assert!(state.power.display_asleep, "the displays turn off");
            assert!(state.lock.locked(), "and the screen locks");
            state.power.last_activity = Instant::now() - Duration::from_secs(60 * 60);
            state.power_tick();
            assert_eq!(slept(&rx), 0, "the computer doesn't sleep while held");

            // The service, restarted, holds again under the lock screen.
            let again = hold(state);
            state.ipc_closed(&first);
            state.power_tick();
            assert!(state.power.display_asleep, "a new hold doesn't light the displays");
            assert_eq!(slept(&rx), 0);

            state.ipc_closed(&again);
            state.power_tick();
            assert_eq!(slept(&rx), 0, "the computer slept at the first tick after the hold let go");
            state.power.kept_from_sleep_at = Some(Instant::now() - Duration::from_secs(15 * 60));
            state.power_tick();
            assert_eq!(slept(&rx), 1, "sleep comes its full time after the hold let go");
        });
    }

    /// The password lock comes its delay after the saver starts, however
    /// late the tick that started it was. Input before then ends the saver
    /// and the lock doesn't come. A saver that ends by itself and is started
    /// again doesn't put the lock off.
    #[cfg(feature = "udev")]
    #[test]
    fn the_password_lock_counts_from_the_savers_start() {
        use crate::test_panels::{Rig, isolated};
        isolated("power::tests::the_password_lock_counts_from_the_savers_start", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let state = &mut rig.state;
            state.saver.use_test_launches();
            state.settings.security.never_lock_by_itself = Some(false);
            state.settings.power.display_off_minutes = 0;
            state.settings.power.battery_display_off_minutes = None;
            let saver = &mut state.settings.screen_saver;
            (saver.enabled, saver.run_minutes, saver.lock) = (true, 1, true);
            // (An hour, so that a slow computer can't bring the lock early.)
            let (delay, last) = (Duration::from_secs(3600), Duration::from_secs(600));
            saver.set_lock_delay(3600);
            // Nobody there for longer than the start and the delay together.
            let idle = |state: &mut AnvilState<_>| state.power.last_activity = Instant::now() - delay * 2;
            idle(state);
            state.power_tick();
            state.power_tick();
            assert!(state.saver.running() && !state.lock.locked(), "the lock came before the saver had run for its delay");
            // Someone still there, as the lock was about to come.
            state.saver.started_earlier(delay);
            state.power_activity();
            assert!(!state.saver.running());
            idle(state);
            state.power_tick();
            assert!(state.saver.running() && !state.lock.locked(), "the delay counted from the saver before");
            // The module ends by itself, and the next tick starts another.
            state.saver.started_earlier(delay - last);
            state.saver.end_test_saver();
            state.power_tick();
            assert_eq!(state.saver.test_launches().len(), 3);
            assert!(state.saver.running() && !state.lock.locked());
            state.saver.started_earlier(last);
            state.power_tick();
            assert!(state.lock.locked(), "a saver started again put the lock off");
        });
    }

    /// The delay's own timer locks the screen: ticks come as far apart as
    /// the shortest delay.
    #[cfg(feature = "udev")]
    #[test]
    fn the_password_lock_waits_for_no_tick() {
        use crate::{
            saver::Start,
            test_panels::{Rig, isolated},
        };
        isolated("power::tests::the_password_lock_waits_for_no_tick", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            rig.state.saver.use_test_launches();
            rig.state.settings.security.never_lock_by_itself = Some(false);
            let saver = &mut rig.state.settings.screen_saver;
            (saver.lock, saver.run_minutes) = (true, 1);
            saver.set_lock_delay(0);
            rig.state.start_screen_saver(Start::Corner);
            assert!(!rig.state.lock.locked());
            rig.step();
            assert!(rig.state.lock.locked() && rig.state.saver.running());
        });
    }

    /// What started the saver says when its password lock may come: the
    /// "Fade now" corner's counts at once, and Preferences' Test waits for
    /// the time the saver would have started by itself. While something
    /// keeps the computer awake, none comes.
    #[cfg(feature = "udev")]
    #[test]
    fn the_password_lock_goes_by_what_started_the_saver() {
        use crate::{
            saver::Start,
            test_panels::{Rig, isolated},
        };
        isolated("power::tests::the_password_lock_goes_by_what_started_the_saver", || {
            for (start, awake, ran, locked) in [
                (Start::Corner, false, 5, true),
                (Start::Corner, true, 600, false),
                (Start::Idle, false, 5, true),
                (Start::Idle, true, 600, false),
                (Start::Test, false, 5, false),
                (Start::Test, false, 65, true),
                (Start::Test, true, 600, false),
            ] {
                let mut rig = Rig::start();
                let _locker = rig.locker();
                let state = &mut rig.state;
                state.saver.use_test_launches();
                state.settings.security.never_lock_by_itself = Some(false);
                let saver = &mut state.settings.screen_saver;
                (saver.enabled, saver.run_minutes, saver.lock) = (true, 1, true);
                saver.set_lock_delay(5);
                state.power.caffeinated = awake;
                state.start_screen_saver(start);
                state.saver.started_earlier(Duration::from_secs(ran));
                state.power.last_activity = Instant::now() - Duration::from_secs(ran);
                state.power_tick();
                assert_eq!(state.lock.locked(), locked, "{start:?}, kept awake: {awake}, after {ran} s");
            }
        });
    }

    /// Lens and Flip draw a picture of the desktop taken as they start.
    /// Kept over the lock screen, that picture would show the unlocked
    /// desktop until the displays turn off. The saver is started again
    /// without it before the lock screen's first frame, and a picture not
    /// taken yet is called off. When the password lock comes as the saver
    /// starts, no picture is taken at all.
    #[cfg(feature = "udev")]
    #[test]
    fn a_saver_showing_the_desktop_starts_again_without_it_as_the_screen_locks() {
        use crate::test_panels::{Rig, isolated_with_env};
        use smithay::wayland::session_lock::SessionLockHandler;
        let case = "power::tests::a_saver_showing_the_desktop_starts_again_without_it_as_the_screen_locks";
        isolated_with_env(case, &[("WAYLAND_DISPLAY", "wayland-test")], || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let state = &mut rig.state;
            state.saver.use_test_launches();
            // The picture the last saver started was given, if any.
            let picture = |state: &AnvilState<_>| {
                let args = state.saver.test_launches().last().unwrap();
                args.iter().position(|a| a == "--desktop-of").map(|at| std::path::PathBuf::from(&args[at + 2]))
            };
            let shots = |state: &AnvilState<_>| state.ipc.pending_screenshots.iter().filter(|s| s.withdrawn.is_some()).count();
            state.settings.security.never_lock_by_itself = Some(false);
            state.settings.power.display_off_minutes = 20;
            state.settings.power.battery_display_off_minutes = None;
            let saver = &mut state.settings.screen_saver;
            saver.enabled = true;
            saver.module = "Lens".into();
            saver.run_minutes = 2;
            saver.lock = true;
            saver.set_lock_delay(0);
            // The password lock as the saver starts.
            state.power.last_activity = Instant::now() - Duration::from_secs(120);
            state.power_tick();
            assert!(state.lock.locked() && state.saver.running());
            assert_eq!(picture(state), None);
            assert_eq!(shots(state), 0);
            SessionLockHandler::unlock(state);
            state.stop_screen_saver();
            // No lock follows while the computer is kept awake: it starts
            // with the picture.
            state.power.caffeinated = true;
            state.start_screen_saver(crate::saver::Start::Corner);
            assert!(picture(state).is_some());
            state.power.caffeinated = false;
            state.stop_screen_saver();
            assert_eq!(shots(state), 0);
            // The lock three minutes after the saver: it starts with the
            // picture, and Ctrl+⌘Q locks before a frame has taken it.
            state.settings.screen_saver.set_lock_delay(180);
            state.power.last_activity = Instant::now() - Duration::from_secs(120);
            state.power_tick();
            assert!(!state.lock.locked() && state.saver.running());
            let taken = picture(state).expect("Lens started without a picture");
            assert_eq!(shots(state), 1);
            // (A picture an earlier frame saved goes too.)
            std::fs::write(&taken, b"the desktop").unwrap();
            let shown = state.lock.over.clone();
            state.lock_screen();
            assert!(state.lock.locked() && state.saver.running());
            assert_ne!(state.lock.over, shown, "the saver with the picture still drew over the lock screen");
            assert_eq!(state.saver.test_launches().len(), 4);
            assert_eq!(picture(state), None);
            assert_eq!(shots(state), 0);
            assert!(!taken.exists());
            // The saver without it draws on over the lock screen.
            state.power.last_activity = Instant::now() - Duration::from_secs(150);
            state.power_tick();
            assert!(state.saver.running() && !state.power.display_asleep);
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn never_cancels_a_pending_away_lock_and_resume_uses_the_current_reading() {
        use crate::test_panels::{Rig, isolated};
        use olo_system::presence::Presence;
        isolated("power::tests::never_cancels_a_pending_away_lock_and_resume_uses_the_current_reading", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let state = &mut rig.state;
            state.settings.power.lock_when_away_seconds = 60;
            state.settings.power.wake_on_return = true;
            state.presence_changed(Presence::default());
            assert!(state.power.away_lock.is_some());
            state.settings.security.never_lock_by_itself = Some(true);
            state.presence_settings();
            assert!(state.power.away_lock.is_none());
            state.away_timeout();
            assert!(!state.lock.locked());
            state.power.display_asleep = true;
            state.presence_changed(Presence { present: true, attentive: None });
            assert!(!state.power.display_asleep);
            state.presence_changed(Presence::default());
            assert!(state.power.away_lock.is_none());
            state.settings.security.never_lock_by_itself = Some(false);
            state.presence_settings();
            assert_eq!(state.power.away_lock.map(|(seconds, _)| seconds), Some(60));
            state.away_timeout();
            assert!(state.lock.locked());
        });
    }

    #[test]
    fn headless_simulates_a_backlight() {
        let p = Power::new(false);
        assert!(p.jobs.is_none() && matches!(&p.backlight, Some(Control::Simulated)));
        // Full, like every display with no level kept.
        assert_eq!(p.status().brightness, Some(1.0));
        assert!(!p.status().caffeinated);
        assert!(!p.status().panel_off);
    }

    #[test]
    fn the_bottom_of_the_brightness_is_off_and_a_session_never_starts_there() {
        assert!(off_at(0.0));
        assert!(!off_at(STEP));
        // (Sixteen steps down from full land on it exactly.)
        let mut level = 1.0_f32;
        for _ in 0..16 {
            level = (((level - STEP) / STEP).round() * STEP).clamp(0.0, 1.0);
        }
        assert!(off_at(level));
        assert_eq!(starting_level(0.0), STEP);
        assert_eq!(starting_level(0.5), 0.5);
        assert_eq!(starting_level(STEP), STEP);
    }

    /// In HDR a display's brightness is SDR's white, on even steps of
    /// light: the bottom its least, the top its most, and a level and
    /// its light say each other.
    #[test]
    fn brightness_in_hdr_is_sdrs_white() {
        use olo_protocol::color::{MAX_SDR_NITS, MIN_SDR_NITS};
        assert_eq!((sdr_nits_at(0.0), sdr_nits_at(1.0)), (MIN_SDR_NITS, MAX_SDR_NITS));
        assert_eq!((sdr_level(MIN_SDR_NITS), sdr_level(MAX_SDR_NITS)), (0.0, 1.0));
        assert_eq!((sdr_level(1.0), sdr_level(5000.0)), (0.0, 1.0));
        // Each of the keys' sixteen steps is its own light, more than the
        // last by the same share, and comes back as the step it was.
        let mut last = 0.0;
        for k in 0..=16 {
            let level = k as f32 * STEP;
            let nits = sdr_nits_at(level);
            assert!(nits > last, "step {k}: {nits} after {last}");
            assert!((sdr_level(nits) - level).abs() < 0.004, "step {k}: {nits} cd/m² is {}", sdr_level(nits));
            last = nits;
        }
        // A slider's 64 steps come back within half a step (cd/m² are whole).
        for k in 0..=64 {
            let level = k as f32 / 64.0;
            assert!((sdr_level(sdr_nits_at(level)) - level).abs() < 0.008, "{level}");
        }
        assert!(off_at(sdr_level(MIN_SDR_NITS)) && !off_at(sdr_level(sdr_nits_at(STEP))));
    }

    #[cfg(feature = "udev")]
    #[test]
    fn brightness_survives_a_reload_before_the_power_tick() {
        use crate::test_panels::{Rig, isolated_with_env};
        use olo_protocol::{Reply, Request};

        isolated_with_env("power::tests::brightness_survives_a_reload_before_the_power_tick", &[("WAYLAND_DISPLAY", "panels")], || {
            let mut rig = Rig::start();
            let state = &mut rig.state;
            state.discover_brightness();
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            let levels = [0.5, 0.625];
            for (panel, level) in rig.panels.iter().zip(levels) {
                let request = if panel == &rig.panels[0] {
                    Request::SetOutputBrightness { name: panel.name(), level }
                } else {
                    let attachment = state.output_infos().into_iter().find(|o| o.name == panel.name()).unwrap().attachment;
                    olo_protocol::OutputEdit::Brightness { level }.request(panel.name(), attachment)
                };
                assert_eq!(state.handle_ipc(request, &conn), Some(Reply::Ok));
            }
            let Some(Reply::Settings { settings }) = state.handle_ipc(Request::GetSettings, &conn) else { panic!("missing settings") };
            let read = rig.panels.each_ref().map(|o| settings.display.brightness_for(&crate::desktop::display_key(o), &o.name()));
            assert_eq!(read, levels);

            // A reload can end the event loop before the next power tick.
            state.save_layout();
            state.save_handover();
            drop(rig);
            let mut next = Rig::start();
            next.state.discover_brightness();
            let restored = next.panels.each_ref().map(|panel| next.state.power.brightness_for(&panel.name()));
            assert_eq!(restored, levels.map(Some), "levels after reload, GetSettings before reload gave {read:?}");
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn rescue_reports_brightness_before_the_power_tick() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{Reply, Request};

        isolated("power::tests::rescue_reports_brightness_before_the_power_tick", || {
            let mut rig = Rig::start();
            let state = &mut rig.state;
            state.discover_brightness();
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            let levels = |settings: &olo_protocol::Settings| rig.panels.each_ref().map(|panel| settings.display.brightness_for(&crate::desktop::display_key(panel), &panel.name()));
            state.set_brightness(0.5);
            state.power_displays_tick();
            crate::test_panels::settled();

            // Rescue uses a safe display layout. Clients still edit their own settings.
            let real = state.settings.clone();
            state.settings.display.main = Some(crate::desktop::display_key(&rig.panels[0]));
            state.rescue = Some(crate::rescue::Rescue::new(real, 1, Default::default()));
            state.set_brightness(0.25);
            state.set_output_brightness("DSI-2", 0.625).unwrap();
            let Some(Reply::Settings { settings }) = state.handle_ipc(Request::GetSettings, &conn) else { panic!("missing settings") };
            assert_eq!(levels(&settings), [0.25, 0.625]);
            assert_eq!(levels(&crate::desktop::load_settings()), [0.5, 1.0], "slider changes should still be batched");
            state.power_displays_tick();
            crate::test_panels::settled();
            let saved = crate::desktop::load_settings();
            assert_eq!(levels(&saved), [0.25, 0.625]);
            assert_eq!(saved.display.main, None, "Rescue's main panel leaked into the saved layout");
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn each_slider_and_key_reaches_its_own_backlight() {
        use crate::test_panels::{Rig, WIDTH, isolated};
        use std::fs;

        isolated("power::tests::each_slider_and_key_reaches_its_own_backlight", || {
            let mut rig = Rig::start();
            let state = &mut rig.state;
            // Record the jobs instead of starting a worker with access to logind.
            let (tx, rx) = channel();
            state.power.jobs = Some(tx);
            let root = tempfile::tempdir().unwrap();
            let class = root.path().join("backlight");
            let data = root.path().join("data");
            fs::create_dir(&data).unwrap();
            for (panel, name, max, level) in [(&rig.panels[0], "bottom", "4095", 0.25), (&rig.panels[1], "top", "2047", 0.5)] {
                let dir = class.join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("max_brightness"), max).unwrap();
                fs::write(dir.join("brightness"), "1").unwrap();
                state.settings.display.config_mut(&crate::desktop::display_key(panel), &panel.name()).brightness = Some(level);
            }
            fs::write(data.join("+backlight:bottom"), "E:OLO_CONNECTOR=DSI-1\n").unwrap();
            state.discover_brightness();
            let Job::FindDisplays(names) = rx.try_recv().unwrap() else { panic!("expected display discovery") };
            let scan = || Displays::backlights(names.clone(), Backlights::read_from(&class, &data));
            let writes = || {
                rx.try_iter()
                    .map(|job| match job {
                        Job::Brightness(b, raw) => (b.name.clone(), raw),
                        _ => panic!("unexpected power job"),
                    })
                    .collect::<Vec<_>>()
            };

            // Only one udev record has arrived. Neither saved level can
            // safely be applied to a default backlight yet.
            state.displays_found(scan());
            assert!(state.set_output_brightness("DSI-2", 0.5).is_err());
            assert!(writes().is_empty());
            fs::write(data.join("+backlight:top"), "E:OLO_CONNECTOR=DSI-2\nE:OLO_INTERNAL=1\n").unwrap();
            state.displays_found(scan());
            let mut restored = writes();
            restored.sort();
            assert_eq!(restored, [("bottom".into(), 256), ("top".into(), 512)]);

            state.set_output_brightness("DSI-1", 0.5).unwrap();
            state.set_output_brightness("DSI-2", 0.75).unwrap();
            assert_eq!(writes(), [("bottom".into(), 1024), ("top".into(), 1151)]);
            state.pointer.set_location((10.0, 20.0).into());
            assert!(state.media_key(keys::BRIGHTNESS_UP, true));
            state.pointer.set_location((f64::from(WIDTH + 10), 20.0).into());
            assert!(state.media_key(keys::BRIGHTNESS_DOWN, true));
            assert_eq!(writes(), [("bottom".into(), 1296), ("top".into(), 968)]);

            state.displays_found(scan());
            assert!(writes().is_empty(), "discovery reset a slider");
            assert_eq!(state.power_status().brightness, Some(0.6875));
            let outputs = state.output_infos();
            for (name, level) in [("DSI-1", 0.5625), ("DSI-2", 0.6875)] {
                let output = outputs.iter().find(|o| o.name == name).unwrap();
                assert!(is_internal(name));
                assert_eq!(output.brightness, Some(level));
                assert_eq!(state.settings.display.brightness_for(&output.key, name), level);
            }

            // The other panel keeps its own slider while the default
            // panel is disconnected.
            let bottom = names.into_iter().filter(|(name, _)| name == "DSI-1").collect();
            let found = Displays::backlights(bottom, Backlights::read_from(&class, &data));
            assert!(found.backlight.is_none());
            assert_eq!(found.others.iter().map(|d| d.output.as_str()).collect::<Vec<_>>(), ["DSI-1"]);
        });
    }

    /// Both cards have an eDP-1 backlight. The firmware device on card2
    /// ranks first and stays in sysfs even when its panel is unplugged.
    #[cfg(feature = "udev")]
    fn check_panel_backlights(marked: bool, connected: bool) {
        use std::fs;

        let mut rig = crate::test_panels::Rig::start();
        let first = rig.attach("eDP-1");
        let second = connected.then(|| rig.attach("eDP-1-card2"));
        rig.detach("DSI-1");
        rig.detach("DSI-2");
        let state = &mut rig.state;
        let root = tempfile::tempdir().unwrap();
        let class = root.path().join("backlight");
        fs::create_dir(&class).unwrap();
        for (card, panel, name, kind, level) in [(0, Some(first), "left", "raw", 0.25), (2, second, "right", "firmware", 0.5)] {
            let dir = root.path().join(format!("card{card}-eDP-1")).join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("max_brightness"), "256").unwrap();
            fs::write(dir.join("brightness"), "1").unwrap();
            fs::write(dir.join("type"), kind).unwrap();
            std::os::unix::fs::symlink(dir, class.join(name)).unwrap();
            if let Some(panel) = panel {
                panel.user_data().insert_if_missing(|| DrmConnector { card, name: "eDP-1".into() });
                state.settings.display.config_mut(&crate::desktop::display_key(&panel), &panel.name()).brightness = Some(level);
            }
        }
        if marked {
            fs::write(root.path().join("+backlight:right"), "E:OLO_INTERNAL=1\n").unwrap();
        }
        let (tx, rx) = channel();
        state.power.jobs = Some(tx);
        state.discover_brightness();
        let Job::FindDisplays(names) = rx.try_recv().unwrap() else { panic!("expected display discovery") };
        state.displays_found(Displays::backlights(names, Backlights::read_from(&class, root.path())));
        let writes = || {
            rx.try_iter()
                .map(|job| match job {
                    Job::Brightness(b, raw) => (b.name.clone(), raw),
                    _ => panic!("unexpected power job"),
                })
                .collect::<Vec<_>>()
        };
        let mut restored = writes();
        restored.sort();
        let mut expected = vec![("left".to_owned(), 16)];
        if connected {
            expected.push(("right".to_owned(), 64));
        }
        assert_eq!(restored, expected);
        assert_eq!(state.power.brightness_for("eDP-1"), Some(0.25));
        assert_eq!(state.power.default_panel("eDP-1"), !marked);
        state.set_output_brightness("eDP-1", 0.75).unwrap();
        assert_eq!(writes(), [("left".into(), 144)]);
        if connected {
            assert!(state.power.default_panel("eDP-1-card2"));
            state.set_output_brightness("eDP-1-card2", 0.25).unwrap();
            assert_eq!(writes(), [("right".into(), 16)]);
        } else if marked {
            assert_eq!(state.power_status().brightness, None);
            state.set_brightness(0.5);
            assert!(writes().is_empty());
        }
    }

    #[cfg(feature = "udev")]
    #[test]
    fn two_cards_keep_their_own_panel_backlights() {
        crate::test_panels::isolated("power::tests::two_cards_keep_their_own_panel_backlights", || check_panel_backlights(true, true));
    }

    #[cfg(feature = "udev")]
    #[test]
    fn unplugging_the_marked_panel_keeps_the_other_cards_slider() {
        crate::test_panels::isolated("power::tests::unplugging_the_marked_panel_keeps_the_other_cards_slider", || check_panel_backlights(true, false));
    }

    #[cfg(feature = "udev")]
    #[test]
    fn an_unmarked_backlight_must_belong_to_a_connected_panel() {
        crate::test_panels::isolated("power::tests::an_unmarked_backlight_must_belong_to_a_connected_panel", || check_panel_backlights(false, false));
    }

    /// DRM sets the panel colour before the worker can report a backlight.
    /// Each panel's SDR white should start at its own saved brightness.
    #[cfg(feature = "udev")]
    #[test]
    fn hdr_uses_each_panels_saved_level_before_backlights_arrive() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::color::DisplayColor;

        isolated("power::tests::hdr_uses_each_panels_saved_level_before_backlights_arrive", || {
            let mut rig = Rig::start();
            let state = &mut rig.state;
            state.power.brightness = None;
            for (panel, level) in [(&rig.panels[0], 0.25), (&rig.panels[1], 0.75)] {
                let config = state.settings.display.config_mut(&crate::desktop::display_key(panel), &panel.name());
                config.brightness = Some(level);
                config.hdr = Some(true);
                crate::color::init(panel, DisplayColor { full_nits: Some(480.0), pq: true, ..Default::default() }, true);
                state.apply_color(panel).unwrap();
                let output = state.output_infos().into_iter().find(|o| o.name == panel.name()).unwrap();
                assert_eq!(output.sdr_nits, level * 480.0, "SDR white on {}", panel.name());
            }
        });
    }

    #[test]
    fn built_in_panels() {
        let check = || {
            assert!(is_internal("eDP-1") && is_internal("LVDS-1") && is_internal("DSI-1"));
            assert!(!is_internal("DP-1") && !is_internal("HDMI-A-1") && !is_internal("HEADLESS-1"));
        };
        // A setting inherited from a headless test must not turn an
        // external monitor into the built-in panel on another backend.
        #[cfg(feature = "udev")]
        crate::test_panels::isolated_with_env("power::tests::built_in_panels", &[("OLO_INTERNAL_OUTPUT", "DP-1")], check);
        #[cfg(not(feature = "udev"))]
        check();
    }

    #[cfg(feature = "udev")]
    #[test]
    fn wake_restores_the_keyboard_light_set_by_hardware_during_startup() {
        crate::test_panels::isolated("power::tests::wake_restores_the_keyboard_light_set_by_hardware_during_startup", || {
            let root = std::env::temp_dir();
            let device = root.join("leds/asus::kbd_backlight");
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("max_brightness"), "3").unwrap();
            let lights = Backlights::read_from(&root.join("leds"), &root);
            let light = lights.internal().unwrap();

            // The first read failed. The watch has a level waiting
            // before app_server registers its receiver.
            let mut rig = crate::test_panels::Rig::start();
            let (tx, rx) = calloop::channel::channel();
            let (jobs, writes) = channel();
            rig.state.power.jobs = Some(jobs);
            rig.state.power.keyboard = Some(light.clone());
            rig.state.power.keyboard_level = light.level();
            assert_eq!(rig.state.power_status().keyboard_backlight, None);
            tx.send(2).unwrap();
            rig.state.power.keyboard_changed = Some(rx);
            rig.state.listen_to_keyboard_light();
            rig.step();
            assert_eq!(rig.state.power_status().keyboard_backlight, Some(olo_system::backlight::to_level(2, 3)));

            rig.state.backend_data.woken.clear();
            tx.send(2).unwrap();
            rig.step();
            assert!(rig.state.backend_data.woken.is_empty(), "a duplicate woke the display");
            assert!(writes.try_recv().is_err(), "a report wrote back to the keyboard");

            rig.state.power.display_asleep = true;
            rig.state.power_activity();
            assert!(matches!(writes.try_recv(), Ok(Job::KeyboardBacklight(2))));
        });
    }

    #[cfg(feature = "udev")]
    fn convertible() -> crate::test_panels::Rig {
        let mut rig = crate::test_panels::Rig::start();
        rig.state.plug_display("DSI-2", false).unwrap();
        // The child has its own empty TMPDIR. The test supplies each
        // reading by writing the corresponding IIO file there.
        rig.state.sensors.tilt = Some(std::env::temp_dir());
        rig.state.sensors.light = Some(std::env::temp_dir());
        rig.state.listen_to_sensors();
        rig
    }

    #[cfg(feature = "udev")]
    #[test]
    fn unfolding_during_sleep_restores_the_saved_rotation() {
        crate::test_panels::isolated("power::tests::unfolding_during_sleep_restores_the_saved_rotation", || {
            let mut rig = convertible();
            for (axis, value) in [("x", "-9"), ("y", "0"), ("z", "0")] {
                std::fs::write(std::env::temp_dir().join(format!("in_accel_{axis}_raw")), value).unwrap();
            }
            let panel = rig.panels[0].clone();
            let normal = panel.current_transform();
            rig.state.tablet_mode(true);
            while panel.current_transform() == normal {
                rig.step();
            }
            let portrait = crate::desktop::rotation_transform(90);
            assert_eq!(panel.current_transform(), portrait);
            rig.state.power.display_asleep = true;
            rig.state.power_changed();
            assert_eq!(panel.current_transform(), portrait);
            rig.state.tablet_mode(false);
            rig.state.power.display_asleep = false;
            rig.state.power_changed();
            assert_eq!(panel.current_transform(), normal);
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn manual_rotation_wins_before_the_first_tilt() {
        crate::test_panels::isolated("power::tests::manual_rotation_wins_before_the_first_tilt", || {
            let mut rig = convertible();
            rig.state.tablet_mode(true);
            let config = olo_protocol::OutputConfig { rotation: Some(270), ..Default::default() };
            rig.state.configure_output("DSI-1", config).unwrap();
            assert_eq!(rig.panels[0].current_transform(), crate::desktop::rotation_transform(270));
            assert_eq!(rig.state.output_infos()[0].auto_rotate, Some(false));
        });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn the_first_light_reading_saves_only_a_current_choice() {
        crate::test_panels::isolated("power::tests::the_first_light_reading_saves_only_a_current_choice", || {
            let mut rig = convertible();
            let key = crate::desktop::display_key(&rig.panels[0]);
            let light = |on| olo_protocol::OutputConfig { auto_brightness: Some(on), ..Default::default() };
            rig.state.configure_output("DSI-1", light(true)).unwrap();
            rig.state.set_brightness(0.8);
            rig.state.configure_output("DSI-1", light(false)).unwrap();
            rig.state.set_brightness(0.5);
            rig.state.configure_output("DSI-1", light(true)).unwrap();
            let raw = std::env::temp_dir().join("in_illuminance_raw");
            std::fs::write(&raw, "0").unwrap();
            while rig.state.sensors.lux.is_none() {
                rig.step();
            }
            assert_eq!(rig.state.settings.display.auto_brightness_for(&key, "DSI-1"), (true, 0.0));

            rig.state.configure_output("DSI-1", light(false)).unwrap();
            std::fs::remove_file(&raw).unwrap();
            rig.state.configure_output("DSI-1", light(true)).unwrap();
            rig.state.set_brightness(0.6);
            // The slider's own save has already happened before the sample.
            rig.state.power_displays_tick();
            std::fs::write(&raw, "0").unwrap();
            while rig.state.sensors.lux.is_none() {
                rig.step();
            }
            rig.state.power_displays_tick();
            crate::test_panels::settled();
            let (_, bias) = crate::desktop::load_settings().display.auto_brightness_for(&key, "DSI-1");
            assert!((bias - 0.4).abs() < 0.01, "saved bias was {bias}");
            rig.state.configure_output("DSI-1", light(false)).unwrap();
        });
    }

    /// The first panel's backlight in a folder of its own at `level`,
    /// what the power worker would write to it recorded, and a device in
    /// a remote session (the service's end returned, to keep it open).
    #[cfg(feature = "udev")]
    fn remote_session_with_a_backlight(rig: &mut crate::test_panels::Rig, level: f32) -> (tempfile::TempDir, Receiver<Job>, std::os::unix::net::UnixStream) {
        use olo_protocol::remote_desktop::{Ask, Device, Size};
        let (tx, rx) = channel();
        rig.state.power.jobs = Some(tx);
        let root = tempfile::tempdir().unwrap();
        let (class, data) = (root.path().join("backlight"), root.path().join("data"));
        std::fs::create_dir_all(class.join("panel")).unwrap();
        std::fs::create_dir(&data).unwrap();
        std::fs::write(class.join("panel/max_brightness"), "1000").unwrap();
        std::fs::write(class.join("panel/brightness"), "1").unwrap();
        std::fs::write(data.join("+backlight:panel"), "E:OLO_CONNECTOR=DSI-1\nE:OLO_INTERNAL=1\n").unwrap();
        let panel = rig.panels[0].clone();
        rig.state.settings.display.config_mut(&crate::desktop::display_key(&panel), &panel.name()).brightness = Some(level);
        rig.state.discover_brightness();
        let Ok(Job::FindDisplays(names)) = rx.try_recv() else { panic!("expected display discovery") };
        rig.state.displays_found(Displays::backlights(names, Backlights::read_from(&class, &data)));
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        rig.state.remote_test_client(ours);
        rig.state.remote_ask(Ask::Enter { device: Device { name: "sam-macbook".into(), network: "Tailscale".into() }, size: Size { width: 1600, height: 1000, scale: 1.25 } });
        assert_eq!(rig.state.backend_data.displays, [false], "the computer's own displays are dark");
        rx.try_iter().for_each(drop);
        (root, rx, theirs)
    }

    /// The raw levels written to the backlight since last asked.
    #[cfg(feature = "udev")]
    fn backlight_writes(rx: &Receiver<Job>) -> Vec<u32> {
        rx.try_iter()
            .filter_map(|job| match job {
                Job::Brightness(_, raw) => Some(raw),
                _ => None,
            })
            .collect()
    }

    /// The curtain over a remote session is lit on a built-in display
    /// that slept for idleness. The displays' sleep put the backlight at
    /// 0, and a key at the computer showed the curtain on a dark panel.
    /// Nor does the displays' sleep put it out while the curtain shows. As
    /// the curtain goes, the backlight goes back to 0, and when the device
    /// leaves the displays wake lit.
    #[cfg(feature = "udev")]
    #[test]
    fn the_curtain_over_a_remote_session_is_lit_on_a_display_that_slept() {
        use crate::test_panels::{Rig, isolated};
        isolated("power::tests::the_curtain_over_a_remote_session_is_lit_on_a_display_that_slept", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let (_root, rx, _service) = remote_session_with_a_backlight(&mut rig, 0.5);
            let lit = olo_system::backlight::to_raw(0.5, 1000);
            rig.state.settings.power.display_off_minutes = 1;
            rig.state.settings.power.battery_display_off_minutes = None;
            rig.state.settings.power.lock_on_display_off = false;

            assert!(rig.state.remote_console_input(Some((30, true)), false));
            assert!(rig.state.remote_desktop.curtain_up());
            assert_eq!(rig.state.backend_data.displays.last(), Some(&true));
            assert_eq!(backlight_writes(&rx), [0u32; 0], "awake, the backlight is already lit");
            rig.state.power.last_activity = Instant::now() - Duration::from_secs(120);
            rig.state.power_tick();
            assert!(rig.state.power.display_asleep);
            assert_eq!(backlight_writes(&rx), [0u32; 0], "the curtain stays lit while it shows");
            rig.state.test_curtain_time_up();
            assert_eq!(rig.state.backend_data.displays.last(), Some(&false));
            assert_eq!(backlight_writes(&rx), [0], "the curtain gone, the backlight is out as the displays' sleep left it");

            assert!(rig.state.remote_console_input(Some((30, true)), false));
            assert_eq!(rig.state.backend_data.displays.last(), Some(&true));
            assert_eq!(backlight_writes(&rx), [lit], "the curtain is lit");
            assert!(rig.state.remote_console_input(Some((30, true)), false));
            assert_eq!(backlight_writes(&rx), [0u32; 0], "lit once, not at each key");

            rig.state.remote_ask(olo_protocol::remote_desktop::Ask::Leave);
            assert_eq!(backlight_writes(&rx), [lit], "the device gone, the displays wake lit");
        });
    }

    /// The device's input once the displays have slept wakes them for the
    /// session and leaves their backlight at 0; the curtain a key at the
    /// computer shows after it is lit all the same. It stayed dark: the
    /// displays counted as awake, so the curtain left the backlight as it
    /// was. The device's input under the curtain lights none of the
    /// computer's own lights either (it lit the keyboard's).
    #[cfg(feature = "udev")]
    #[test]
    fn the_curtain_is_lit_after_the_devices_input_woke_the_sleeping_displays() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::remote_desktop::{Ask, Input};
        isolated("power::tests::the_curtain_is_lit_after_the_devices_input_woke_the_sleeping_displays", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let (root, rx, _service) = remote_session_with_a_backlight(&mut rig, 0.5);
            let lit = olo_system::backlight::to_raw(0.5, 1000);
            let leds = root.path().join("leds");
            std::fs::create_dir_all(leds.join("asus::kbd_backlight")).unwrap();
            std::fs::write(leds.join("asus::kbd_backlight/max_brightness"), "3").unwrap();
            rig.state.power.keyboard = Backlights::read_from(&leds, root.path()).internal().cloned();
            rig.state.power.keyboard_level = Some(0.5);
            rig.state.settings.power.display_off_minutes = 1;
            rig.state.settings.power.battery_display_off_minutes = None;
            rig.state.settings.power.lock_on_display_off = false;
            let lights = |rx: &Receiver<Job>| {
                rx.try_iter()
                    .filter_map(|job| match job {
                        Job::Brightness(_, raw) => Some(format!("backlight {raw}")),
                        Job::KeyboardBacklight(_) => Some("keyboard light".into()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            rig.state.power.last_activity = Instant::now() - Duration::from_secs(120);
            rig.state.power_tick();
            assert!(rig.state.power.display_asleep);
            rx.try_iter().for_each(drop);

            let moved = |x: f64| Ask::Input { events: vec![Input::Pointer { x, y: 300.0 }] };
            rig.state.remote_ask(moved(100.0));
            assert!(!rig.state.power.display_asleep, "the session counts it as use");
            assert_eq!(lights(&rx), [""; 0], "the device lights none of the computer's own");

            assert!(rig.state.remote_console_input(Some((30, true)), false));
            assert_eq!(lights(&rx), [format!("backlight {lit}")], "the curtain is lit");
            rig.state.remote_ask(moved(200.0));
            assert_eq!(lights(&rx), [""; 0], "nor under the curtain");
            rig.state.test_curtain_time_up();
            assert_eq!(lights(&rx), ["backlight 0"], "the curtain gone, the backlight is out again");

            rig.state.remote_ask(Ask::Leave);
            assert_eq!(lights(&rx), [format!("backlight {lit}"), "keyboard light".into()], "the device gone, the computer's lights back");
        });
    }

    /// A remote device's keys for the computer's own hardware do nothing
    /// while it has the session. Its brightness keys changed the
    /// backlight of a display kept dark for it, and its keyboard light,
    /// airplane and sleep keys acted on the computer too. Its volume keys
    /// still work, and once it has left the computer's own brightness
    /// keys do again.
    #[cfg(feature = "udev")]
    #[test]
    fn a_remote_devices_keys_leave_the_computers_own_hardware_alone() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::remote_desktop::{Ask, Input};
        isolated("power::tests::a_remote_devices_keys_leave_the_computers_own_hardware_alone", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let (_root, rx, _service) = remote_session_with_a_backlight(&mut rig, 0.5);
            rig.state.power.keyboard_level = Some(0.5);
            let what = |rx: &Receiver<Job>| {
                rx.try_iter()
                    .filter_map(|job| match job {
                        Job::Brightness(..) => Some("brightness"),
                        Job::KeyboardBacklight(_) => Some("keyboard light"),
                        Job::Suspend => Some("sleep"),
                        Job::ToggleAirplane => Some("airplane"),
                        Job::Volume(_) => Some("volume"),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };

            let pressed = [keys::BRIGHTNESS_UP, keys::BRIGHTNESS_DOWN, keys::KBD_UP, keys::KBD_TOGGLE, keys::RFKILL, keys::SLEEP, keys::VOLUME_UP];
            let events = pressed.into_iter().flat_map(|key| [Input::Key { key, pressed: true }, Input::Key { key, pressed: false }]).collect();
            rig.state.remote_ask(Ask::Input { events });
            assert_eq!(what(&rx), ["volume"]);

            rig.state.remote_ask(Ask::Leave);
            what(&rx);
            let status = rig.state.power_status();
            assert_eq!((status.brightness, status.keyboard_backlight), (Some(0.5), Some(0.5)), "the levels as they were");
            assert!(rig.state.media_key(keys::BRIGHTNESS_UP, true));
            assert_eq!(what(&rx), ["brightness"], "the computer's own key works again");
        });
    }

    /// While a remote device has the session, the computer's own lights
    /// aren't offered and a program can't change them. Preferences showed
    /// a brightness slider on REMOTE-1 and the computer's keyboard light,
    /// and its sliders and `olo` lit a display kept dark for the device
    /// and kept the level. The power status has neither light, told to
    /// programs as the device enters; a request to set one is refused
    /// with the reason, and nothing is written or kept. Once the device
    /// has left, both lights are offered and told again, and work.
    #[cfg(feature = "udev")]
    #[test]
    fn programs_cant_change_the_computers_own_lights_during_a_remote_session() {
        use crate::test_panels::{Rig, isolated};
        use olo_protocol::{EventKind, Reply, Request, remote_desktop::Ask};
        use std::io::{BufRead, BufReader};
        isolated("power::tests::programs_cant_change_the_computers_own_lights_during_a_remote_session", || {
            let mut rig = Rig::start();
            let _locker = rig.locker();
            let (watcher, watched) = crate::ipc::Conn::test_pair();
            assert_eq!(rig.state.handle_ipc(Request::SubscribeTo { events: vec![EventKind::Power] }, &watcher), Some(Reply::Ok));
            watched.set_nonblocking(true).unwrap();
            let mut watched = BufReader::new(watched);
            // (The last power status programs were told since asked.)
            let mut told = || {
                let (mut last, mut line) = (None, String::new());
                while watched.read_line(&mut line).is_ok_and(|n| n > 0) {
                    if let Ok(Reply::Event { event: Event::PowerChanged { status } }) = serde_json::from_str(&line) {
                        last = Some((status.brightness, status.keyboard_backlight));
                    }
                    line.clear();
                }
                last
            };
            rig.state.power.keyboard_level = Some(0.5);
            let (_root, rx, _service) = remote_session_with_a_backlight(&mut rig, 0.5);
            let (conn, _peer) = crate::ipc::Conn::test_pair();
            let panel = rig.panels[0].clone();
            let key = crate::desktop::display_key(&panel);
            let lights = |rx: &Receiver<Job>| rx.try_iter().filter(|job| matches!(job, Job::Brightness(..) | Job::KeyboardBacklight(_))).count();
            let offered = |rig: &Rig| {
                let status = rig.state.power_status();
                (status.brightness, status.keyboard_backlight)
            };

            assert_eq!(told(), Some((None, None)), "programs told neither light as the device entered");
            assert_eq!(offered(&rig), (None, None), "neither light offered during the session");
            let refused = Some(Reply::Error { message: "The computer's own displays are kept dark while a remote device is connected.".into() });
            for ask in [
                Request::SetBrightness { level: 0.9 },
                Request::SetKeyboardBacklight { level: 0.9 },
                Request::SetOutputBrightness { name: panel.name(), level: 0.9 },
                olo_protocol::OutputEdit::Brightness { level: 0.9 }.request(panel.name(), Some([13; 16])),
            ] {
                assert_eq!(rig.state.handle_ipc(ask, &conn), refused);
            }
            assert_eq!(lights(&rx), 0, "nothing written to the backlight or the keyboard's light");
            assert_eq!(rig.state.settings.display.brightness_for(&key, &panel.name()), 0.5, "the saved level kept");

            rig.state.remote_ask(Ask::Leave);
            assert_eq!(told(), Some((Some(0.5), Some(0.5))), "programs told both lights again as it left");
            assert_eq!(offered(&rig), (Some(0.5), Some(0.5)), "both lights offered again, as they were");
            rx.try_iter().for_each(drop);
            assert_eq!(rig.state.handle_ipc(Request::SetBrightness { level: 0.9 }, &conn), Some(Reply::Ok));
            assert_eq!(backlight_writes(&rx), [olo_system::backlight::to_raw(0.9, 1000)], "the device gone, it works again");
        });
    }
}
