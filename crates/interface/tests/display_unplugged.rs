//! A display unplugged leaves the displays a program knows, and one
//! plugged in again is in them once. The Wayland client had kept every
//! `wl_output` it was ever offered: one the compositor removed stayed in
//! `display_names()` under its name, and when the display came back two
//! outputs had that name. A layer surface asked for by name could go on
//! the dead one: Deskbar's bar for a monitor that blinked off for 0.6 s
//! didn't come back until Deskbar was restarted (2026-12-14).
//!
//! Live: a headless app_server with two screens (`tools/dev/tsession`),
//! its second unplugged and plugged in again (`Request::PlugDisplay`, as
//! a monitor's cable would be), and this program connected to it over
//! Wayland. Build app_server and olo-bus first, then run
//! `cargo test -p olo-interface --test display_unplugged -- --ignored`.

#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

use std::{
    path::PathBuf,
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};

use olo_protocol::{Client, Request};

const HANG_GUARD: Duration = Duration::from_secs(75);
const WAIT: Duration = Duration::from_secs(10);
/// How long with no change the displays count as settled.
const QUIET: Duration = Duration::from_millis(500);
const SESSION: &str = "unplug";
const GOES: &str = "HEADLESS-2";

#[test]
#[ignore = "live: a headless app_server with two screens, with app_server and olo-bus built"]
fn a_display_unplugged_is_forgotten_and_listed_once_when_back() {
    if std::env::var_os("OLO_DISPLAY_UNPLUGGED_CHILD").is_some() {
        return connected();
    }
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
    for bin in ["olo-app-server", "olo-bus"] {
        if !target.join("debug").join(bin).try_exists().unwrap() {
            eprintln!("not tried: {bin} is missing from the dev build. Run cargo build -p app_server -p olo-bus");
            return;
        }
    }
    let scratch = test_dir::new("du");
    let dir = scratch.path();
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    let session = |action: &str| {
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.args(["-I", concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/dev/tsession"), action, SESSION])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", dir)
            .env("CARGO_TARGET_DIR", &target)
            .env("OLO_REALTIME", "0")
            .env("OLO_POOL_PORT", "0")
            .env("OLO_POOL_PROXY_PORT", "0")
            .env("TSESSION_DIR", dir)
            .env("HOME", &home);
        cmd
    };
    struct Stop(Command);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.status();
        }
    }
    let stop = Stop(session("stop"));
    assert!(session("start").args(["1280x800,1280x800", "--owner", "none", "--home"]).arg(&home).status().unwrap().success());
    let env: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(format!("desks/{SESSION}/env.json"))).unwrap()).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", dir)
        .env("OLO_REALTIME", "0")
        .env("OLO_DISPLAY_UNPLUGGED_CHILD", "1")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}/no-bus", dir.display()))
        .env("PULSE_SERVER", format!("unix:{}/no-sound", dir.display()));
    for (key, value) in env.as_object().unwrap() {
        if let Some(value) = value.as_str() {
            child.env(key, value);
        }
    }
    child.args(["--ignored", "--exact", std::thread::current().name().unwrap()]);
    let result = child.status().unwrap();
    drop(stop);
    scratch.close().unwrap();
    assert!(result.success(), "{result:?}");
}

/// In the session: the program's displays as the second screen goes and
/// comes back.
fn connected() {
    std::thread::spawn(|| {
        std::thread::sleep(HANG_GUARD);
        eprintln!("hang guard: the displays never settled");
        std::process::exit(1);
    });
    let (changed, changes) = mpsc::channel();
    olo_interface::on_displays_changed(move || {
        let _ = changed.send(());
    });
    let (ran, running) = mpsc::channel();
    let app = std::thread::spawn(move || {
        olo_interface::run("olo.display-unplugged-test", |_| {
            olo_interface::stay_resident();
            let _ = ran.send(());
        })
    });
    running.recv_timeout(WAIT).expect("the program runs");
    let program = Program(Some(app));

    let both = settled(&changes, "both screens listed", |names| names == ["HEADLESS-1", GOES]);
    assert_eq!(both, ["HEADLESS-1", GOES]);

    plug(&changes, false);
    let one = settled(&changes, "the second screen gone", |names| names == ["HEADLESS-1"]);
    assert_eq!(one, ["HEADLESS-1"], "a display unplugged is still listed");

    plug(&changes, true);
    let back = settled(&changes, "the second screen back", |names| names == ["HEADLESS-1", GOES]);
    assert_eq!(back, ["HEADLESS-1", GOES], "a display plugged in again is listed more than once");
    drop(program);
}

/// The program, ended and waited for as the test ends (an assertion's
/// panic too), so it never exits with its display thread mid-call.
struct Program(Option<std::thread::JoinHandle<()>>);

impl Drop for Program {
    fn drop(&mut self) {
        olo_interface::quit();
        if let Some(app) = self.0.take() {
            let _ = app.join();
        }
    }
}

/// The test session's second screen unplugged or plugged in again (what
/// the program was told before it let go).
fn plug(changes: &mpsc::Receiver<()>, plugged: bool) {
    while changes.try_recv().is_ok() {}
    let mut app_server = Client::connect().expect("app_server's socket");
    app_server.request(&Request::PlugDisplay { name: GOES.into(), plugged }).expect("app_server plugs the screen");
}

/// The displays' names, sorted, once the program has been told of no
/// change for `QUIET` and `done` says so, or once `WAIT` has passed (for
/// the assertion to show). Not at the first change: when a display came
/// back, the other one's change could come first, and the dead copy
/// still listed was the name expected.
fn settled(changes: &mpsc::Receiver<()>, what: &str, done: impl Fn(&[String]) -> bool) -> Vec<String> {
    let names = || {
        let mut names: Vec<String> = olo_interface::display_names().into_iter().flatten().collect();
        names.sort();
        names
    };
    let until = Instant::now() + WAIT;
    let now = loop {
        if changes.recv_timeout(QUIET).is_ok() {
            continue;
        }
        let now = names();
        // (Not yet: the next change, as long as `WAIT` allows.)
        if done(&now) || changes.recv_timeout(until.saturating_duration_since(Instant::now())).is_err() {
            break names();
        }
    };
    eprintln!("{what}: {now:?}");
    now
}
