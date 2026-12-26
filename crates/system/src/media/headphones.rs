//! Bluetooth headphones told whether music plays, and their play and
//! pause sent to the player (AVRCP, through BlueZ). Headphones with a
//! wear sensor pause music when taken off only if they are told it
//! plays, and BlueZ tells them only of a player registered with it. With
//! none registered, a Bowers & Wilkins Px8 sent nothing when taken off
//! (2026-12-26).
//!
//! The thread registers one player with each adapter's `Media1`
//! (`RegisterPlayer`), saying what the player a media key would reach
//! says of its playback (`Link::playback`). BlueZ sends the headphones'
//! play, pause, stop, next and previous to it as MPRIS calls, which go to
//! the players' thread as the keys' commands do. BlueZ forgets the player
//! when this connection closes, and it is registered again when BlueZ
//! starts again or an adapter comes.

use std::{collections::HashMap, sync::Mutex};

use futures_lite::StreamExt as _;
use zbus::blocking::Connection;
use zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::{Command, Status};
use crate::{Result, bus};

const BLUEZ: &str = "org.bluez";
const MEDIA: &str = "org.bluez.Media1";
const OBJECTS: &str = "org.freedesktop.DBus.ObjectManager";
/// The player's object on this connection.
pub(super) const PATH: &str = "/com/olodesktop/bluez/player";

/// The player BlueZ is given. What it is asked to do goes to the players'
/// thread; it never waits.
struct Given {
    status: Mutex<Status>,
    commands: async_channel::Sender<Command>,
}

impl Given {
    fn asked(&self, command: Command) {
        tracing::info!("headphones: {command:?}");
        if let Err(e) = self.commands.try_send(command) {
            tracing::info!("headphones: {command:?} dropped: {e}");
        }
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Given {
    fn play(&self) {
        self.asked(Command::Play);
    }

    fn pause(&self) {
        self.asked(Command::Pause);
    }

    fn play_pause(&self) {
        self.asked(Command::PlayPause);
    }

    fn stop(&self) {
        self.asked(Command::Stop);
    }

    fn next(&self) {
        self.asked(Command::Next);
    }

    fn previous(&self) {
        self.asked(Command::Previous);
    }

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        self.status.lock().unwrap().name()
    }

    // (BlueZ sends a command on only where these say it may.)
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }
}

/// What the thread waits for.
enum Next {
    /// What the players' thread says now (None: turned off).
    Status(Option<Status>),
    /// BlueZ started again, or an adapter came.
    Bluez(Option<zbus::Result<zbus::Message>>),
}

/// Registers the player while `statuses` is open, saying each status it
/// gives, `now` first.
pub(super) fn serve(connect: &dyn Fn() -> Result<Connection>, commands: &async_channel::Sender<Command>, statuses: &async_channel::Receiver<Status>, now: Status) {
    let open = || -> Result<(Connection, futures_lite::stream::Or<zbus::MessageStream, zbus::MessageStream>)> {
        let given = Given { status: Mutex::new(now), commands: commands.clone() };
        let conn = connect()?;
        conn.object_server().at(PATH, given)?;
        // Subscribed before the adapters are asked for, so that one that
        // comes meanwhile is registered too.
        let restarted =
            zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender("org.freedesktop.DBus")?.interface("org.freedesktop.DBus")?.member("NameOwnerChanged")?.arg(0, BLUEZ)?.build();
        let added = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(BLUEZ)?.interface(OBJECTS)?.member("InterfacesAdded")?.build();
        let restarted = zbus::blocking::MessageIterator::for_match_rule(restarted, &conn, Some(64))?.into_inner();
        let added = zbus::blocking::MessageIterator::for_match_rule(added, &conn, Some(64))?.into_inner();
        Ok((conn, futures_lite::stream::or(restarted, added)))
    };
    let (conn, mut bluez) = match open() {
        Ok(opened) => opened,
        Err(e) => return tracing::warn!("headphones: no system bus ({e})"),
    };
    register_all(&conn);
    loop {
        // (Turned off first, if both are there.)
        let next = futures_lite::future::block_on(futures_lite::future::or(async { Next::Status(statuses.recv().await.ok()) }, async { Next::Bluez(bluez.next().await) }));
        match next {
            Next::Status(None) => break,
            Next::Status(Some(mut status)) => {
                // (Only the newest counts.)
                while let Ok(newer) = statuses.try_recv() {
                    status = newer;
                }
                say(&conn, status);
            }
            Next::Bluez(None) => {
                tracing::warn!("headphones: the system bus has gone");
                break;
            }
            Next::Bluez(Some(Ok(msg))) => heard(&conn, &msg),
            Next::Bluez(Some(Err(_))) => {}
        }
    }
    let _ = conn.close();
}

/// What BlueZ's signal `msg` asks of the player: to be registered again,
/// with every adapter when BlueZ has started again, or with one that has
/// come.
fn heard(conn: &Connection, msg: &zbus::Message) {
    if msg.header().member().is_some_and(|m| m == "NameOwnerChanged") {
        if msg.body().deserialize::<(String, String, String)>().is_ok_and(|(_, _, owner)| !owner.is_empty()) {
            register_all(conn);
        }
        return;
    }
    if let Ok((adapter, interfaces)) = msg.body().deserialize::<(OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>)>()
        && interfaces.contains_key(MEDIA)
    {
        register(conn, adapter.as_str());
    }
}

/// With every adapter BlueZ has. Without BlueZ, nothing: it is registered
/// when BlueZ starts.
fn register_all(conn: &Connection) {
    let objects: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = match bus::call(conn, BLUEZ, "/", OBJECTS, "GetManagedObjects", &()) {
        Ok(objects) => objects,
        Err(e) => return tracing::info!("headphones: no Bluetooth to register with yet ({e})"),
    };
    for (path, interfaces) in &objects {
        if interfaces.contains_key(MEDIA) {
            register(conn, path.as_str());
        }
    }
}

fn register(conn: &Connection, adapter: &str) {
    let status = match conn.object_server().interface::<_, Given>(PATH) {
        Ok(given) => *given.get().status.lock().unwrap(),
        Err(_) => return,
    };
    let yes = || Value::from(true);
    let properties = HashMap::from([("PlaybackStatus", Value::from(status.name())), ("CanControl", yes()), ("CanPlay", yes()), ("CanPause", yes()), ("CanGoNext", yes()), ("CanGoPrevious", yes())]);
    match bus::call::<_, ()>(conn, BLUEZ, adapter, MEDIA, "RegisterPlayer", &(ObjectPath::from_static_str_unchecked(PATH), properties)) {
        Ok(()) => tracing::info!("headphones: registered with {adapter}, {}", status.name()),
        Err(zbus::Error::MethodError(name, ..)) if name.as_str() == "org.bluez.Error.AlreadyExists" => {}
        Err(e) => tracing::warn!("headphones: registering with {adapter}: {e}"),
    }
}

/// Says `status`: BlueZ follows the player's `PropertiesChanged`, and
/// tells the headphones.
fn say(conn: &Connection, status: Status) {
    let Ok(given) = conn.object_server().interface::<_, Given>(PATH) else { return };
    *given.get().status.lock().unwrap() = status;
    if let Err(e) = zbus::block_on(given.get().playback_status_changed(given.signal_emitter())) {
        tracing::warn!("headphones: saying {}: {e}", status.name());
    }
}
