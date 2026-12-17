//! Chrome as an Olo program: its profiles start out with Olo's title
//! bar (Chrome's "Use system title bar and borders": Olo's yellow tab
//! and frame, no buttons of Chrome's own) and the system's colours
//! (Chrome's "GTK" theme, which Olo's GTK themes colour; see
//! `olo_theme::toolkit`).
//!
//! Only once a profile, so a choice made afterwards in Chrome's settings
//! stays: a `.olo-defaults` file in the profile marks it done. Only
//! while Chrome isn't running (it writes its preferences back on exit).
//! Where Olo Passwords works (Olo's own copy, and the Chrome installed on
//! the computer once Olo Doctor has listed Olo Passwords for it), Olo
//! turns Chrome's own password saving off, only where the profile has
//! no value. A Chrome without Olo Passwords clears those defaults where
//! the Preferences file still matches Olo's write.
//!
//! On an agent screen a profile starts ready to use: Chrome's first run
//! behind it (its terms of service window and welcome pages, which an
//! agent can't answer for and which stood in its way on each new
//! screen), opening on a new tab without offering to restore tabs. The
//! person's own first Chrome still shows them Google's terms.

use std::{
    fs::{File, Metadata},
    io::{self, Read as _, Write as _},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

const MARK: &str = ".olo-defaults";
const PASSWORD_DEFAULTS: &str = ".olo-password-defaults.json";
const CREDENTIALS: &str = "credentials_enable_service";
const PROFILE_MANAGER: &str = "password_manager_enabled";

/// Who last set up a profile's password saving. (`InstalledChrome`: a
/// Chrome without Olo Passwords, named for the installed one before
/// Olo Doctor lists Olo Passwords for it. The name is in profiles.)
#[derive(Deserialize, Serialize)]
enum PasswordDefaults {
    InstalledChrome,
    Olo { file: PreferencesStamp, credentials: bool, profile_manager: bool },
}

/// A Chrome write makes Olo's defaults indistinguishable from the
/// person's choices in that file.
#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct PreferencesStamp {
    device: u64,
    inode: u64,
    modified: (i64, i64),
    sha256: [u8; 32],
}

impl PreferencesStamp {
    fn of(metadata: &Metadata, bytes: &[u8]) -> Self {
        Self { device: metadata.dev(), inode: metadata.ino(), modified: (metadata.mtime(), metadata.mtime_nsec()), sha256: Sha256::digest(bytes).into() }
    }
}

/// Chrome's mark in a profile folder that its first run is over.
const FIRST_RUN: &str = "First Run";

/// Chrome's user data directory: `--user-data-dir`, else
/// `$CHROME_CONFIG_HOME` or `$XDG_CONFIG_HOME`/`~/.config`, then
/// `google-chrome`.
pub fn user_data_dir(args: &[String]) -> Option<PathBuf> {
    if let Some(dir) = args.iter().find_map(|a| a.strip_prefix("--user-data-dir=")) {
        return Some(PathBuf::from(dir));
    }
    let config = std::env::var_os("CHROME_CONFIG_HOME")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(config.join("google-chrome"))
}

/// Whether a Chrome has `dir` open (its `SingletonLock` is a symlink to
/// `host-pid`): one on this computer that still runs, or one on another
/// (a home folder shared between two), which can't be asked. A lock
/// left by a Chrome that was ended (a screen stopped: its Chrome is
/// killed with it and leaves the lock) is nobody's; taken for a running
/// Chrome, it kept a stopped screen's profile from ever being looked at
/// again (2026-11-26).
fn running(dir: &Path) -> bool {
    let Ok(lock) = std::fs::read_link(dir.join("SingletonLock")) else { return std::fs::symlink_metadata(dir.join("SingletonLock")).is_ok() };
    let here = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    match lock.to_str().and_then(|l| l.rsplit_once('-')) {
        Some((host, pid)) if host == here.trim() => pid.parse::<u32>().is_ok_and(|pid| Path::new(&format!("/proc/{pid}")).exists()),
        _ => true,
    }
}

/// The profiles in `dir` (from `Local State`; `Default` for a new one).
fn profiles(dir: &Path) -> Vec<PathBuf> {
    let state: Option<Value> = std::fs::read(dir.join("Local State")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let mut names: Vec<String> = state.as_ref().and_then(|s| s.pointer("/profile/info_cache")?.as_object().map(|m| m.keys().cloned().collect())).unwrap_or_default();
    if names.is_empty() {
        names.push("Default".into());
    }
    names.into_iter().filter(|n| !n.contains('/') && n != "..").map(|n| dir.join(n)).collect()
}

/// `value` put at `path` in `prefs` where nothing is set there: whether
/// it was.
fn set(prefs: &mut Value, path: &[&str], value: Value) -> bool {
    let (last, within) = path.split_last().expect("a path");
    let mut at = prefs;
    for key in within {
        let Some(obj) = at.as_object_mut() else { return false };
        at = obj.entry(*key).or_insert_with(|| json!({}));
    }
    let Some(obj) = at.as_object_mut() else { return false };
    if obj.contains_key(*last) {
        return false;
    }
    obj.insert((*last).into(), value);
    true
}

/// Set Olo's other defaults where the profile has no value.
fn with_defaults(mut prefs: Value, ready: bool) -> Value {
    if !prefs.is_object() {
        prefs = json!({});
    }
    set(&mut prefs, &["browser", "custom_chrome_frame"], json!(false));
    // (The New Tab page, Chrome's own default, said outright: a profile
    // that hasn't chosen offers "Continue where you left off".)
    if ready {
        set(&mut prefs, &["session", "restore_on_startup"], json!(5));
        // (A Google sign-in on a page is the page's alone: Chrome's own
        // "Sign in to Chrome?" took the keys meant for the page, an
        // agent's report, 2026-11-24. Chrome's "Allow Chrome sign-in".)
        signin_off(&mut prefs);
    }
    // A theme from the Chrome Web Store keeps its colours.
    if prefs.pointer("/extensions/theme/id").and_then(Value::as_str).is_none_or(str::is_empty) {
        set(&mut prefs, &["extensions", "theme", "system_theme"], json!(1));
    }
    prefs
}

/// Chrome's own sign-in turned off in `prefs`, where the profile hasn't
/// chosen: whether it changed anything. The setting is two: Chrome
/// starts with `signin.allowed` made what
/// `signin.allowed_on_next_startup` says, which is yes unless written.
/// `allowed` alone, as Olo first wrote it (2026-11-24, with no Chrome on
/// the dev server to try it against), was put back to yes by Chrome as
/// it started: a screen's Chrome 158 still offered "Sign in to Chrome?"
/// (seen 2026-11-26 on a host's own screen, the profile's file reading
/// `"allowed": true`).
fn signin_off(prefs: &mut Value) -> bool {
    let Some(prefs) = prefs.as_object_mut() else { return false };
    let signin = prefs.entry("signin").or_insert_with(|| json!({}));
    let Some(signin) = signin.as_object_mut() else { return false };
    if signin.contains_key("allowed_on_next_startup") {
        return false;
    }
    signin.insert("allowed_on_next_startup".into(), json!(false));
    signin.insert("allowed".into(), json!(false));
    true
}

/// Set up profiles before Chrome opens them. Agent Screens also skip
/// Chrome's first run and turn off browser sign-in. `passwords`: Olo
/// Passwords works in the Chrome that will open them (Olo's own copy, or
/// the installed Chrome once Olo Doctor has listed it), so Chrome's own
/// password saving is turned off.
pub fn apply(dir: &Path, ready: bool, passwords: bool) {
    if running(dir) {
        return;
    }
    if ready
        && !dir.join(FIRST_RUN).exists()
        && let Err(e) = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(dir.join(FIRST_RUN), b""))
    {
        eprintln!("olo-chrome: couldn't set up {}: {e}", dir.display());
    }
    for profile in profiles(dir) {
        if let Err(e) = apply_to(&profile, ready, passwords) {
            eprintln!("olo-chrome: couldn't set up {}: {e}", profile.display());
        }
    }
}

fn apply_to(profile: &Path, ready: bool, passwords: bool) -> io::Result<()> {
    use PasswordDefaults::{InstalledChrome, Olo};
    let first = !profile.join(MARK).exists();
    let record = profile.join(PASSWORD_DEFAULTS);
    let defaults = std::fs::read(&record).ok().and_then(|bytes| serde_json::from_slice::<PasswordDefaults>(&bytes).ok());
    let add = passwords && (first || matches!(defaults, Some(InstalledChrome)));
    let remove = !passwords && matches!(defaults, Some(Olo { .. }));
    if !(first || ready || add || remove) {
        return Ok(());
    }
    let path = profile.join("Preferences");
    let (mut prefs, stamp) = match File::open(&path) {
        Ok(mut file) => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            (serde_json::from_slice(&bytes)?, Some(PreferencesStamp::of(&file.metadata()?, &bytes)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && first => (json!({}), None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut changed = first;
    if first {
        prefs = with_defaults(prefs, ready);
    } else if ready {
        changed |= signin_off(&mut prefs);
    }

    let mut owned = None;
    let mut switch_record = first.then_some(InstalledChrome).filter(|_| !passwords);
    if add {
        let credentials = set(&mut prefs, &[CREDENTIALS], json!(false));
        let profile_manager = set(&mut prefs, &["profile", PROFILE_MANAGER], json!(false));
        if credentials || profile_manager {
            owned = Some((credentials, profile_manager));
            changed = true;
        }
    } else if let Some(Olo { file, credentials, profile_manager }) = &defaults
        && stamp.as_ref() == Some(file)
    {
        if remove {
            if *credentials && let Some(root) = prefs.as_object_mut() {
                root.remove(CREDENTIALS);
            }
            if *profile_manager && let Some(settings) = prefs.get_mut("profile").and_then(Value::as_object_mut) {
                settings.remove(PROFILE_MANAGER);
            }
            switch_record = Some(InstalledChrome);
            changed = true;
        } else if changed {
            // A write by Olo for the Agent Screen sign-in setting keeps
            // the proof for the password defaults in the same file.
            owned = Some((*credentials, *profile_manager));
        }
    }

    if changed {
        std::fs::create_dir_all(profile)?;
        let bytes = serde_json::to_vec(&prefs)?;
        let tmp = profile.join("Preferences.olo-tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        if let Some((credentials, profile_manager)) = owned {
            let file = PreferencesStamp::of(&file.metadata()?, &bytes);
            switch_record = Some(Olo { file, credentials, profile_manager });
        }
        std::fs::rename(&tmp, &path)?;
    }
    if let Some(next) = switch_record {
        let tmp = record.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&next)?)?;
        std::fs::rename(tmp, record)?;
    } else if (add || remove)
        && let Err(e) = std::fs::remove_file(&record)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    if first {
        std::fs::write(profile.join(MARK), b"Olo set this profile's defaults. Chrome's settings change them.\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_fill_only_gaps() {
        let p = with_defaults(json!({"browser": {"custom_chrome_frame": true}, "x": 1}), false);
        assert_eq!(p["browser"]["custom_chrome_frame"], json!(true));
        assert_eq!(p["extensions"]["theme"]["system_theme"], json!(1));
        assert_eq!(p["x"], json!(1));
        let themed = with_defaults(json!({"extensions": {"theme": {"id": "abc"}}}), false);
        assert!(themed["extensions"]["theme"].get("system_theme").is_none());
        assert_eq!(themed["browser"]["custom_chrome_frame"], json!(false));
    }

    /// An agent screen's profile starts with Chrome's own sign-in off; the
    /// person's own Chrome keeps it as Chrome has it.
    #[test]
    fn a_screens_profile_signs_nothing_in() {
        let new = with_defaults(json!({}), true);
        assert_eq!((&new["signin"]["allowed"], &new["signin"]["allowed_on_next_startup"]), (&json!(false), &json!(false)));
        assert!(with_defaults(json!({}), false).get("signin").is_none());
        // A profile Chrome has started once has `allowed` as Chrome put
        // it (yes), and nothing for the next start: both are turned off.
        let mut started = json!({"signin": {"allowed": true, "accounts_metadata_dict": {}}});
        assert!(signin_off(&mut started));
        assert_eq!(started["signin"], json!({"allowed": false, "allowed_on_next_startup": false, "accounts_metadata_dict": {}}));
        // One that has chosen (Chrome's "Allow Chrome sign-in", either
        // way) keeps its choice.
        let mut chosen = json!({"signin": {"allowed": true, "allowed_on_next_startup": true}});
        assert!(!signin_off(&mut chosen));
        assert_eq!(chosen["signin"]["allowed"], json!(true));
    }

    /// A lock left by a Chrome that has ended isn't a Chrome running;
    /// one of a process that runs is, and so is another computer's.
    #[test]
    fn a_lock_left_behind_is_nobodys() {
        let dir = std::env::temp_dir().join(format!("olo-chrome-prefs-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let here = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        let lock = |to: String| {
            let _ = std::fs::remove_file(dir.join("SingletonLock"));
            std::os::unix::fs::symlink(to, dir.join("SingletonLock")).unwrap();
        };
        assert!(!running(&dir), "no lock");
        lock(format!("{}-{}", here.trim(), std::process::id()));
        assert!(running(&dir), "this process runs");
        // (A process number above any the kernel gives out.)
        lock(format!("{}-4194999", here.trim()));
        assert!(!running(&dir), "a process that has ended");
        lock("another-computer-1234".into());
        assert!(running(&dir), "another computer's can't be asked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A screen's profile set up before (marked) has sign-in turned off
    /// at its next start, and nothing else of it touched; the person's
    /// own Chrome's profile is left as it is.
    #[test]
    fn a_marked_screens_profile_has_sign_in_turned_off_once_more() {
        let dir = std::env::temp_dir().join(format!("olo-chrome-prefs-marked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let profile = dir.join("Default");
        std::fs::create_dir_all(&profile).unwrap();
        let before = json!({"signin": {"allowed": true}, "browser": {"custom_chrome_frame": true}});
        std::fs::write(profile.join("Preferences"), before.to_string()).unwrap();
        std::fs::write(profile.join(MARK), "").unwrap();
        apply(&dir, false, true);
        assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(profile.join("Preferences")).unwrap()).unwrap(), before);
        apply(&dir, true, true);
        let after: Value = serde_json::from_slice(&std::fs::read(profile.join("Preferences")).unwrap()).unwrap();
        assert_eq!(after, json!({"signin": {"allowed": false, "allowed_on_next_startup": false}, "browser": {"custom_chrome_frame": true}}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_chrome_restores_only_the_password_defaults_olo_set() {
        for first_is_olo in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let profile = dir.path().join("Default");
            let file = profile.join("Preferences");
            let read = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
            std::fs::create_dir(&profile).unwrap();
            std::fs::write(&file, r#"{"profile":{"password_manager_enabled":true}}"#).unwrap();

            for own in [first_is_olo, !first_is_olo, first_is_olo] {
                apply(dir.path(), false, own);
                let p = read();
                assert_eq!(p["browser"]["custom_chrome_frame"], json!(false));
                assert_eq!(p.get(CREDENTIALS), if own { Some(&Value::Bool(false)) } else { None });
                assert_eq!(p["profile"][PROFILE_MANAGER], json!(true), "the person's choice must survive either copy");
            }
        }
    }

    #[test]
    fn a_rewritten_profile_keeps_its_password_choices() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("Default");
        apply(dir.path(), false, true);
        let file = profile.join("Preferences");
        let before: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(before[CREDENTIALS], json!(false));
        let next = file.with_extension("chrome");
        let mut chosen = before;
        chosen["profile"][PROFILE_MANAGER] = json!(true);
        let bytes = serde_json::to_vec(&chosen).unwrap();
        std::fs::write(&next, &bytes).unwrap();
        std::fs::rename(&next, &file).unwrap();

        apply(dir.path(), false, false);
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        apply(dir.path(), false, true);
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }

    #[test]
    fn profiles_are_set_up_once() {
        let dir = std::env::temp_dir().join(format!("olo-chrome-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        apply(&dir, false, true);
        let file = dir.join("Default/Preferences");
        let p: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(p["browser"]["custom_chrome_frame"], json!(false));
        // The person's own first run is still Chrome's.
        assert!(!dir.join(FIRST_RUN).exists() && p.get("session").is_none());
        // A later choice in Chrome stays.
        std::fs::write(&file, r#"{"browser":{"custom_chrome_frame":true}}"#).unwrap();
        apply(&dir, false, true);
        assert!(std::fs::read_to_string(&file).unwrap().contains("true"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_screens_profile_starts_ready() {
        let dir = std::env::temp_dir().join(format!("olo-chrome-ready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        apply(&dir, true, true);
        assert!(dir.join(FIRST_RUN).exists(), "past Chrome's first run (its terms window)");
        let p: Value = serde_json::from_slice(&std::fs::read(dir.join("Default/Preferences")).unwrap()).unwrap();
        assert_eq!(p["session"]["restore_on_startup"], json!(5));
        // One set up before (marked done) gets past first run too.
        let _ = std::fs::remove_file(dir.join(FIRST_RUN));
        apply(&dir, true, true);
        assert!(dir.join(FIRST_RUN).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
