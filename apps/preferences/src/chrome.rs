//! Google Chrome (olo-chrome): which Chrome Olo starts. Olo's own copy is
//! downloaded from Google into the home folder and updated by Olo, and
//! Olo Passwords works in it (Olo lists its extension in Chrome's install
//! folder). The one Google's package installed for the whole computer is
//! updated by the system, and has Olo Passwords once Olo Doctor lists it
//! for every Chrome on the computer, as root (`olo_system::chrome`).
//! olo-chrome asks the first time it starts with no copy of Olo's own and
//! that one there (`chrome.use_installed`); this page changes the answer.

use std::path::{Path, PathBuf};

use crate::form::Ui;

pub fn ui(ui: &mut Ui) {
    use olo_xdg::chrome;
    let on_computer = chrome::runnable(PathBuf::from(chrome::SYSTEM)).is_some();
    // (Chosen, and removed since: Olo's own is started.)
    let installed = ui.s.chrome.use_installed && on_computer;
    let own = chrome::runnable(chrome::root().join("current/google-chrome")).is_some();
    ui.bbox("Chrome Olo Starts", |ui| {
        ui.radio("Olo’s own copy", !installed, |s| s.chrome.use_installed = false);
        ui.note(if own {
            "In your home folder. Olo updates it every day, and Olo Passwords works in it."
        } else {
            "Not downloaded yet: Chrome offers the download when it next starts. Olo updates it every day, and Olo Passwords works in it."
        });
        ui.enabled_if(on_computer, |ui| {
            ui.radio("The one installed on this computer", installed, |s| s.chrome.use_installed = true);
            ui.note(if !on_computer {
                "Google Chrome isn’t installed on this computer."
            } else if olo_system::chrome::listed(Path::new("/")).is_some() {
                "Google’s package, in /opt/google/chrome. Your system keeps it up to date, and Olo Passwords works in it."
            } else {
                "Google’s package, in /opt/google/chrome. Your system keeps it up to date. Olo Doctor can add Olo Passwords to it."
            });
        });
        if on_computer {
            ui.note("If Chrome is open, quit it to switch copies.");
        }
    });
}
