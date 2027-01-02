//! `olo-airplay`: AirPlay receivers and Chromecasts from the command
//! line, for people and agents. It prints and ends; it never opens a
//! window.
//!
//!   olo-airplay list [--json] [--wait SECONDS]
//!       the receivers on the networks this computer is on (asked by
//!       mDNS, for SECONDS, 2 if not said): each one's name, what it is,
//!       what it takes, and whether it's paired with
//!   olo-airplay pair NAME [--code CODE] [--at HOST:PORT]
//!       pair with a receiver: it shows a code on its screen, which is
//!       typed here (or given with --code); once for each receiver. A
//!       Chromecast has no code: it's added, which puts it in the menus
//!   olo-airplay check NAME [--at HOST:PORT]
//!       whether a receiver paired with still knows this computer (a
//!       Chromecast: whether it answers)
//!   olo-airplay play NAME FILE|ADDRESS [--from TIME] [--json] [--trace] [--notify] [--at HOST:PORT]
//!   olo-airplay play --on NAME FILE|ADDRESS …
//!       play a film (or sound) on a receiver paired with, or on any
//!       Chromecast: a file here, which it fetches from this computer
//!       while it plays, or something on the web (http, https). It says
//!       how the play goes and ends when the film does; Ctrl-C stops it
//!       there. --from
//!       begins at a place (seconds, or 1:02:03); --json says it as a
//!       line of JSON for each change; --trace says each step and what
//!       the receiver answered (for finding out why one won't play);
//!       --notify tells the person in a notification if it couldn't be
//!       played (what an app's "Play On" asks for); --on names the
//!       receiver as a menu does (below)
//!   olo-airplay show NAME [--window ID | --display NAME | --workspace N [--display NAME] | --screen NAME] [--title TEXT]
//!                   [--no-sound] [--fps N] [--encoder auto|vaapi|nvidia|cpu] [--lead MS]
//!                   [--json] [--trace] [--notify] [--at HOST:PORT]
//!   olo-airplay show --on NAME …
//!       show a screen on a receiver paired with, or on any Chromecast,
//!       live, a few dozen milliseconds behind (a Chromecast, 400; one
//!       from before AirPlay 2, about four seconds): a
//!       display (the first, or --display NAME), a window (--window ID,
//!       as Olo numbers windows), a workspace
//!       (--workspace N, from 1, of the first display or --display's:
//!       its windows as they are, though the display shows another) or
//!       an agent screen (--screen NAME), with its sound, which plays
//!       on the receiver and not here: a window's app's, an agent
//!       screen's programs', a display's or a workspace's the computer's
//!       (--no-sound: without). --title names it where Deskbar and the
//!       person see it; --lead how far behind the receiver shows it.
//!       Ctrl-C stops it
//!   olo-airplay playing [--json]
//!       the films playing and the screens shown: what, where, and how
//!       far along
//!   olo-airplay stop [NAME] | pause [NAME] | resume [NAME]
//!       stop, pause or go on with what plays on a receiver (on every
//!       one, with no name; --pid N: the one play of that process,
//!       as `playing --json` numbers them)
//!   olo-airplay paired
//!       the receivers paired with
//!   olo-airplay unpair NAME
//!       forget a pairing here (the receiver keeps its side until this
//!       computer is removed there)
//!
//! NAME is a receiver's name or the start of it, in any case, or its id
//! as `list --json` has it. After --on it's what a menu has: the id of one
//! paired with or added, or all of its name where it's kept without an id
//! (a Chromecast's after `cast:`), and it means that one or none. --id
//! after that says which one, where more than one that answers has the
//! name. --at says where it is instead of asking the network (one on
//! another network): HOST:PORT, older:HOST:PORT for an AirPlay receiver from
//! before AirPlay 2, or cast:HOST for a Chromecast. Whatever follows --on
//! is then only what it's called.

use std::{
    io::{BufRead as _, Write as _},
    net::{SocketAddr, ToSocketAddrs as _},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use olo_airplay::{
    Kind, Pairing, Receiver, Speaks, cast, kept,
    kept::{Kept, Proof},
    legible, older, our_name,
    pairing::Error,
    play::{Now, Options, Play, State, Trace, What},
};
use olo_protocol::airplay::{self, Playing};

mod show;
mod sound;

const USAGE: &str = "usage: olo-airplay list [--json] [--wait SECONDS]
       olo-airplay pair NAME [--code CODE] [--at HOST:PORT]
       olo-airplay check NAME [--at HOST:PORT]
       olo-airplay play NAME FILE|ADDRESS [--from TIME] [--json] [--trace] [--notify] [--at HOST:PORT]
       olo-airplay show NAME [--window ID | --display NAME | --workspace N [--display NAME] | --screen NAME] [--title TEXT] [--no-sound] [--fps N] [--encoder auto|nvidia|cpu] [--lead MS] [--json] [--trace] [--notify] [--at HOST:PORT]
       olo-airplay playing [--json]
       olo-airplay stop [NAME] | pause [NAME] | resume [NAME]
       olo-airplay paired
       olo-airplay unpair NAME
  list     the AirPlay receivers and Chromecasts on the network: name, kind, what each takes
  pair     pair with one: the code it shows on its screen is typed here, once (a Chromecast has none, and is only added)
  check    whether one paired with still knows this computer
  play     play a film on one: a file here or an address on the web; Ctrl-C stops it
  show     show a display, a workspace, a window or an agent screen on one, live, with sound; Ctrl-C stops it
  playing  the films playing and screens shown; stop, pause and resume act on them
  paired   the receivers paired with
  unpair   forget a pairing here
  --at takes cast:HOST for a Chromecast, and older:HOST:PORT for an AirPlay receiver from before AirPlay 2";

/// How long a receiver is waited on to answer.
const WAIT: Duration = Duration::from_secs(8);

fn main() -> ExitCode {
    olo_crash::install();
    let Some((args, film)) = command_line() else {
        eprintln!("olo-airplay: only a local film path can contain non-UTF-8 bytes");
        return ExitCode::from(2);
    };
    let done = match args.first().map(String::as_str) {
        // (Which receiver is meant isn't passed over by what can't tell.)
        Some(c) if !matches!(c, "play" | "show") && args.iter().any(|a| a == "--id") => Err(USAGE.into()),
        Some("list") => list(&args[1..]),
        Some("pair") => pair(&args[1..]),
        Some("check") => check(&args[1..]),
        Some("play") => play(&args[1..], film.as_deref(), tell),
        Some("show") => show::show(&args[1..], tell),
        Some("playing") => playing(&args[1..]),
        Some("stop") => tell_plays(&args[1..], libc::SIGTERM),
        Some("pause") => tell_plays(&args[1..], libc::SIGUSR1),
        Some("resume") => tell_plays(&args[1..], libc::SIGUSR2),
        Some("paired") => kept_here().map(|all| {
            if all.is_empty() {
                println!("No receiver is paired with.");
            }
            for k in all {
                println!("{}  ({}{})", k.name, if k.speaks == Speaks::Cast { "Chromecast, " } else { "" }, legible(&k.device_id));
            }
        }),
        Some("unpair") => name_in(&args[1..]).ok_or_else(|| USAGE.to_owned()).and_then(|which| unpair(&which)),
        _ => {
            println!("{USAGE}");
            return if args.is_empty() || args[0] == "--help" || args[0] == "-h" { ExitCode::SUCCESS } else { ExitCode::from(2) };
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("olo-airplay: {why}");
            ExitCode::FAILURE
        }
    }
}

/// Keep a local film's original bytes for opening it. Its display name
/// can contain replacement characters, but a receiver or option cannot
/// safely be selected by a replacement name.
fn command_line() -> Option<(Vec<String>, Option<PathBuf>)> {
    let mut args = Vec::new();
    let mut film = None;
    for word in std::env::args_os().skip(1) {
        match word.into_string() {
            Ok(text) => args.push(text),
            Err(raw) if film.is_none() => {
                film = Some((args.len(), PathBuf::from(&raw)));
                args.push(raw.to_string_lossy().into_owned());
            }
            Err(_) => return None,
        }
    }
    let Some((index, path)) = film else { return Some((args, None)) };
    let (command, rest) = args.split_first()?;
    if command != "play" || args[index].starts_with("http://") || args[index].starts_with("https://") {
        return None;
    }
    let mut words = positions(rest).filter(|&(i, _)| !rest[i].starts_with("--")).map(|(i, _)| i + 1);
    // With --on, the file is the only positional argument. Otherwise
    // the receiver's name comes first and the file comes last.
    let (first, last) = (words.next()?, words.last());
    let is_film = if flag(rest, "--on") { first == index && last.is_none() } else { last == Some(index) };
    if !is_film {
        return None;
    }
    Some((args, Some(path)))
}

/// A missing receiver option value leaves the next flag visible.
/// A window title can contain any text, including "--notify".
fn positions(args: &[String]) -> impl Iterator<Item = (usize, Option<&str>)> {
    let mut rest = args.iter().map(String::as_str).enumerate().peekable();
    std::iter::from_fn(move || {
        let (index, word) = rest.next()?;
        let missing = matches!(word, "--at" | "--on" | "--id") && rest.peek().is_some_and(|(_, next)| next.starts_with("--"));
        let value = if takes_value(word) && !missing { rest.next().map(|(_, value)| value) } else { None };
        Some((index, value))
    })
}

fn arguments(args: &[String]) -> impl Iterator<Item = (&str, Option<&str>)> {
    positions(args).map(move |(i, value)| (args[i].as_str(), value))
}

fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    arguments(args).find(|(word, _)| *word == name)?.1
}

fn flag(args: &[String], name: &str) -> bool {
    arguments(args).any(|(word, _)| word == name)
}

/// The receivers kept here. A list that can't be read is an error, never
/// an empty one: what's meant for a receiver in it could go to another.
fn kept_here() -> Result<Vec<Kept>, String> {
    kept::written().map_err(|e| format!("the pairings couldn't be read: {e}"))
}

/// More than one kept here that `which` could be.
fn which_one(which: &str, many: &[Kept]) -> String {
    if many.iter().all(|k| k.device_id.eq_ignore_ascii_case(which)) {
        return "more than one saved receiver has that ID. Use a unique receiver name".into();
    }
    let ids: Vec<String> = many.iter().map(|k| legible(&airplay::key_of(k.speaks, &k.device_id, &k.name))).collect();
    format!("more than one receiver kept here is called {which}: say which by its id, {}", ids.join(" or "))
}

fn unpair(which: &str) -> Result<(), String> {
    let named = kept::among(kept_here()?, which);
    let one = match named.as_slice() {
        [] => return Err(format!("no pairing with {which}")),
        [one] => one,
        many => return Err(which_one(which, many)),
    };
    if !kept::forget_selected(which, one).map_err(|e| format!("the pairings couldn't be written: {e}"))? {
        return Err("the saved pairings changed. Check them with olo-airplay paired and try again".into());
    }
    match one.speaks {
        Speaks::Cast => println!("Forgotten here."),
        Speaks::AirPlay => println!("Forgotten here. {} keeps its side until this computer is removed there.", one.name),
    }
    Ok(())
}

/// What isn't an option or its value.
fn words_in(args: &[String]) -> Vec<&str> {
    arguments(args).map(|(word, _)| word).filter(|word| !word.starts_with("--")).collect()
}

/// Whether what follows an option is its value.
fn takes_value(option: &str) -> bool {
    matches!(option, "--code" | "--at" | "--wait" | "--from" | "--pid" | "--on" | "--id" | "--window" | "--display" | "--workspace" | "--screen" | "--title" | "--fps" | "--encoder" | "--lead")
}

/// Only a menu key can be narrowed by id. An empty id selects a
/// receiver that announces none. An address gives us no id to check.
#[derive(Default)]
struct Target<'a> {
    on: Option<&'a str>,
    at: Option<&'a str>,
    id: Option<&'a str>,
}

fn target(args: &[String]) -> Result<Target<'_>, String> {
    let mut target = Target::default();
    for (word, value) in arguments(args) {
        let field = match word {
            "--on" => &mut target.on,
            "--at" => &mut target.at,
            "--id" => &mut target.id,
            _ => continue,
        };
        let value = value.ok_or(USAGE)?;
        if field.is_some() || value.starts_with("--") || (word != "--id" && value.trim().is_empty()) {
            return Err(USAGE.into());
        }
        *field = Some(value);
    }
    if target.id.is_some() && (target.on.is_none() || target.at.is_some()) {
        return Err(USAGE.into());
    }
    Ok(target)
}

/// The receiver's name: the words that aren't options.
fn name_in(args: &[String]) -> Option<String> {
    let words = words_in(args);
    (!words.is_empty()).then(|| words.join(" "))
}

fn list(args: &[String]) -> Result<(), String> {
    let json = flag(args, "--json");
    let wait = option(args, "--wait").and_then(|s| s.parse::<f64>().ok()).filter(|s| *s > 0.0 && *s <= 30.0).unwrap_or(2.0);
    let found = olo_airplay::receivers(Duration::from_secs_f64(wait)).map_err(|e| format!("the network couldn't be asked: {e}"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&found).unwrap_or_else(|_| "[]".into()));
        return Ok(());
    }
    if found.is_empty() {
        println!("No AirPlay receiver or Chromecast answered.");
        return Ok(());
    }
    let width = found.iter().map(|r| r.name.chars().count()).max().unwrap_or(0);
    for r in &found {
        println!("{:width$}  {:<11} {}", r.name, kind(r), takes(r));
    }
    Ok(())
}

fn kind(r: &Receiver) -> &'static str {
    match r.kind {
        Kind::AppleTv => "Apple TV",
        Kind::Mac => "Mac",
        Kind::Speaker => "speaker",
        Kind::Television => "television",
        Kind::Chromecast => "Chromecast",
    }
}

/// What a receiver takes, in words.
fn takes(r: &Receiver) -> String {
    let mut what: Vec<&str> = [(r.plays_video, "video"), (r.shows_screens, "screens"), (r.plays_sound, "sound")].into_iter().filter(|(yes, _)| *yes).map(|(_, w)| w).collect();
    if what.is_empty() {
        what.push("nothing it says");
    }
    let pairing = match (kept::of(r.speaks, &r.device_id, &r.name).is_some(), r.asks_to_pair) {
        (true, _) if r.speaks == Speaks::Cast => "; added",
        (true, _) => "; paired",
        (false, true) if r.older => "; an older AirPlay; pairs first",
        (false, false) if r.older => "; an older AirPlay",
        (false, true) => "; pairs first",
        (false, false) => "",
    };
    format!("{}{pairing}", what.join(", "))
}

/// The receiver a command is for.
struct Found {
    at: SocketAddr,
    device_id: String,
    name: String,
    speaks: Speaks,
    /// It says it has no screen.
    blind: bool,
    /// What it announced it takes, and the AirPlay it runs (none known
    /// for one given by --at: it says in its answers).
    features: u64,
    version: String,
    /// It's from before AirPlay 2, and paired with that way
    /// (`Receiver::older`; by --at, as given).
    older: bool,
    /// As it's kept here.
    kept: Option<Kept>,
}

impl Found {
    /// What a play on it says it is (`Playing::receiver_id`).
    fn says(&self, target: &Target<'_>) -> String {
        if self.device_id.is_empty() { target.at.unwrap_or_default().to_owned() } else { self.device_id.clone() }
    }
}

/// The receiver a command is for: where it is, its id and its name. By
/// --at, as given (its name the one typed); else the one on the network
/// that `name` names, as a menu does (--on, [`menus`]) or typed
/// ([`typed`]). (Those kept here are read once: all of what this decides
/// is by one list.)
fn find(name: &str, target: &Target<'_>, pairing: bool) -> Result<Found, String> {
    let mut all = kept_here()?;
    // A name saved for use by address still rules out a different
    // receiver answering to that name or its prefix in typed().
    if let Some(at) = target.at {
        if !at.starts_with("older:") {
            all.retain(|k| !k.address_only());
        }
        let (speaks, host) = at.strip_prefix("cast:").map_or((Speaks::AirPlay, at), |host| (Speaks::Cast, host));
        let (older, host) = host.strip_prefix("older:").map_or((false, host), |host| (true, host));
        let mut addrs = host.to_socket_addrs().ok();
        // (A Chromecast's port is nearly always the one.)
        if speaks == Speaks::Cast && addrs.is_none() {
            addrs = (host.trim_matches(['[', ']']), cast::PORT).to_socket_addrs().ok();
        }
        let addr = addrs.and_then(|mut a| a.next()).ok_or_else(|| format!("{at} isn't an address (HOST:PORT, older:HOST:PORT or cast:HOST)"))?;
        // The person chose the address. Use the name to find a single
        // pairing. Only a receiver that gave a key can prove its identity.
        let meant: Vec<Kept> = kept::among(all, name).into_iter().filter(|k| k.speaks == speaks && speaks.is_airplay() && !pairing).collect();
        if meant.len() > 1 {
            return Err(which_one(name, &meant));
        }
        let kept = meant.into_iter().next();
        // (One that can't prove it isn't said to be the one kept.)
        let device_id = kept.as_ref().filter(|k| k.proves()).map(|k| k.device_id.clone()).unwrap_or_default();
        return Ok(Found { at: addr, device_id, name: name.to_owned(), speaks, blind: false, features: 0, version: String::new(), older, kept });
    }
    let (r, kept) = if let Some(key) = target.on { menus(&all, key, target.id).map(|(r, kept)| (r, Some(kept)))? } else { typed(&all, name, pairing)? };
    let at = r.at().ok_or_else(|| format!("{} didn't say where it is", r.name))?;
    Ok(Found { at, blind: r.speaks == Speaks::Cast && !r.shows_screens, device_id: r.device_id, name: r.name, speaks: r.speaks, features: r.features, version: r.version, older: r.older, kept })
}

/// The receivers that answer.
fn there() -> Result<Vec<Receiver>, String> {
    olo_airplay::receivers(Duration::from_secs(2)).map_err(|e| format!("the network couldn't be asked: {e}"))
}

/// The receiver a menu names by its key (`airplay::key_of`), and as it's
/// kept: the one that's kept under that key now, if it answers. A menu can
/// be open while its receiver is forgotten, or is added again and kept by
/// its id and not its name. Its key then names none, whoever answers to it.
/// `id`: which one it is, of those that a name can be.
fn menus(all: &[Kept], key: &str, id: Option<&str>) -> Result<(Receiver, Kept), String> {
    let found = there()?;
    let by_id = |k: &Kept, r: &Receiver| k.speaks == r.speaks && !k.device_id.is_empty() && k.device_id.eq_ignore_ascii_case(&r.device_id);
    let meant = kept::under(all, key);
    if let Some(k) = meant {
        // (Kept by its name alone, it's none that's kept by its id.)
        let by_name = |r: &Receiver| k.device_id.is_empty() && k.speaks == r.speaks && k.name == r.name && !all.iter().any(|k| by_id(k, r));
        let mut these = found.iter().filter(|r| (by_id(k, r) || by_name(r)) && id.is_none_or(|id| r.device_id.eq_ignore_ascii_case(id)));
        match (these.next(), these.next()) {
            (Some(r), None) => return Ok((r.clone(), k.clone())),
            (Some(_), Some(_)) => return Err(several(&k.name)),
            (None, _) => {}
        }
    }
    let (name, cast) = (called(all, key), key.starts_with(airplay::CAST_NAME));
    let its = |r: &Receiver| !cast && meant.is_none() && r.device_id.eq_ignore_ascii_case(key);
    Err(match found.iter().find(|r| its(r) || (r.name == name && (!cast || r.speaks == Speaks::Cast))) {
        None => silent(&name),
        Some(r) if meant.is_none() && (its(r) || r.speaks.is_airplay()) && kept::known(all.to_vec(), r.speaks, &r.device_id, &r.name).is_none() => unpaired(&r.name),
        Some(r) => another(&name, r),
    })
}

/// What's said where one that's meant didn't answer.
fn silent(name: &str) -> String {
    format!("{name} didn't answer: is it on, and on this network? (olo-airplay list says who is)")
}

/// The same where another did, `r`, that could be taken for it.
fn another(meant: &str, r: &Receiver) -> String {
    let kind = if r.speaks == Speaks::Cast { "a Chromecast" } else { "an AirPlay receiver" };
    let that = if meant == r.name { "of that name".to_owned() } else { format!("called {}", r.name) };
    let id = if r.device_id.is_empty() { String::new() } else { format!(": its id, {}, names it", legible(&r.device_id)) };
    format!("{meant} didn't answer: is it on, and on this network? ({kind} {that} did{id})")
}

fn several(name: &str) -> String {
    format!("more than one receiver is called {name}: say more of its name")
}

fn unpaired(name: &str) -> String {
    format!("{name} isn't paired with (olo-airplay pair)")
}

/// The receiver that `name` names as a person types it ([`answered`]), and
/// as it's kept here, if it is.
fn typed(all: &[Kept], name: &str, pairing: bool) -> Result<(Receiver, Option<Kept>), String> {
    // Those kept that are called this, whole.
    let whole = kept::among(all.to_vec(), name);
    let (r, by) = answered(all, name)?;
    // One that's kept here was named and didn't answer, and this is
    // another (a television's other half, a neighbour's): what's meant
    // for the one doesn't go to the other. Nor to another that's kept,
    // where a whole name was given: "Den" isn't "Den Upstairs". (To pair
    // with it is to mean it.)
    let kept = kept::known(all.to_vec(), r.speaks, &r.device_id, &r.name);
    let (named, known) = match by {
        By::Id => (vec![], true),
        // (Typed as neither is spelled: "DEN", of "Den" and "den".)
        _ if !pairing && whole.iter().any(|k| k.name != whole[0].name) => return Err(which_one(name, &whole)),
        _ if !whole.is_empty() => {
            let known = kept.as_ref().is_some_and(|k| whole.contains(k));
            (whole, known)
        }
        By::Name => (vec![], true),
        By::Beginning => (kept::beginning(all.to_vec(), name), kept.is_some()),
    };
    if !pairing
        && !known
        && let Some(meant) = named.first()
    {
        return Err(another(&meant.name, &r));
    }
    Ok((r, kept))
}

/// What of a receiver was named.
enum By {
    Id,
    Name,
    /// Only the beginning of its name.
    Beginning,
}

/// The receiver on the network whose id is `name`, or whose name it is in
/// any case or alone begins with it, and which of these named it.
/// `cast:NAME` is a Chromecast by all of its name, never by an id. `all`:
/// those kept here.
fn answered(all: &[Kept], name: &str) -> Result<(Receiver, By), String> {
    let mut found = there()?;
    let cast = name.strip_prefix(airplay::CAST_NAME).inspect(|_| found.retain(|r| r.speaks == Speaks::Cast));
    // (What it's called, for saying so: one may be named by its id.)
    let called = kept::among(all.to_vec(), name).first().map_or_else(|| cast.unwrap_or(name).to_owned(), |k| k.name.clone());
    let name = cast.unwrap_or(name);
    let wanted = name.to_lowercase();
    // (By its id, else by its name. The id of one that's kept is that
    // one's as it's kept: a Chromecast that says it has an AirPlay
    // receiver's, which would have to prove it, isn't it.)
    let speaks = all.iter().find(|k| !k.device_id.is_empty() && k.device_id.eq_ignore_ascii_case(name)).map(|k| k.speaks);
    let by_id: Vec<&Receiver> = found.iter().filter(|r| cast.is_none() && !r.device_id.is_empty() && r.device_id.to_lowercase() == wanted && speaks.is_none_or(|s| s == r.speaks)).collect();
    let mut exact: Vec<&Receiver> = found.iter().filter(|r| r.name.to_lowercase() == wanted).collect();
    if exact.iter().any(|r| r.name == name) {
        exact.retain(|r| r.name == name);
    }
    let begins: Vec<&Receiver> = found.iter().filter(|r| cast.is_none() && r.name.to_lowercase().starts_with(&wanted)).collect();
    // (A television that is both answers twice to one name: the one
    // paired with or added is meant.)
    let is_kept = |r: &Receiver| kept::known(all.to_vec(), r.speaks, &r.device_id, &r.name).is_some();
    let meant = |named: &[&Receiver]| match named {
        [a, b] if a.speaks != b.speaks && a.name == b.name => match (is_kept(a), is_kept(b)) {
            (true, false) => vec![(*a).clone()],
            (false, true) => vec![(*b).clone()],
            _ => named.iter().map(|r| (*r).clone()).collect(),
        },
        _ => named.iter().map(|r| (*r).clone()).collect::<Vec<_>>(),
    };
    let (exact, begins) = (meant(&exact), meant(&begins));
    let r = match (by_id.as_slice(), exact.as_slice(), begins.as_slice()) {
        ([one], ..) => {
            // A discovered ID must not take the name reserved for an address-only pairing.
            if let Some(saved) = all.iter().find(|k| k.address_only() && k.name.to_lowercase().starts_with(&wanted)) {
                return Err(format!("{} is paired by address. Use --at older:HOST:PORT to reach it.", saved.name));
            }
            return Ok(((*one).clone(), By::Id));
        }
        ([], [one], _) | ([], [], [one]) => one.clone(),
        ([], [a, b], _) | ([], [], [a, b]) if a.speaks != b.speaks && a.name == b.name => {
            let (airplay, cast) = if a.speaks == Speaks::AirPlay { (a, b) } else { (b, a) };
            return Err(format!("{} takes AirPlay and is a Chromecast too: say which by its id, {} or {}", a.name, legible(&airplay.device_id), legible(&cast.device_id)));
        }
        ([], [], []) => return Err(silent(&called)),
        _ => return Err(several(name)),
    };
    let by = if r.name.to_lowercase() == wanted { By::Name } else { By::Beginning };
    Ok((r, by))
}

/// What the receiver that a menu names by `key` is called, for saying so.
/// `all`: those kept here.
fn called(all: &[Kept], key: &str) -> String {
    kept::under(all, key).map_or_else(|| key.strip_prefix(airplay::CAST_NAME).unwrap_or(key).to_owned(), |k| k.name.clone())
}

/// What proves this computer to an AirPlay receiver paired with; None: a
/// Chromecast, which asks for nothing.
fn proof(found: &Found) -> Result<Option<Proof>, String> {
    if found.speaks == Speaks::Cast {
        return Ok(None);
    }
    paired_as(found)?.proof().map(Some).ok_or_else(|| "its pairing here can't be read: pair with it again".into())
}

/// The pairing with it that's kept here.
fn paired_as(found: &Found) -> Result<&Kept, String> {
    found.kept.as_ref().ok_or_else(|| unpaired(&found.name))
}

fn said(e: Error) -> String {
    e.to_string()
}

fn pair(args: &[String]) -> Result<(), String> {
    let name = name_in(args).ok_or(USAGE)?;
    let target = target(args)?;
    let Found { at, device_id, name, speaks, older, .. } = find(&name, &target, true)?;
    if speaks == Speaks::Cast {
        // (That it's there, and speaks Cast: nothing else is to be proved.)
        cast::check(at, WAIT).map_err(|e| e.to_string())?;
        kept::keep(Kept { device_id, name: name.clone(), credentials: String::new(), speaks }).map_err(|e| format!("it couldn't be written down: {e}"))?;
        println!("Added {name}.\nUse it only on a network you trust. Another device there could answer in its place and get what you play or show.");
        return Ok(());
    }
    let pairing = Pairing::begin(at, older, &device_id, &name, WAIT).map_err(said)?;
    let code = match option(args, "--code") {
        Some(code) => code.to_owned(),
        None => {
            print!("{name} is showing a code on its screen. The code: ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
            line.trim().to_owned()
        }
    };
    if code.is_empty() {
        return Err("no code given: nothing paired".into());
    }
    let by_address = target.at.is_some();
    let signed = if by_address { pairing.finish(&code) } else { pairing.finish_for_menu(&code) }?;
    println!("Paired with {name}.");
    if older {
        println!("(It has an older AirPlay: a screen shown on it is a few seconds behind, and nothing sent to it is enciphered on the network.)");
    }
    if older && !signed {
        println!("(It gave no key of its own. The code was proved both ways, so the pairing stands, but another receiver at its address couldn't be told from it.)");
        if by_address {
            println!("Use --at older:HOST:PORT each time. A name alone cannot identify this receiver.");
        }
    } else if !signed {
        println!("(It didn't sign for its key as HomeKit's pairing says it does. The code was proved both ways, so the pairing stands; worth telling Olo's makers which receiver this is.)");
    }
    Ok(())
}

fn check(args: &[String]) -> Result<(), String> {
    let name = name_in(args).ok_or(USAGE)?;
    let found = find(&name, &target(args)?, false)?;
    if found.speaks == Speaks::Cast {
        cast::check(found.at, WAIT).map_err(|e| e.to_string())?;
        println!("{} answers.", found.name);
        return Ok(());
    }
    olo_airplay::check(found.at, paired_as(&found)?, WAIT)?;
    println!("{} knows this computer.", found.name);
    Ok(())
}

/// "90", "1:30" or "1:02:03" as seconds.
fn seconds_of(text: &str) -> Option<f64> {
    let parts: Vec<f64> = text.split(':').map(|p| p.parse::<f64>().ok().filter(|n| *n >= 0.0 && n.is_finite())).collect::<Option<_>>()?;
    (1..=3).contains(&parts.len()).then(|| parts.iter().fold(0.0, |all, part| all * 60.0 + part))
}

/// Seconds as a film's time: "2:03", "1:02:03".
fn time(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// To the millisecond: as near as a place in a film is known.
fn thousandths(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

/// A play that couldn't be, told to the person (`--notify`: nobody is
/// reading what this prints). It waits while the notification shows, at
/// most half a minute: the note goes with the program that showed it.
fn tell(receiver: &str, title: &str, why: &str) {
    note(format!("{receiver} didn’t play {title}"), why);
}

fn note(summary: String, why: &str) {
    use olo_kit_base::notify::{Note, NoteEvent, Notifier};
    let (tx, rx) = std::sync::mpsc::channel();
    let notes = Notifier::with_events(olo_protocol::notifications::AIRPLAY_SENDER, "olo-preferences", move |e| {
        let _ = tx.send(e);
    });
    let mut why = why.to_owned();
    if let Some(first) = why.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    let wait = Duration::from_secs(30);
    let start = std::time::Instant::now();
    notes.show(None, Note::new(summary).body(format!("{}.", why.trim_end_matches('.'))).icon("airplay").action("default", "Preferences"));
    if !notes.sync(wait) {
        return;
    }
    while let Ok(event) = rx.recv_timeout(wait.saturating_sub(start.elapsed())) {
        match event {
            NoteEvent::Action { .. } => {
                let _ = olo_xdg::spawn_detached("olo-preferences airplay");
                return;
            }
            NoteEvent::Closed { .. } => return,
            NoteEvent::Replied { .. } => {}
        }
    }
}

/// `--trace`: each step and what the receiver answered, on stderr.
fn tracer() -> Trace {
    Arc::new(|line| eprintln!("  {}", legible(line)))
}

enum PlayError {
    Playback(String),
    Stop { receiver: String, why: String },
}

impl From<String> for PlayError {
    fn from(why: String) -> Self {
        Self::Playback(why)
    }
}

/// Only the file name belongs in a failure notification. A web address
/// may include credentials before the host and a ticket after the path.
fn film_notice(tell: impl FnOnce(&str, &str, &str), receiver: &str, source: &str, why: &str) {
    if let Some((scheme, address)) = source.split_once("://")
        && (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
    {
        let location = address.split(['?', '#']).next().unwrap_or_default();
        let name = location.split_once('/').and_then(|(_, path)| path.rsplit('/').next()).filter(|s| !s.trim().is_empty()).unwrap_or("the film");
        tell(receiver, name, &why.replace(source, name));
    } else {
        tell(receiver, source.rsplit('/').next().unwrap_or(source), why);
    }
}

fn play(args: &[String], film: Option<&Path>, mut tell: impl FnMut(&str, &str, &str)) -> Result<(), String> {
    let notify = flag(args, "--notify");
    let why = match play_asked(args, film, &mut tell) {
        Ok(()) => return Ok(()),
        Err(PlayError::Stop { receiver, why }) => {
            if notify {
                note(format!("{receiver} may still be playing the film"), &why);
            }
            return Err(why);
        }
        Err(PlayError::Playback(why)) => why,
    };
    // (What is to play, for telling the person of anything that keeps it
    // from being asked for at all.)
    if notify {
        let words = words_in(args);
        let receiver = option(args, "--on").map(|on| called(&kept::all(), on));
        let what = if receiver.is_some() && !words.is_empty() { words.join(" ") } else { words.last().copied().unwrap_or("it").to_owned() };
        film_notice(tell, receiver.as_deref().unwrap_or("The receiver"), &what, &why);
    }
    Err(why)
}

fn play_asked(args: &[String], film: Option<&Path>, tell: impl FnOnce(&str, &str, &str)) -> Result<(), PlayError> {
    let (json, trace, notify) = (flag(args, "--json"), flag(args, "--trace"), flag(args, "--notify"));
    let from = match option(args, "--from") {
        Some(text) => seconds_of(text).ok_or_else(|| format!("{text} isn't a time (seconds, or 1:02:03)"))?,
        None => 0.0,
    };
    // The receiver by --on, the rest the film; or the last word the
    // film and the words before it the receiver's name.
    let mut words = words_in(args);
    let target = target(args)?;
    let (receiver, what) = match target.on {
        Some(on) if !words.is_empty() => (on.to_owned(), words.join(" ")),
        None if words.len() >= 2 => {
            let what = words.pop().unwrap_or_default().to_owned();
            (words.join(" "), what)
        }
        _ => return Err(USAGE.to_owned().into()),
    };
    let what = what.as_str();
    let found = find(&receiver, &target, false)?;
    let proof = proof(&found)?;
    let receiver_id = found.says(&target);
    let Found { at, name, speaks, .. } = found;
    let (what, title) = if what.starts_with("http://") || what.starts_with("https://") {
        (What::Address(what.to_owned()), what.to_owned())
    } else {
        let path = std::fs::canonicalize(film.unwrap_or_else(|| Path::new(what))).map_err(|e| format!("{what}: {e}"))?;
        let title = path.file_name().map_or_else(|| what.to_owned(), |n| n.to_string_lossy().into_owned());
        (What::File(path), title)
    };
    // Ctrl-C (and being told to end) stops the film at the receiver, and
    // `olo-airplay pause` and `resume` reach this play as signals too:
    // they are waited for by a thread of their own, kept from every other
    // (the play's are made after this).
    let signals = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGUSR1, libc::SIGUSR2] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    let trace = trace.then(tracer);
    let options = Options { from, name: our_name(), trace, ..Options::default() };
    let play = match &proof {
        Some(Proof::HomeKit(credentials)) => Play::begin(at, credentials, &what, &options),
        Some(Proof::Older(credentials)) => older::play(at, credentials, &what, &options),
        None => cast::play(at, &what, &title, &options),
    }
    .map_err(|e| e.to_string())?;
    let remote = play.remote();
    std::thread::spawn(move || {
        loop {
            let mut signal = 0;
            unsafe { libc::sigwait(&signals, &mut signal) };
            match signal {
                libc::SIGUSR1 => drop(remote.pause(true)),
                libc::SIGUSR2 => drop(remote.pause(false)),
                _ => return remote.interrupt(),
            }
        }
    });
    // How it goes, where Deskbar and `olo-airplay playing` find it:
    // written when what it's doing changes or where it is jumps, not as
    // it goes.
    let (pid, started) = (std::process::id(), airplay::now_ms() / 1000);
    let path = match &what {
        // JSON can carry the display title even when the path is not UTF-8.
        What::File(path) => path.to_str().map(PathBuf::from),
        What::Address(_) => None,
    };
    let mut written: Option<Playing> = None;
    let mut publish = |now: &Now| -> Result<(), String> {
        let state = match now.state {
            State::Loading => "loading",
            State::Playing => "playing",
            State::Paused => "paused",
            State::Ended | State::Left | State::Failed => return Ok(()),
        };
        let new = Playing {
            pid,
            receiver: name.clone(),
            speaks,
            receiver_id: receiver_id.clone(),
            title: title.clone(),
            path: path.clone(),
            state: state.into(),
            position: now.position_now(),
            duration: now.duration,
            rate: now.rate,
            as_of: airplay::now_ms(),
            started,
            screen: None,
            live: false,
            source: None,
        };
        let same = written.as_ref().is_some_and(|old| {
            let near = match (old.position_now(), new.position) {
                (Some(a), Some(b)) => (a - b).abs() < 1.5,
                (a, b) => a == b,
            };
            (&old.state, old.duration, old.rate) == (&new.state, new.duration, new.rate) && near
        });
        if !same {
            new.write().map_err(|e| format!("couldn't publish playback status: {e}"))?;
            written = Some(new);
        }
        Ok(())
    };
    let said = |now: &Now| {
        if json {
            let state = match now.state {
                State::Loading => "loading",
                State::Playing => "playing",
                State::Paused => "paused",
                State::Ended => "ended",
                State::Left => "left",
                State::Failed => "failed",
            };
            println!("{}", serde_json::json!({ "state": state, "position": now.position_now().map(thousandths), "duration": now.duration, "rate": now.rate, "why": now.why }));
            return;
        }
        let at = now.position_now().unwrap_or(0.0);
        match now.state {
            State::Loading => println!("{name} is fetching {title}."),
            State::Playing => println!(
                "Playing on {name}{}{}.",
                if at >= 1.0 { format!(", from {}", time(at)) } else { String::new() },
                now.duration.map(|d| format!(" (it is {} long)", time(d))).unwrap_or_default()
            ),
            State::Paused => println!("Paused at {}.", time(at)),
            State::Ended => println!("It played to its end."),
            State::Left => println!("It was left at {}: {}.", time(at), now.why.as_deref().unwrap_or("the receiver went on to something else")),
            State::Failed => {}
        }
    };
    // (Written down before it is said: whoever acts on the line said, a
    // script or a person asking `olo-airplay playing` at once, finds it
    // so. Said first, the file still held what it was doing before for
    // as long as this took to be given the processor again: "paused"
    // after "Playing on …", which stopped a release's tests on a busy
    // machine, 2026-12-02.)
    let mut now = play.now();
    let mut previous = None;
    let failed = report_playback(
        &mut now,
        |now| {
            publish(now)?;
            if previous != Some(now.state) {
                said(now);
                previous = Some(now.state);
            }
            Ok(now.state)
        },
        |seen| play.next(seen, None),
    )
    .err();
    // Keep a listed play controllable until the receiver is told to stop.
    let stop = play.finish().err().filter(|_| !now.state.over());
    if written.is_some() {
        airplay::unpublish(pid, started);
    }
    let failure = match (failed, stop.as_ref().map(ToString::to_string)) {
        (Some(why), Some(e)) => Some(format!("{why}. {e}")),
        (write, end) => write.or(end),
    };
    if let Some(why) = failure {
        now.position = now.position_now();
        now.state = State::Failed;
        now.rate = 0.0;
        now.why = Some(why.clone());
        said(&now);
        return Err(if stop.is_some() { PlayError::Stop { receiver: name, why } } else { PlayError::Playback(why) });
    }
    // (Left before it had played a moment of it: it didn't play, as far
    // as the person who asked can tell.)
    if notify && now.state == State::Left && now.position_now().unwrap_or(0.0) < from + 2.0 {
        film_notice(tell, &name, &title, now.why.as_deref().unwrap_or("the receiver went on to something else"));
    }
    if !now.state.over() {
        if json {
            println!("{}", serde_json::json!({ "state": "stopped", "position": now.position_now().map(thousandths), "duration": now.duration, "rate": 0.0, "why": null }));
        } else {
            println!("Stopped.");
        }
    }
    match now.state {
        State::Failed => Err(now.why.unwrap_or_else(|| "it didn't play".into()).into()),
        _ => Ok(()),
    }
}

// Play::next with no timeout returns the same report only on an
// interrupt. It can still have learned the result before Ctrl-C.
fn report_playback<T: PartialEq>(now: &mut T, mut publish: impl FnMut(&T) -> Result<State, String>, mut next: impl FnMut(&T) -> T) -> Result<(), String> {
    while !publish(now)?.over() {
        let changed = next(now);
        if *now == changed {
            break;
        }
        *now = changed;
    }
    Ok(())
}

/// How a play goes, in a line: "A film.mp4 on Front Room: playing, 2:03 of 1:32:10".
fn in_a_line(p: &Playing) -> String {
    let place = match (p.position_now(), p.duration) {
        (Some(at), Some(all)) => format!(", {} of {}", time(at), time(all)),
        (Some(at), None) => format!(", at {}", time(at)),
        _ => String::new(),
    };
    format!("{} on {}: {}{place}", p.title, p.receiver, p.state)
}

fn playing(args: &[String]) -> Result<(), String> {
    let all = airplay::all();
    if flag(args, "--json") {
        println!("{}", serde_json::to_string_pretty(&all).unwrap_or_else(|_| "[]".into()));
    } else if all.is_empty() {
        println!("Nothing is playing.");
    } else {
        for p in &all {
            println!("{}", in_a_line(p));
        }
    }
    Ok(())
}

/// Stop, pause or go on with the plays on a receiver (on every one, for
/// no name). Each play has a process of its own.
fn tell_plays(args: &[String], signal: i32) -> Result<(), String> {
    // (With no name and no --pid it's all of them. So what could be meant
    // to say which is an error where it says nothing here: `--on Den`, a
    // --pid or a name that came out empty.)
    let mut pid = None;
    for (word, value) in arguments(args) {
        match (word, value) {
            ("--pid", Some(n)) if pid.is_none() && !n.starts_with("--") && !n.trim().is_empty() => pid = Some(n),
            (name, _) if !name.starts_with("--") && !name.trim().is_empty() => {}
            _ => return Err(USAGE.into()),
        }
    }
    let name = name_in(args);
    let mut plays = name.as_deref().map_or_else(airplay::all, airplay::on);
    if let Some(pid) = pid {
        let pid = pid.parse::<u32>().map_err(|_| format!("{pid} isn't a play's number"))?;
        plays.retain(|p| p.pid == pid);
    }
    if plays.is_empty() {
        return Err(name.map_or_else(|| "nothing is playing".to_owned(), |name| format!("nothing is playing on {name}")));
    }
    let mut failure = None;
    for p in plays {
        // (Only a play: never whatever has its number by now.)
        if !airplay::alive(p.pid) {
            continue;
        }
        let sent = match show::order(&p, signal) {
            Ok(true) => true,
            Ok(false) => unsafe { libc::kill(p.pid as i32, signal) == 0 },
            Err(e) => {
                failure = Some(format!("couldn't control the live show on {}: {e}", p.receiver));
                continue;
            }
        };
        if sent {
            let done = match signal {
                libc::SIGUSR1 => "Paused",
                libc::SIGUSR2 => "Going on with",
                _ => "Stopped",
            };
            println!("{done} {} on {}.", p.title, p.receiver);
        }
    }
    failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_film_report_received_before_ctrl_c_still_reaches_the_caller() {
        for terminal in [State::Failed, State::Left, State::Ended] {
            let mut current = State::Playing;
            let mut published = Vec::new();
            // While the first status was being printed, the receiver
            // finished its report and then the person pressed Ctrl-C.
            report_playback(
                &mut current,
                |state| {
                    published.push(*state);
                    Ok(*state)
                },
                |_| terminal,
            )
            .unwrap();
            assert_eq!(published, [State::Playing, terminal]);
            assert_eq!(current, terminal);
        }
        // Ctrl-C with no new report must not print Playing again.
        let mut current = State::Playing;
        let mut reports = Vec::new();
        report_playback(
            &mut current,
            |s| {
                reports.push(*s);
                Ok(*s)
            },
            |s| *s,
        )
        .unwrap();
        assert_eq!(reports, [State::Playing]);
    }

    #[test]
    fn failed_web_play_keeps_credentials_and_tickets_out_of_notifications() {
        // A rejected start time fails before discovery or playback.
        for (source, expected) in [
            ("https://viewer:private@example.invalid/Film.mp4?token=ticket#part", "Film.mp4"),
            ("http://viewer:private@example.invalid?next=/ticket#part", "the film"),
            ("https://example.invalid/?next=/ticket", "the film"),
            ("Clips/Film?#1.mp4", "Film?#1.mp4"),
        ] {
            let mut notices = Vec::new();
            let args = ["Room", source, "--from", "not-a-time", "--notify"].map(String::from);
            assert!(
                play(&args, None, |receiver, title, why| {
                    notices.push(title.to_owned());
                    assert!(![receiver, why].iter().any(|text| text.contains("private") || text.contains("ticket") || text.contains("#part")));
                })
                .is_err()
            );
            assert_eq!(notices, [expected]);
        }
    }

    #[test]
    fn a_play_in_a_line() {
        let mut p = Playing {
            pid: 1,
            receiver: "Front Room".into(),
            speaks: Speaks::AirPlay,
            receiver_id: String::new(),
            title: "A film.mp4".into(),
            path: None,
            state: "paused".into(),
            position: Some(123.0),
            duration: Some(5530.0),
            rate: 0.0,
            as_of: 1,
            started: 0,
            screen: None,
            live: false,
            source: None,
        };
        assert_eq!(in_a_line(&p), "A film.mp4 on Front Room: paused, 2:03 of 1:32:10");
        p.duration = None;
        assert_eq!(in_a_line(&p), "A film.mp4 on Front Room: paused, at 2:03");
        (p.position, p.state) = (None, "loading".into());
        assert_eq!(in_a_line(&p), "A film.mp4 on Front Room: loading");
    }

    #[test]
    fn times_typed_and_said() {
        assert_eq!(seconds_of("90"), Some(90.0));
        assert_eq!(seconds_of("1:30"), Some(90.0));
        assert_eq!(seconds_of("1:02:03.5"), Some(3723.5));
        for not in ["", "soon", "1:2:3:4", "-5", "1::2"] {
            assert_eq!(seconds_of(not), None, "{not}");
        }
        assert_eq!((time(0.4), time(123.9), time(3723.0)), ("0:00".to_owned(), "2:03".to_owned(), "1:02:03".to_owned()));
    }

    #[test]
    fn the_words_that_arent_options() {
        let args: Vec<String> = ["Front", "Room", "--from", "1:30", "film.mp4", "--json", "--at", "127.0.0.1:7000"].map(String::from).to_vec();
        assert_eq!(words_in(&args), ["Front", "Room", "film.mp4"]);
        assert_eq!(option(&args, "--from"), Some("1:30"));
        assert_eq!(name_in(&args[..2]).as_deref(), Some("Front Room"));
        assert_eq!(name_in(&args[5..]), None);
    }

    #[test]
    fn a_window_title_can_look_like_an_option() {
        let args = ["--on", "cast:Den", "--window", "42", "--title", "--at", "--id", "aa"].map(String::from);
        let what = show::what_of(&args).unwrap();
        assert!(matches!(what.source, olo_capture::Source::Window { id: 42, .. }));
        assert_eq!(what.title, "--at");
        assert_eq!(target(&args).unwrap().at, None);
    }

    #[test]
    fn a_workspace_by_its_number_from_one() {
        let args: Vec<String> = ["Den", "--workspace", "3", "--display", "HDMI-A-1"].map(String::from).to_vec();
        assert_eq!(words_in(&args), ["Den"]);
        let what = show::what_of(&args).unwrap();
        assert_eq!(what.source, olo_capture::Source::Workspace { output: Some("HDMI-A-1".into()), index: 2 });
        assert_eq!(what.title, "Workspace 3");
        for not in ["0", "two", "-1"] {
            assert!(show::what_of(&["Den".into(), "--workspace".into(), not.into()]).is_err(), "{not}");
        }
        // What the menus run comes back as what they asked for.
        let line = olo_protocol::airplay::show_command("Den", &olo_protocol::airplay::Shown::Workspace { display: None, index: 0, title: "Workspace 1".into() });
        let args: Vec<String> = line.split(' ').skip(2).map(|a| a.trim_matches('\'').to_owned()).collect();
        assert_eq!(show::what_of(&args).unwrap().source, olo_capture::Source::Workspace { output: None, index: 0 });
    }
}
