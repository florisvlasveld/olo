//! The speaker's own fonts for slides (Options ▸ Title Font and Text
//! Font): remembered, and used for every document that names none.

use std::path::PathBuf;

use olo_kit::store;
use olo_preview::{kit::slides::find_fonts, slides::Settings};
use olo_sync::Mutex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Own {
    /// None: as the text's.
    pub title_font: Option<String>,
    /// None: Olo's.
    pub body_font: Option<String>,
}

/// As they are now: the file is written a moment later.
static OWN: Mutex<Option<Own>> = Mutex::new(None);

fn path() -> PathBuf {
    olo_kit::config_dir().join("slides.json")
}

/// (Reads the file the first time, which is as a talk is opened, on its
/// worker.)
pub fn own() -> Own {
    OWN.lock().unwrap().get_or_insert_with(|| store::load(&path()).unwrap_or_default()).clone()
}

pub fn choose(change: impl FnOnce(&mut Own)) {
    let mut own = own();
    change(&mut own);
    store::save(path(), &own);
    *OWN.lock().unwrap() = Some(own);
}

/// The fonts a document's slides are set in: those it names, or for one
/// that names none the speaker's own. Returns those this computer hasn't.
pub fn settle(of: &mut Settings) -> Vec<String> {
    if !of.names_fonts() {
        let own = own();
        (of.title_font, of.body_font) = (own.title_font, own.body_font);
    }
    find_fonts(of)
}
