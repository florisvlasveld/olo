//! The fork's Deskbar setting, `deskbar.list_apps` (docs/FORK.md on
//! `fork-only`). Preferences turns it off so that the Shelf lists the
//! running applications, and app_server keeps it in `app_server.json`.
//! Upstream reads and writes `DeskbarSettings` through a `Wire` struct
//! that names each field. A sync that leaves `list_apps` out of it reads
//! every saved file as on and never writes the setting, and Deskbar lists
//! the applications again after the next start.

use olo_protocol::Settings;

#[test]
fn list_apps_off_is_read_back_from_the_settings_file() {
    let read = |json: &str| serde_json::from_str::<Settings>(json).unwrap().deskbar.list_apps;
    assert!(!read(r#"{"deskbar": {"list_apps": false, "running_group": true, "place": "top"}}"#), "a saved false was read as on");
    // A file from before the setting, or saved by upstream's app_server,
    // lists them, as upstream does.
    assert!(read(r#"{"deskbar": {"running_group": true}}"#));
    assert!(read("{}"));
    let mut off = Settings::default();
    off.deskbar.list_apps = false;
    let again: Settings = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
    assert!(!again.deskbar.list_apps, "written and read back, it was on");
}
