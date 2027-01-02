//! A talk under way on a display (Viewer's Present): said in
//! `$XDG_RUNTIME_DIR/olo-state/presenting-<display>.json` while it runs,
//! one a display (an Agent Screen's and the person's apart), for what
//! gives way to it: notifications count the screen as shared, and the
//! built-in display isn't dimmed when the presence sensor sees the
//! speaker look at the room. The screen still locks when they walk away.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::recording::this_display;

/// The talk on a display.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Presenting {
    pub pid: u32,
    /// When that process started ([`crate::program::started`]): another
    /// may have its number once it has ended.
    pub start: u64,
    /// The file presented, as its window names it.
    pub title: String,
}

/// Where the talk on `display` is said.
pub fn path_for(display: &str) -> PathBuf {
    crate::runtime::state_dir().join(format!("presenting-{display}.json"))
}

/// The talk on `display`, if one is under way: the process that said so
/// is still there.
pub fn on(display: &str) -> Option<Presenting> {
    let p: Presenting = serde_json::from_slice(&std::fs::read(path_for(display)).ok()?).ok()?;
    let there = crate::program::started(i32::try_from(p.pid).ok()?).ok()? == Some(p.start);
    there.then_some(p)
}

/// The talk on this program's display.
pub fn now() -> Option<Presenting> {
    on(&this_display())
}

/// Says that this program presents `title` on its display.
pub fn begin(title: &str) -> std::io::Result<()> {
    let pid = std::process::id();
    let start = i32::try_from(pid).ok().and_then(|pid| crate::program::started(pid).ok().flatten()).unwrap_or(0);
    let path = path_for(&this_display());
    std::fs::create_dir_all(crate::runtime::state_dir())?;
    let new = path.with_extension(format!("{pid}.new"));
    std::fs::write(&new, serde_json::to_vec(&Presenting { pid, start, title: title.to_owned() })?)?;
    std::fs::rename(new, path)
}

/// Says that this program's talk is over (another's is left alone).
pub fn end() {
    let display = this_display();
    if on(&display).is_none_or(|p| p.pid == std::process::id()) {
        let _ = std::fs::remove_file(path_for(&display));
    }
}
