//! Google Chrome installed for the whole computer (Google's package, in
//! /opt/google/chrome) and Olo Passwords in it. Chrome takes an
//! extension from outside its Web Store only where a folder root owns
//! lists it: its install folder's `extensions`, or [`LISTINGS`] (where
//! Fedora's GNOME and KDE integration packages list theirs). Olo's own
//! copy of Chrome is in the home folder, so olo-chrome lists Olo
//! Passwords in its install folder itself. For the installed Chrome,
//! olo-chrome packs it in the home folder and says so
//! ([`FOR_INSTALLED`]), and Olo Doctor, as root, copies it to
//! [`PASSWORDS_CRX`] and lists it in [`LISTINGS`]: once, and again for
//! each new version of the extension. Every Chrome on the computer reads
//! that folder: Olo's own copy too, and every account's.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Google's package's launcher script.
pub const INSTALLED: &str = "/opt/google/chrome/google-chrome";
/// Root's listings of extensions for every Chrome on the computer.
pub const LISTINGS: &str = "/usr/share/google-chrome/extensions";
/// Root's copy of Olo Passwords, packed, which Olo Doctor lists in
/// [`LISTINGS`].
pub const PASSWORDS_CRX: &str = "/usr/local/share/olo/chrome/olo-passwords.crx";
/// In Olo's Chrome folder (`~/.local/share/olo/chrome`): the extension
/// packed beside it (`olo-passwords.crx`) for the installed Chrome, a
/// [`Packed`]. olo-chrome writes it at each start of the installed Chrome
/// and removes it at a start of Olo's own; Olo Doctor offers to list
/// what it says.
pub const FOR_INSTALLED: &str = "installed-chrome.json";

/// Olo Passwords packed: Chrome's id for it (from the key it's signed
/// with) and its version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Packed {
    pub id: String,
    pub version: String,
}

/// Olo Passwords as listed for every Chrome on the computer under `fs`
/// ("/"): a listing in [`LISTINGS`] of root's copy, with that copy there.
pub fn listed(fs: &Path) -> Option<Packed> {
    let at = |p: &str| fs.join(p.trim_start_matches('/'));
    if !at(PASSWORDS_CRX).is_file() {
        return None;
    }
    let mut found: Vec<Packed> = std::fs::read_dir(at(LISTINGS))
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            let listing: serde_json::Value = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            if listing["external_crx"].as_str() != Some(PASSWORDS_CRX) {
                return None;
            }
            Some(Packed { id: id.to_owned(), version: listing["external_version"].as_str()?.to_owned() })
        })
        .collect();
    // (One, as Olo Doctor leaves it; the first by name if not.)
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found.into_iter().next()
}

/// The listing of root's copy at `version`, as Olo Doctor writes it in
/// [`LISTINGS`] (named for the extension's id).
pub fn listing(version: &str) -> String {
    let listing = serde_json::json!({ "external_crx": PASSWORDS_CRX, "external_version": version });
    serde_json::to_string_pretty(&listing).expect("JSON") + "\n"
}

/// Whether extension version `a` is newer than `than`, number by number
/// ("1.18.0" than "1.9.2").
pub fn newer(a: &str, than: &str) -> bool {
    let numbers = |v: &str| v.split('.').map(|n| n.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    numbers(a) > numbers(than)
}
