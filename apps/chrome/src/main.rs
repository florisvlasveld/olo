//! olo-chrome: Google Chrome in Olo's applications. When Olo has its own
//! copy of Chrome it starts it, with the arguments it was given; when it
//! hasn't, it offers to download it from Google (install.rs), shows the
//! download (which can be cancelled) and starts Chrome once it's in. With
//! Chrome installed on the computer too (Google's package, in
//! /opt/google/chrome), it offers that one beside the download and keeps
//! the choice in Olo's settings (Preferences ▸ Google Chrome); Olo
//! Passwords goes into that one once Olo Doctor lists it for the computer
//! (extension.rs). New profiles get Olo's title bar and the system's
//! colours (prefs.rs). With a Chrome already running on the profile, the
//! link is handed to it directly (singleton.rs), with no second Chrome
//! started.

mod choose;
mod codes;
mod downloads;
mod extension;
mod host;
mod install;
mod prefs;
mod profile;
mod singleton;
mod slack;
#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use install::Progress;
use olo_kit::{
    ClickEvent, Cx, Element, FocusHandle, InteractiveElement as _, KeyDownEvent, ParentElement as _, Styled as _, View, WindowOptions, div,
    instance::{self, Launch},
    metrics as m, px,
    widgets::{AlertFrame, Button, StatusBar, StringView, alert_height, alert_width, button_row, paragraph},
};

const APP_ID: &str = "olo.chrome";

const OFFER: &str = "Google Chrome isn’t on this computer yet.\n\nOlo can download it from Google and keep it in your home folder, \
                     with nothing else to install.";

/// The offer's buttons: Cancel, and Download (the default).
const OFFER_BUTTONS: &[&str] = &["Cancel", "Download"];

/// The offer with Chrome installed on the computer, and its buttons.
const OFFER_ON_COMPUTER: &str = "Google Chrome is installed on this computer, but Olo has no copy of its own.\n\n\
                                 Olo can start the installed Chrome, which your system keeps up to date, or download its own \
                                 from Google into your home folder. Olo Passwords works in Olo’s own copy, and in the installed \
                                 Chrome once Olo Doctor adds it.";
const ON_COMPUTER_BUTTONS: &[&str] = &["Cancel", "Download Olo’s Own", "Use Installed Chrome"];
const SAVING_CHOICE: &str = "Saving which Chrome to start…";
const CHOICE_NOT_SAVED: &str = "Olo couldn’t save your Chrome choice. Try again or choose Download Olo’s Own.";
const CHROME_NOT_STARTED: &str = "Olo saved your choice but couldn’t start the installed Chrome.";

enum ChoiceFailure {
    Save,
    Launch,
}

enum State {
    Offer,
    SavingChoice,
    ChoiceFailed(ChoiceFailure),
    Working(Progress),
    Failed(String),
}

/// What the window is told.
enum Msg {
    /// How the download is going (from its thread).
    Progress(Progress),
    /// The offer's or the failure's buttons: Cancel (0), the download (1),
    /// or the Chrome installed on the computer (2).
    Choose(usize),
    /// The installed Chrome started, or the reason the worker stopped.
    ChoiceFinished(Result<(), ChoiceFailure>),
    /// The download's Cancel.
    Stop,
}

/// The window that offers to download Chrome, on olo-kit: a view told
/// how it's going by the download's thread.
struct Installer {
    args: Vec<String>,
    /// The Chrome installed on the computer, offered beside the download.
    on_computer: Option<PathBuf>,
    state: State,
    cancel: Arc<AtomicBool>,
    /// The window's keyboard (Return and Escape are the alert's).
    focus: FocusHandle,
}

impl Installer {
    fn start(&mut self, cx: &mut Cx<Self>) {
        self.cancel = Arc::new(AtomicBool::new(false));
        self.state = State::Working(Progress::Looking);
        let (to, cancel, args) = (cx.messenger(), self.cancel.clone(), self.args.clone());
        std::thread::Builder::new()
            .name("install".into())
            .spawn(move || {
                install::install(&cancel, &|p| {
                    let p = match p {
                        Progress::Done(chrome) if !cancel.load(Ordering::Relaxed) => match start_chrome(&chrome, &args, true, &cancel) {
                            Ok(()) => Progress::Done(chrome),
                            Err(e) => Progress::Failed(e.to_string()),
                        },
                        other => other,
                    };
                    to.send(Msg::Progress(p));
                })
            })
            .expect("thread");
        cx.invalidate();
    }

    /// The offer's or the failure's buttons: Cancel quits, Download (or
    /// Try Again) starts the download, Use Installed Chrome keeps that
    /// choice (on a thread: app_server is asked) and then starts it.
    fn choose(&mut self, i: usize, cx: &mut Cx<Self>) {
        match (&self.state, i) {
            (State::SavingChoice | State::Working(_), _) => {}
            (_, 0) => {
                self.stop();
                olo_kit::quit();
            }
            (State::Offer | State::ChoiceFailed(ChoiceFailure::Save), 2) | (State::ChoiceFailed(ChoiceFailure::Launch), 1) => {
                let Some(chrome) = &self.on_computer else { return };
                self.cancel = Arc::new(AtomicBool::new(false));
                let (chrome, args, cancel) = (chrome.clone(), self.args.clone(), self.cancel.clone());
                self.state = State::SavingChoice;
                cx.invalidate();
                let to = cx.messenger();
                std::thread::Builder::new()
                    .name("keep-choice".into())
                    .spawn(move || {
                        let result = keep_choice().and_then(|()| {
                            start_chrome(&chrome, &args, false, &cancel).map_err(|e| {
                                tracing::warn!("could not start Chrome: {e}");
                                ChoiceFailure::Launch
                            })
                        });
                        to.send(Msg::ChoiceFinished(result));
                    })
                    .expect("thread");
            }
            (_, 1) => self.start(cx),
            _ => {}
        }
    }

    /// The button Return presses: Use Installed Chrome where it's offered,
    /// else Download (or Try Again).
    fn default_choice(&self) -> usize {
        if matches!(self.state, State::Offer | State::ChoiceFailed(ChoiceFailure::Save)) && self.on_computer.is_some() { 2 } else { 1 }
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        olo_net::nudge();
    }
}

impl View for Installer {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        match message {
            // Cancel pressed before the install finished wins: Chrome
            // isn't started, and the window offers again.
            Msg::Progress(Progress::Done(_) | Progress::Failed(_)) if self.cancel.load(Ordering::Relaxed) => self.state = State::Offer,
            Msg::Progress(Progress::Done(_)) => olo_kit::quit(),
            Msg::ChoiceFinished(Ok(())) => olo_kit::quit(),
            Msg::ChoiceFinished(Err(why)) => self.state = State::ChoiceFailed(why),
            // Back where it started, to offer again.
            Msg::Progress(Progress::Cancelled) => self.state = State::Offer,
            Msg::Progress(Progress::Failed(why)) => self.state = State::Failed(why),
            Msg::Progress(p) => self.state = State::Working(p),
            Msg::Choose(i) => return self.choose(i, cx),
            Msg::Stop => return self.stop(),
        }
        cx.invalidate();
    }

    /// Closed from its tab: the download stops.
    fn window_closing(&mut self, _: &mut Cx<Self>) {
        self.stop();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        self.focus.focus_if_none(cx);
        // (The last is the default.)
        let alert_buttons = |labels: &[&'static str], cx: &Cx<Self>| {
            let mut row = button_row();
            let enabled = !matches!(self.state, State::SavingChoice);
            for (i, label) in labels.iter().enumerate() {
                row = row.child(Button::new(*label).enabled(enabled).default(enabled && i + 1 == labels.len()).on_click(cx.msg_with(move |_: &ClickEvent| Msg::Choose(i))));
            }
            row
        };
        let frame = AlertFrame::new("installer");
        let content = match &self.state {
            State::Offer if self.on_computer.is_some() => frame.child(paragraph(OFFER_ON_COMPUTER)).child(div().flex_1()).child(alert_buttons(ON_COMPUTER_BUTTONS, cx)),
            State::Offer => frame.child(paragraph(OFFER)).child(div().flex_1()).child(alert_buttons(OFFER_BUTTONS, cx)),
            State::SavingChoice => frame.child(paragraph(SAVING_CHOICE)).child(div().flex_1()).child(alert_buttons(ON_COMPUTER_BUTTONS, cx)),
            State::ChoiceFailed(ChoiceFailure::Save) => frame.child(paragraph(CHOICE_NOT_SAVED)).child(div().flex_1()).child(alert_buttons(ON_COMPUTER_BUTTONS, cx)),
            State::ChoiceFailed(ChoiceFailure::Launch) => frame.child(paragraph(CHROME_NOT_STARTED)).child(div().flex_1()).child(alert_buttons(&["Cancel", "Try Again"], cx)),
            State::Failed(why) => frame.child(paragraph(format!("Google Chrome couldn't be installed.\n\n{why}"))).child(div().flex_1()).child(alert_buttons(&["Cancel", "Try Again"], cx)),
            State::Working(progress) => {
                let (title, fraction, amount, version) = match progress {
                    Progress::Downloading { version, got, total } => {
                        ("Downloading Google Chrome…", if *total > 0 { *got as f32 / *total as f32 } else { 0.0 }, format!("{} of {}", size_text(*got), size_text(*total)), Some(version.clone()))
                    }
                    Progress::Unpacking { version } => ("Installing Google Chrome…", 1.0, String::new(), Some(version.clone())),
                    _ => ("Looking for the newest Google Chrome…", 0.0, String::new(), None),
                };
                let unpacking = matches!(progress, Progress::Unpacking { .. });
                let mut col = div().flex().flex_col().gap(px(m::SPACING)).child(StatusBar::new(fraction).label(title).trailing(amount));
                if let Some(v) = version {
                    col = col.child(StringView::new(format!("Version {v}, from Google's repository")).dim(true));
                }
                frame.child(col).child(div().flex_1()).child(button_row().child(Button::new("Cancel").enabled(!unpacking).on_click(cx.msg_with(|_: &ClickEvent| Msg::Stop))))
            }
        };
        // Return takes the default, Escape cancels, as an alert's.
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|a: &mut Self, e: &KeyDownEvent, cx| {
                if e.keystroke.modifiers.modified() {
                    return;
                }
                match e.keystroke.key.as_str() {
                    "enter" => a.choose(a.default_choice(), cx),
                    "escape" if matches!(a.state, State::Working(_)) => a.stop(),
                    "escape" => a.choose(0, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(content)
    }
}

fn size_text(bytes: u64) -> String {
    let mb = bytes as f64 / 1_000_000.0;
    if mb >= 10.0 { format!("{mb:.0} MB") } else { format!("{mb:.1} MB") }
}

/// Chrome's arguments: `args`, told to draw with Wayland under Olo (left
/// to itself it goes by `XDG_SESSION_TYPE`, which a session needn't set,
/// and falls back to X11).
fn chrome_args(args: &[String], on_screen: bool) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 5);
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && !args.iter().any(|a| a.starts_with("--ozone-platform")) {
        out.push("--ozone-platform=wayland".to_owned());
    }
    if on_screen {
        if !args.iter().any(|a| a == "--no-default-browser-check") {
            out.push("--no-default-browser-check".to_owned());
        }
        // Chrome's search engine choice dialog takes keys meant for the page.
        const NO_CHOICE: &str = "--disable-search-engine-choice-screen";
        if !args.iter().any(|a| a.split('=').next() == Some(NO_CHOICE)) {
            out.push(NO_CHOICE.to_owned());
        }
        // Chrome on a screen publishes its page fields to AT-SPI with
        // this switch. Guarded fills and olo-screen tree read them there.
        const ACCESSIBILITY: &str = "--force-renderer-accessibility";
        if !args.iter().any(|a| a.split('=').next() == Some(ACCESSIBILITY)) {
            out.push(ACCESSIBILITY.to_owned());
        }
        out.extend(screen_features(args));
    } else {
        out.extend(args.iter().cloned());
    }
    out
}

/// On an agent screen, Chrome's What's New page kept away: it opened a tab
/// in front of the page an agent asked for (an agent's report, 2026-11-24).
/// Chrome heeds only its last `--disable-features`, so one given is added to.
fn screen_features(args: &[String]) -> Vec<String> {
    const OFF: &str = "ChromeWhatsNewUI";
    let mut out: Vec<String> = args.to_vec();
    match out.iter().rposition(|a| a.starts_with("--disable-features=")) {
        Some(i) if out[i].split('=').nth(1).is_some_and(|v| v.split(',').any(|f| f == OFF)) => {}
        Some(i) => out[i] = format!("{},{OFF}", out[i]),
        None => out.insert(0, format!("--disable-features={OFF}")),
    }
    out
}

/// Started on an agent screen (its profile starts ready: prefs.rs).
fn on_screen() -> bool {
    std::env::var_os("OLO_SCREEN").is_some_and(|s| !s.is_empty())
}

/// A token to bring Chrome's window forward with: a link opened from a
/// shell or an agent has no click to take one from, and without one
/// Chrome opens it in a window that may be on another workspace with
/// nothing to show it.
fn activation_token() -> Option<String> {
    // A fresh one, though the opener may have put its own in our
    // environment: that one is handed to a Chrome started here anyway, but
    // a Chrome running already got none (a link from an app that passes
    // its own token opened in a tab of a window that stayed behind), and
    // one inherited may be long spent. Else the opener's.
    olo_protocol::issue_activation_token(std::time::Duration::from_millis(500)).or_else(|| std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|t| !t.is_empty()))
}

fn chrome_command(chrome: &Path, args: &[String], token: Option<&str>) -> std::process::Command {
    let mut cmd = std::process::Command::new(chrome);
    cmd.args(chrome_args(args, on_screen()));
    // Its GPU process leaves a sleeping NVIDIA GPU asleep (loading
    // NVIDIA's drivers woke it, 2.4 s, and kept it awake: the displays'
    // GPU draws Chrome's pages).
    cmd.envs(olo_kit_base::gpu::asleep_env());
    if let Some(token) = token {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    }
    cmd
}

/// Profile folder `dir` made ready for `chrome`: Olo's defaults (an
/// agent screen's too) and Passwords (the extension and its host). Olo
/// lists the extension in Olo's own copy (`own`) itself; the Chrome
/// installed on the computer has it once Olo Doctor has listed it for
/// every Chrome on the computer, as root (its install folder is root's),
/// and keeps its own password saving until then (`prefs::apply`).
fn set_up_profile(chrome: &Path, dir: &Path, own: bool) {
    let listed = olo_system::chrome::listed(Path::new("/")).map(|p| p.id);
    prefs::apply(dir, on_screen(), own || listed.is_some());
    let Ok(exe) = std::env::current_exe() else { return };
    let done = if own {
        // (The installed Chrome no longer started: nothing for Olo Doctor.)
        let _ = std::fs::remove_file(install::root().join(olo_system::chrome::FOR_INSTALLED));
        let Some(install) = chrome.parent().and_then(|d| d.canonicalize().ok()) else { return };
        extension::set_up(&install::root(), &install, dir, &exe, listed.as_deref())
    } else {
        extension::set_up_installed(&install::root(), dir, &exe, listed.as_deref())
    };
    if let Err(e) = done {
        eprintln!("olo-chrome: couldn't set up Passwords in Chrome: {e}");
    }
}

/// The person's choice of the Chrome installed on the computer, kept in
/// Olo's settings (`chrome.use_installed`, which Preferences ▸ Google
/// Chrome changes) for every start after this one.
fn keep_choice() -> Result<(), ChoiceFailure> {
    use olo_protocol::{Client, Reply, Request};
    let reply = Client::connect().and_then(|client| client.answers_within(std::time::Duration::from_secs(5)).request(&Request::SetChromeChoice { use_installed: true }));
    match reply {
        Ok(Reply::Ok) => Ok(()),
        Err(e) => {
            tracing::warn!("could not save Chrome choice: {e}");
            Err(ChoiceFailure::Save)
        }
        _ => Err(ChoiceFailure::Save),
    }
}

/// Start Chrome on its own (it outlives us), its profile set up first
/// (the first start after it's installed or chosen).
fn start_chrome(chrome: &Path, args: &[String], own: bool, cancel: &AtomicBool) -> std::io::Result<()> {
    if let Some(dir) = prefs::user_data_dir(args) {
        set_up_profile(chrome, &dir, own);
    }
    let mut cmd = chrome_command(chrome, args, activation_token().as_deref());
    cmd.process_group(0);
    if cancel.load(Ordering::Relaxed) {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    cmd.spawn().map(|_| ())
}

/// `olo-chrome --olo-install`: Chrome downloaded from Google and put in
/// the home folder if it isn't there, with no window: each step a line
/// of JSON (`{"doing": "downloading", "fraction": 0.42}`), then
/// `{"chrome": VERSION, "was": true|false}` (was: there already) or
/// `{"error": WHY}` and status 1.
fn install_quietly() -> i32 {
    use std::io::Write as _;
    let say = |v: serde_json::Value| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{v}");
        let _ = out.flush();
    };
    if install::installed().is_some() {
        if let Err(why) = install::set_up(&install::root().join("current")) {
            say(serde_json::json!({ "error": why }));
            return 1;
        }
        say(serde_json::json!({ "chrome": install::current_version(), "was": true }));
        return 0;
    }
    let failed = std::cell::Cell::new(false);
    // (A line when what it does changes, and every twentieth of the download.)
    let last = std::cell::Cell::new((0u8, u64::MAX));
    install::install(&AtomicBool::new(false), &|p| match p {
        Progress::Looking => say(serde_json::json!({ "doing": "looking" })),
        Progress::Downloading { got, total, .. } => {
            let step = if total > 0 { got * 20 / total } else { 0 };
            if last.get() != (1, step) {
                last.set((1, step));
                say(serde_json::json!({ "doing": "downloading", "fraction": if total > 0 { (got as f64 / total as f64 * 100.0).round() / 100.0 } else { 0.0 } }));
            }
        }
        Progress::Unpacking { .. } => say(serde_json::json!({ "doing": "unpacking" })),
        Progress::Done(_) => say(serde_json::json!({ "chrome": install::current_version(), "was": false })),
        Progress::Failed(why) => {
            failed.set(true);
            say(serde_json::json!({ "error": why }));
        }
        Progress::Cancelled => failed.set(true),
    });
    i32::from(failed.get())
}

fn main() {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Chrome starting us as the Passwords extension's host.
    if args.first().is_some_and(|a| a.starts_with("chrome-extension://")) {
        return host::run();
    }
    // Chrome put here with no window to ask in (a Rex host's screens,
    // made ready before an agent first wants a page: `olo screen
    // install`): what it does, a line of JSON at a time.
    if args.first().map(String::as_str) == Some("--olo-install") {
        std::process::exit(install_quietly());
    }
    // Once a day, a newer copy of Olo's own is fetched in the background
    // (it is used from the next start on).
    if args.first().map(String::as_str) == Some("--olo-update") {
        if install::installed().is_some() {
            install::update_quietly();
        }
        return;
    }
    // The one installed on the computer where the person chose it (the
    // settings asked only where there is one).
    let on_computer = install::on_computer();
    let use_installed = on_computer.is_some() && olo_kit_base::settings::current().is_some_and(|s| s.chrome.use_installed);
    if let Some((chrome, own)) = install::chosen(use_installed) {
        // Its icons and entry (an install from before, or another place
        // this program now lives in). The installed Chrome's are the
        // system's (and an entry of the person's own isn't written over).
        if own
            && let Ok(exe) = std::env::current_exe()
            && !install::entry_is_current(&exe)
            && let Some(dir) = chrome.parent()
        {
            let _ = install::set_up(&dir.canonicalize().unwrap_or_else(|_| dir.to_owned()));
        }
        if own
            && install::update_due()
            && let Ok(exe) = std::env::current_exe()
        {
            let _ = std::process::Command::new(exe).arg("--olo-update").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).process_group(0).spawn();
        }
        let dir = prefs::user_data_dir(&args);
        let mut args = args;
        // A Chrome running on the profile, with two windows or more: which
        // one opens the link is asked first (choose.rs).
        if let Some(dir) = &dir
            && let Some(link) = choose::link_of(&args).map(str::to_owned)
            && let Some(pid) = singleton::holder(dir)
        {
            let windows = choose::windows(Some(pid));
            // One browser window: the link goes to it, in a tab ("if there
            // is one existing chrome window it should always open in
            // that": Ben, 2026-11-18). Left to itself, a running Chrome
            // opens a handed-over link in the profile it used last, and
            // makes a window for it if that profile has none (one of its
            // windows was open, and has been closed): a second window,
            // with one there. So the window's own profile is asked to
            // open it (its extension, whichever profile that is), and the
            // window brought forward; failing that (no extension that can
            // be asked: a private window, an older extension), it's
            // Chrome's hand-over, as before. (Chrome's own record of
            // which profiles have windows, `Local State`, is written when
            // it suits Chrome: in the trial it named the profile whose
            // window had gone.)
            if let [only] = windows.as_slice()
                && choose::open_in_window(pid, &link, only)
            {
                choose::activate(only.id);
                return;
            }
            if windows.len() >= 2 {
                let argv = std::iter::once(chrome.clone().into_os_string()).chain(chrome_args(&args, on_screen()).into_iter().map(Into::into)).collect();
                match choose::ask(pid, dir, argv, &link, windows) {
                    choose::Choice::Cancel | choose::Choice::Opened => return,
                    choose::Choice::NewWindow => args.insert(0, "--new-window".to_owned()),
                }
            }
        }
        // (Taken after the asking: one from before would bring forward
        // what was in front then.)
        let token = activation_token();
        // A Chrome running on the profile: the link handed to it.
        if let Some(dir) = &dir {
            let argv: Vec<std::ffi::OsString> = std::iter::once(chrome.clone().into_os_string()).chain(chrome_args(&args, on_screen()).into_iter().map(Into::into)).collect();
            let new_window = args.is_empty() || args.iter().any(|a| a == "--new-window" || a.starts_with("--app="));
            if singleton::hand_over(dir, &argv, token.as_deref(), new_window) {
                return;
            }
        }
        if let Some(dir) = dir {
            set_up_profile(&chrome, &dir, own);
        }
        let e = chrome_command(&chrome, &args, token.as_deref()).exec();
        eprintln!("olo-chrome: couldn't start {}: {e}", chrome.display());
        std::process::exit(1);
    }
    if instance::forward(APP_ID, &args) {
        return;
    }
    olo_kit::run(APP_ID, move |app| {
        instance::listen(APP_ID, olo_kit::proxy());
        // (Measured in the person's language, its words being the ones
        // shown; as wide as the buttons need, three of them with Chrome
        // installed on the computer.)
        let (offer, buttons) = if on_computer.is_some() { (OFFER_ON_COMPUTER, ON_COMPUTER_BUTTONS) } else { (OFFER, OFFER_BUTTONS) };
        let labels: Vec<_> = buttons.iter().map(|b| olo_kit::words::of(*b)).collect();
        let w = alert_width(&labels.iter().map(|l| l.as_ref()).collect::<Vec<&str>>());
        let h = alert_height(&olo_kit::words::of(offer), w) + 8.0;
        let window = olo_kit::open_window(WindowOptions::new("Google Chrome", w, h).min_size(w, h), move |_| Installer {
            args,
            on_computer,
            state: State::Offer,
            cancel: Arc::new(AtomicBool::new(false)),
            focus: FocusHandle::new(),
        });
        // (Launched again: the one there comes forward.)
        olo_kit::message_handler(app, move |message, _| {
            if message.is::<Launch>() {
                olo_kit::raise(Some(&window));
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_install_does_not_start_chrome_after_cancel() {
        let scratch = test_dir::new("chrome-cancelled-");
        let args = vec![format!("--user-data-dir={}", scratch.path().join("profile").display())];
        let launcher = scratch.path().join("absent/google-chrome");
        let mut lint = olo_kit::lint::Lint::new();
        let nodes = lint.tree_after(
            &WindowOptions::new("Google Chrome", 460.0, 220.0),
            move |_| Installer { args: args.clone(), on_computer: None, state: State::Working(Progress::Looking), cancel: Arc::new(AtomicBool::new(false)), focus: FocusHandle::new() },
            move |installer, cx| {
                installer.stop();
                installer.message(Msg::Progress(Progress::Done(launcher)), cx);
                assert!(matches!(installer.state, State::Offer));
                installer.message(Msg::Progress(Progress::Failed("cancelled".into())), cx);
            },
        );
        let buttons: Vec<_> = nodes.iter().filter(|n| n.role == "Button").filter_map(|n| n.name.as_deref()).collect();
        assert_eq!(buttons, olo_kit_base::words::tr_together(["Cancel", "Download"]).1);
    }

    #[test]
    fn a_screens_chrome_disables_the_search_engine_choice_once() {
        let args = ["--ozone-platform=wayland".to_owned(), "https://example.com".to_owned()];
        let launch = chrome_args(&args, true);
        assert_eq!(launch.iter().filter(|arg| *arg == "--disable-search-engine-choice-screen").count(), 1, "{launch:?}");
    }

    #[test]
    fn a_screens_chrome_keeps_an_explicit_search_engine_choice_switch_once() {
        for given in ["--disable-search-engine-choice-screen", "--disable-search-engine-choice-screen=1"] {
            let args = ["--ozone-platform=wayland".to_owned(), given.to_owned()];
            let launch = chrome_args(&args, true);
            let switches: Vec<_> = launch.iter().filter(|arg| arg.split('=').next() == Some("--disable-search-engine-choice-screen")).map(String::as_str).collect();
            assert_eq!(switches, [given], "{launch:?}");
        }
    }

    #[test]
    fn chrome_off_screen_keeps_its_search_engine_choice() {
        let args = ["--ozone-platform=wayland".to_owned(), "https://example.com".to_owned()];
        assert_eq!(chrome_args(&args, false), args);
    }

    #[test]
    fn chrome_publishes_page_fields_on_agent_screens() {
        let platform = "--ozone-platform=wayland".to_owned();
        let switch = "--force-renderer-accessibility";
        assert_eq!(chrome_args(std::slice::from_ref(&platform), true).iter().filter(|arg| arg.as_str() == switch).count(), 1);
        assert_eq!(chrome_args(std::slice::from_ref(&platform), false).as_slice(), std::slice::from_ref(&platform));
        let explicit = format!("{switch}=complete");
        let launch = chrome_args(&[platform, explicit.clone()], true);
        assert_eq!(launch.iter().filter(|arg| arg.split('=').next() == Some(switch)).collect::<Vec<_>>(), [&explicit]);
    }

    /// On a screen, What's New is turned off, added to the features a
    /// launch turns off already (Chrome heeds only the last such flag).
    #[test]
    fn a_screens_chrome_shows_no_whats_new() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(screen_features(&args(&["https://example.com"])), args(&["--disable-features=ChromeWhatsNewUI", "https://example.com"]));
        assert_eq!(screen_features(&args(&["--disable-features=Translate", "x"])), args(&["--disable-features=Translate,ChromeWhatsNewUI", "x"]));
        assert_eq!(screen_features(&args(&["--disable-features=ChromeWhatsNewUI"])), args(&["--disable-features=ChromeWhatsNewUI"]));
    }
}
