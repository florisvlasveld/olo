//! Media players on the session bus (MPRIS): which are playing, pausing
//! and playing them as headphones' ear detection wants, and the media
//! keys' commands, each sent to the player it is for (`Remote`), as are
//! Bluetooth headphones' play and pause (`headphones`).

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

use futures_lite::StreamExt as _;
use zbus::{blocking::Connection, message::Sequence};
use zvariant::OwnedValue;

use crate::{Result, bus};

mod headphones;

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

/// Every player's bus name.
pub fn players() -> Result<Vec<String>> {
    names(bus::session()?)
}

fn names(conn: &Connection) -> Result<Vec<String>> {
    let names: Vec<String> = bus::call(conn, DBUS, DBUS_PATH, DBUS, "ListNames", &())?;
    Ok(names.into_iter().filter(|n| n.starts_with(PREFIX)).collect())
}

/// The players playing now.
pub fn playing() -> Result<Vec<String>> {
    let c = bus::session()?;
    Ok(players()?.into_iter().filter(|p| bus::property::<String>(c, p, PATH, PLAYER, "PlaybackStatus").is_ok_and(|s| s == "Playing")).collect())
}

pub fn pause(player: &str) -> Result<()> {
    bus::call::<_, ()>(bus::session()?, player, PATH, PLAYER, "Pause", &())
}

pub fn play(player: &str) -> Result<()> {
    bus::call::<_, ()>(bus::session()?, player, PATH, PLAYER, "Play", &())
}

/// What a media key asks of a player: the MPRIS method of the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

impl Command {
    fn method(self) -> &'static str {
        match self {
            Command::PlayPause => "PlayPause",
            Command::Play => "Play",
            Command::Pause => "Pause",
            Command::Stop => "Stop",
            Command::Next => "Next",
            Command::Previous => "Previous",
        }
    }
}

/// How long a player has to answer a media key's questions and its
/// command. The session connection's 10 s would hold every key after
/// it behind a player that hangs.
const ANSWER: Duration = Duration::from_secs(2);

/// How long a player that didn't answer the last time has, so that only
/// the first key waits `ANSWER` for a player that hangs. One that hangs no
/// more answers well within it.
const ANSWER_AGAIN: Duration = Duration::from_millis(100);

/// The most keys that wait while a player takes its time. The thread
/// takes a key in a few milliseconds, so only a player that hangs lets
/// them gather, and a key past these does nothing.
const WAITING: usize = 8;

/// The most times in a row players are asked for a change they announced
/// without its value. One that announces a change each time it is asked
/// would keep the thread busy for good.
const ROUNDS: usize = 8;

/// The most players `Played` remembers. A player is forgotten when it
/// leaves the bus, but only at the next key, so a browser restarted
/// again and again with no key pressed would otherwise add one each time.
const REMEMBERED: usize = 64;

/// Sends the media keys' commands to the player each is for, on a
/// thread of its own: a player playing before one that isn't, and of
/// those the one that started or stopped playing last, or had the last
/// key. So the play key resumes what it paused, and a player started
/// since takes the keys over. The players' own signals say when each
/// started or stopped, so a player started or paused with the mouse
/// counts too. Nothing polls, since the thread waits for a key or a
/// signal.
pub struct Remote {
    commands: async_channel::Sender<Command>,
    playback: Arc<Mutex<Playback>>,
    /// How the headphones' thread reaches BlueZ.
    bluez: Connect,
    /// Whether Bluetooth headphones are told what plays (`headphones`).
    headphones: bool,
}

/// How a thread connects to its bus, again after the bus has gone.
type Connect = Arc<dyn Fn() -> Result<Connection> + Send + Sync>;

impl Remote {
    /// The players on the session bus, each thread on a connection of its
    /// own, and BlueZ on the system bus.
    pub fn session() -> Option<Remote> {
        let players = || zbus::blocking::connection::Builder::session()?.method_timeout(ANSWER).build();
        let bluez = || zbus::blocking::connection::Builder::system()?.method_timeout(ANSWER).build();
        Remote::on(Arc::new(players), Arc::new(bluez))
    }

    /// The players, and BlueZ, on the bus `connect` reaches. It connects
    /// now, so that players are followed from the start, and again at the
    /// next key when it couldn't (a bus not up yet) or the bus has gone.
    /// None when the system gives it no thread.
    pub fn start(connect: impl Fn() -> Result<Connection> + Send + Sync + 'static) -> Option<Remote> {
        let connect: Connect = Arc::new(connect);
        Remote::on(connect.clone(), connect)
    }

    fn on(players: Connect, bluez: Connect) -> Option<Remote> {
        let (commands, keys) = async_channel::bounded(WAITING);
        let playback = Arc::new(Mutex::new(Playback::default()));
        let said = playback.clone();
        let thread = std::thread::Builder::new().name("media-keys".into()).spawn(move || serve(&*players, &keys, &said));
        thread.map_err(|e| tracing::warn!("media keys: no thread ({e})")).ok()?;
        Some(Remote { commands, playback, bluez, headphones: false })
    }

    /// Never waits.
    pub fn send(&self, command: Command) {
        if let Err(e) = self.commands.try_send(command) {
            tracing::info!("media key {command:?} dropped: {e}");
        }
    }

    /// Whether Bluetooth headphones are told whether a player plays, and
    /// their play and pause sent to it as the keys' are, so that
    /// headphones with a wear sensor pause it when taken off and play it
    /// again when put back on (`headphones`). Never waits.
    pub fn headphones(&mut self, on: bool) {
        if on == self.headphones {
            return;
        }
        self.headphones = on;
        let mut playback = self.playback.lock().unwrap();
        if !on {
            // Its thread ends, and its connection with it, which BlueZ
            // takes as the player gone.
            playback.to = None;
            return;
        }
        let (to, statuses) = async_channel::unbounded();
        let (bluez, commands, now) = (self.bluez.clone(), self.commands.clone(), playback.now);
        match std::thread::Builder::new().name("headphones".into()).spawn(move || headphones::serve(&*bluez, &commands, &statuses, now)) {
            Ok(_) => playback.to = Some(to),
            Err(e) => tracing::warn!("headphones: no thread ({e})"),
        }
    }
}

impl Drop for Remote {
    /// The headphones' thread ends too. It sends the players' thread its
    /// commands, which would keep that thread waiting for them.
    fn drop(&mut self) {
        self.playback.lock().unwrap().to = None;
    }
}

/// What the players' thread last said of their playback, and where the
/// headphones' thread hears it while there is one.
#[derive(Default)]
struct Playback {
    now: Status,
    to: Option<async_channel::Sender<Status>>,
}

impl Playback {
    fn put(&mut self, now: Status) {
        if now == self.now {
            return;
        }
        self.now = now;
        if let Some(to) = &self.to {
            let _ = to.try_send(now);
        }
    }
}

/// What the thread waits for: a player's signal or a key (None: `Remote`
/// has gone).
enum Next {
    Signal(Option<zbus::Result<zbus::Message>>),
    Key(Option<Command>),
}

fn serve(connect: &dyn Fn() -> Result<Connection>, keys: &async_channel::Receiver<Command>, playback: &Mutex<Playback>) {
    let mut link = Link::open(connect);
    loop {
        playback.lock().unwrap().put(link.as_ref().map_or(Status::Stopped, Link::playback));
        let next = match &mut link {
            // (A signal first, if both are there.)
            Some(l) => futures_lite::future::block_on(futures_lite::future::or(async { Next::Signal(l.signals.next().await) }, async { Next::Key(keys.recv().await.ok()) })),
            None => Next::Key(keys.recv_blocking().ok()),
        };
        match next {
            Next::Signal(Some(Ok(msg))) => {
                if let Some(l) = &mut link {
                    l.hear(told(&msg), Vec::new());
                }
            }
            Next::Signal(Some(Err(_))) => {}
            // The bus has gone, so the thread connects again at the next
            // key.
            Next::Signal(None) => link = None,
            Next::Key(None) => break,
            Next::Key(Some(command)) => {
                if link.is_none() {
                    link = Link::open(connect);
                }
                if let Some(l) = &mut link
                    && let Err(e) = l.send(command)
                {
                    tracing::warn!("media key {command:?}: the session bus didn't answer ({e})");
                    if let Some(l) = link.take() {
                        let _ = l.conn.close();
                    }
                }
            }
        }
    }
    // (The signals end with the connection.)
    if let Some(l) = link {
        let _ = l.conn.close();
    }
}

/// A connection to the bus, the players' signals on it, and what they
/// have said.
struct Link {
    conn: Connection,
    /// Their changes, and players leaving the bus.
    signals: futures_lite::stream::Or<zbus::MessageStream, zbus::MessageStream>,
    played: Played,
    /// What each player said of its playback last.
    now: HashMap<String, Status>,
    /// The players that didn't answer in time when last asked. They get no
    /// key and `ANSWER_AGAIN` the next time, until they answer or signal
    /// that they play or stop.
    silent: HashSet<String>,
}

impl Link {
    fn open(connect: &dyn Fn() -> Result<Connection>) -> Option<Link> {
        let open = || -> Result<Link> {
            let conn = connect()?;
            let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).path(PATH)?.interface("org.freedesktop.DBus.Properties")?.member("PropertiesChanged")?.arg(0, PLAYER)?.build();
            // Subscribed before this returns, so nothing said after is
            // missed. A full queue holds up the connection, the replies
            // to this thread's own calls too (zbus drops nothing), so
            // there is room for many while a call waits.
            let changes = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(256))?.into_inner();
            // A player that leaves while it plays says nothing more, and
            // headphones told that it plays would play another when put
            // back on.
            let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(DBUS)?.interface(DBUS)?.member("NameOwnerChanged")?.arg0ns(PREFIX.trim_end_matches('.'))?.build();
            let gone = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(256))?.into_inner();
            let signals = futures_lite::stream::or(changes, gone);
            let mut link = Link { conn, signals, played: Played::default(), now: HashMap::new(), silent: HashSet::new() };
            // What plays already counts too (app_server was reloaded with
            // music on): paused before the first key, it is still the one
            // that played last.
            link.look()?;
            Ok(link)
        };
        open().map_err(|e| tracing::warn!("media keys: no session bus ({e})")).ok()
    }

    /// Asks `ask` for their status and takes the players' signals too, from
    /// `first` on. All of it counts in the order it reached this connection:
    /// an answer is older than the signals that came while another player
    /// was slow to give its own. A player that announces a change without
    /// its value is asked as well. This returns the players that answered,
    /// with their status now.
    fn hear(&mut self, first: Option<Said>, mut ask: Vec<String>) -> HashMap<String, Status> {
        let mut said: Vec<Said> = first.into_iter().collect();
        let mut answered = HashMap::new();
        for _ in 0..ROUNDS {
            let mut silent = Vec::new();
            for (player, answer) in self.ask(&ask) {
                match answer {
                    Answer::Is(at, status) => said.push(Said { at, player, what: What::Answer(status) }),
                    Answer::Fails => {
                        tracing::info!(%player, "a media player doesn't say whether it plays");
                        self.silent.remove(&player);
                        self.now.remove(&player);
                        answered.remove(&player);
                    }
                    Answer::Silent => {
                        tracing::warn!(%player, "a media player didn't answer in time");
                        answered.remove(&player);
                        silent.push(player);
                    }
                }
            }
            // (Every signal sent before those answers is queued by now.)
            while let Some(Some(Ok(msg))) = futures_lite::future::block_on(futures_lite::future::poll_once(self.signals.next())) {
                said.extend(told(&msg));
            }
            said.sort_by_key(|s| s.at);
            let mut announced: Vec<String> = Vec::new();
            for Said { player, what, .. } in said.drain(..) {
                self.silent.remove(&player);
                announced.retain(|p| *p != player);
                match what {
                    What::Answer(status) => {
                        self.played.saw(&player, status);
                        self.now.insert(player.clone(), status);
                        answered.insert(player, status);
                    }
                    What::Signal(Some(status)) => {
                        self.played.saw(&player, status);
                        self.now.insert(player.clone(), status);
                        if let Some(now) = answered.get_mut(&player) {
                            *now = status;
                        }
                    }
                    What::Signal(None) => announced.push(player),
                    What::Gone => {
                        self.played.forget(&player);
                        self.now.remove(&player);
                        answered.remove(&player);
                    }
                }
            }
            announced.retain(|p| !silent.contains(p));
            // (Players may come and go with no key pressed.)
            if self.silent.len() + silent.len() > REMEMBERED {
                self.silent.clear();
            }
            self.silent.extend(silent);
            if announced.is_empty() {
                break;
            }
            ask = announced;
        }
        answered
    }

    /// What each of `players` answers. All are asked at once, so several
    /// that hang take no longer than one.
    fn ask(&self, players: &[String]) -> Vec<(String, Answer)> {
        let mut asked: Vec<_> = players.iter().map(|p| (p, Box::pin(status(self.conn.inner(), p, self.silent.contains(p))))).collect();
        let mut answers = Vec::new();
        futures_lite::future::block_on(std::future::poll_fn(|cx| {
            asked.retain_mut(|(player, asked)| match asked.as_mut().poll(cx) {
                Poll::Ready(answer) => {
                    answers.push((player.clone(), answer));
                    false
                }
                Poll::Pending => true,
            });
            if asked.is_empty() { Poll::Ready(()) } else { Poll::Pending }
        }));
        answers
    }

    /// Every player that answers, by its connection (the name its signals
    /// come from), with its status now, which `played` then knows too. An
    /// error is the bus's own.
    fn look(&mut self) -> Result<Vec<(String, Status)>> {
        let mut owners: Vec<String> = Vec::new();
        for name in names(&self.conn)? {
            let Ok(owner) = bus::call::<_, String>(&self.conn, DBUS, DBUS_PATH, DBUS, "GetNameOwner", &(name.as_str(),)) else { continue };
            if !owners.contains(&owner) {
                owners.push(owner);
            }
        }
        // (Before the signals are taken: one that has joined since the
        // list was made may have played already.)
        self.played.keep(&owners);
        self.now.retain(|p, _| owners.contains(p));
        self.silent.retain(|p| owners.contains(p));
        let answered = self.hear(None, owners.clone());
        Ok(owners.into_iter().filter_map(|p| answered.get(&p).copied().map(|status| (p, status))).collect())
    }

    /// What the player a command would go to says of its playback:
    /// Playing if any plays.
    fn playback(&self) -> Status {
        let players: Vec<(String, Status)> = self.now.iter().map(|(p, status)| (p.clone(), *status)).collect();
        self.played.choose(&players).map_or(Status::Stopped, |(_, status)| status)
    }

    /// Sends `command` to the player it is for. It returns an error only
    /// when the bus itself fails; a player that fails is logged.
    fn send(&mut self, command: Command) -> Result<()> {
        let players = self.look()?;
        let Some((player, status)) = self.played.choose(&players) else {
            tracing::info!("media key {command:?}: no player");
            return Ok(());
        };
        match bus::call::<_, ()>(&self.conn, &player, PATH, PLAYER, command.method(), &()) {
            Ok(()) => self.played.chose(&player),
            Err(e) => {
                tracing::warn!(%player, "media key {command:?}: {e}");
                // The next key goes to another player if this one won't
                // play. One that didn't answer in time may play all the
                // same, and says so itself.
                if status != Status::Playing && matches!(command, Command::PlayPause | Command::Play) && !timed_out(&e) {
                    self.played.refused(&player);
                }
            }
        }
        Ok(())
    }
}

/// What a player says of its playback (`PlaybackStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Status {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Playing => "Playing",
            Status::Paused => "Paused",
            Status::Stopped => "Stopped",
        }
    }

    /// None for anything else than the three MPRIS has.
    fn of(value: OwnedValue) -> Option<Status> {
        match String::try_from(value).ok()?.as_str() {
            "Playing" => Some(Status::Playing),
            "Paused" => Some(Status::Paused),
            "Stopped" => Some(Status::Stopped),
            _ => None,
        }
    }
}

/// A player's answer when asked for its status.
enum Answer {
    Is(Sequence, Status),
    /// It answers with an error or with something else: it has a player's
    /// name on the bus, and nothing there that plays.
    Fails,
    /// It didn't answer in time.
    Silent,
}

/// What a player said, and where it came among all this connection got.
struct Said {
    at: Sequence,
    player: String,
    what: What,
}

enum What {
    Answer(Status),
    /// A change of its status, or None when it announced one without the
    /// value.
    Signal(Option<Status>),
    /// It has left the bus, or given up its player's name.
    Gone,
}

/// What the signal `msg` tells of a player's playback, if anything: its
/// sender's, or of one that has gone.
fn told(msg: &zbus::Message) -> Option<Said> {
    if msg.header().member().is_some_and(|m| m == "NameOwnerChanged") {
        let (_, player, _) = msg.body().deserialize::<(String, String, String)>().ok()?;
        return (!player.is_empty()).then(|| Said { at: msg.recv_position(), player, what: What::Gone });
    }
    let player = msg.header().sender()?.to_string();
    let (_, mut changed, invalidated) = msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>().ok()?;
    let status = match changed.remove("PlaybackStatus") {
        Some(value) => Some(Status::of(value)?),
        None if invalidated.iter().any(|p| p == "PlaybackStatus") => None,
        None => return None,
    };
    Some(Said { at: msg.recv_position(), player, what: What::Signal(status) })
}

fn timed_out(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::InputOutput(e) if e.kind() == std::io::ErrorKind::TimedOut)
}

/// Asks `player` for its status. It has the connection's time for a call,
/// or `ANSWER_AGAIN` if it was `silent` the last time.
async fn status(conn: &zbus::Connection, player: &str, silent: bool) -> Answer {
    let ask = async {
        match conn.call_method(Some(player), PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(PLAYER, "PlaybackStatus")).await {
            Ok(reply) => reply.body().deserialize::<OwnedValue>().ok().and_then(Status::of).map_or(Answer::Fails, |status| Answer::Is(reply.recv_position(), status)),
            Err(e) if timed_out(&e) => Answer::Silent,
            Err(_) => Answer::Fails,
        }
    };
    if !silent {
        return ask.await;
    }
    futures_lite::future::or(ask, async {
        async_io::Timer::after(ANSWER_AGAIN).await;
        Answer::Silent
    })
    .await
}

/// When each player last started or stopped playing, or took a key, by its
/// connection's unique name: a count that goes up with each (-1 for one
/// that refused to play since), and whether it is playing.
#[derive(Default)]
struct Played {
    players: HashMap<String, (i64, bool)>,
    count: i64,
}

impl Played {
    /// What `player` says it is doing: counted when it starts or stops
    /// playing, and not when it says the same again.
    fn saw(&mut self, player: &str, status: Status) {
        let playing = status == Status::Playing;
        if self.players.get(player).is_some_and(|&(_, was)| was) == playing {
            return;
        }
        self.count += 1;
        self.put(player, self.count, playing);
    }

    /// `player` took a key: the next one goes to it too, unless another
    /// starts playing first.
    fn chose(&mut self, player: &str) {
        self.count += 1;
        self.put(player, self.count, self.players.get(player).is_some_and(|&(_, playing)| playing));
    }

    /// `player` was asked to play and answered with an error: it comes
    /// after every other until it plays.
    fn refused(&mut self, player: &str) {
        self.put(player, -1, false);
    }

    fn put(&mut self, player: &str, when: i64, playing: bool) {
        self.players.insert(player.to_owned(), (when, playing));
        if self.players.len() > REMEMBERED
            && let Some(oldest) = self.players.iter().min_by_key(|(_, (when, _))| *when).map(|(p, _)| p.clone())
        {
            self.players.remove(&oldest);
        }
    }

    fn forget(&mut self, player: &str) {
        self.players.remove(player);
    }

    /// Forgets the players no longer on the bus.
    fn keep(&mut self, players: &[String]) {
        self.players.retain(|p, _| players.contains(p));
    }

    /// The player a key is for, with its status: one playing, else one that
    /// played; the latest of those; else one paused, which has something to
    /// resume.
    fn choose(&self, players: &[(String, Status)]) -> Option<(String, Status)> {
        let when = |p: &str| self.players.get(p).map_or(0, |&(when, _)| when);
        players.iter().max_by_key(|(p, status)| (*status == Status::Playing, when(p), *status == Status::Paused)).cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, mpsc};

    use super::*;

    const HANG_GUARD: Duration = Duration::from_secs(75);

    /// Who was asked, and what: a command, or "status".
    type Asked = (&'static str, &'static str);

    /// How a stand-in player answers.
    #[derive(Clone, Copy, PartialEq)]
    enum Does {
        Plays,
        /// It tells its status, and refuses every command.
        Refuses,
        /// Its name is on the bus, and the object that plays has gone.
        Fails,
        /// It answers nothing.
        Hangs,
    }

    /// A stand-in player. It says what it was asked, and plays as the test
    /// says (a key doesn't change it). It takes one call at a time, so its
    /// answer is on the bus before anything the test has it say after.
    struct Player {
        conn: Connection,
        /// While the test holds this, the player answers nothing.
        state: Arc<Mutex<(&'static str, Does)>>,
    }

    impl Player {
        fn serve(&self, name: &'static str, asked: mpsc::Sender<Asked>, read: mpsc::Sender<&'static str>) {
            let (conn, state) = (self.conn.clone(), self.state.clone());
            let calls = zbus::blocking::MessageIterator::from(&conn);
            std::thread::spawn(move || {
                for call in calls.flatten().filter(|m| m.message_type() == zbus::message::Type::MethodCall) {
                    let header = call.header();
                    let command =
                        [Command::PlayPause, Command::Play, Command::Pause, Command::Next, Command::Previous].map(Command::method).into_iter().find(|c| header.member().is_some_and(|m| m == *c));
                    if let Some(command) = command {
                        let _ = asked.send((name, command));
                    }
                    let (status, does) = *state.lock().unwrap();
                    let _ = match (does, command) {
                        (Does::Hangs, _) => Ok(()),
                        (Does::Fails, _) => conn.reply_error(&header, "org.freedesktop.DBus.Error.UnknownObject", &"No such object"),
                        (Does::Refuses, Some(_)) => conn.reply_error(&header, "org.freedesktop.DBus.Error.NotSupported", &"Not now"),
                        (Does::Plays, Some(_)) => conn.reply(&header, &()),
                        (Does::Plays | Does::Refuses, None) => conn.reply(&header, &zvariant::Value::from(status)),
                    };
                    if command.is_none() {
                        let _ = read.send(name);
                    }
                }
            });
        }

        fn does(&self, does: Does) {
            self.state.lock().unwrap().1 = does;
        }

        /// It now says `status`, as a player started or paused with the
        /// mouse does.
        fn plays(&self, status: &'static str) {
            self.state.lock().unwrap().0 = status;
            self.changed(&HashMap::from([("PlaybackStatus", zvariant::Value::from(status))]), &[]);
        }

        /// It now has `status`, and says only that it changed.
        fn announces(&self, status: &'static str) {
            self.state.lock().unwrap().0 = status;
            self.changed(&HashMap::new(), &["PlaybackStatus"]);
        }

        /// Once the bus has answered it after the signal, the bus has passed
        /// the signal on (it reads each connection in order).
        fn changed(&self, changed: &HashMap<&str, zvariant::Value<'_>>, invalidated: &[&str]) {
            self.conn.emit_signal(None::<&str>, PATH, "org.freedesktop.DBus.Properties", "PropertiesChanged", &(PLAYER, changed, invalidated)).unwrap();
            let _: String = bus::call(&self.conn, DBUS, DBUS_PATH, DBUS, "GetId", &()).unwrap();
        }

        fn leaves(&self, name: &str) {
            self.conn.release_name(format!("{PREFIX}{name}")).unwrap();
        }
    }

    /// A bus of the test's own, and what the players on it were asked.
    struct Stage {
        address: String,
        asked: mpsc::Sender<Asked>,
        heard: mpsc::Receiver<Asked>,
        read: mpsc::Sender<&'static str>,
        reads: mpsc::Receiver<&'static str>,
    }

    impl Stage {
        /// A player that joins the bus with `status`.
        fn player(&self, name: &'static str, status: &'static str) -> Player {
            let conn = zbus::blocking::connection::Builder::address(self.address.as_str()).unwrap().build().unwrap();
            let player = Player { conn, state: Arc::new(Mutex::new((status, Does::Plays))) };
            player.serve(name, self.asked.clone(), self.read.clone());
            player.conn.request_name(format!("{PREFIX}{name}")).unwrap();
            player
        }

        fn remote(&self, answer: Duration) -> Remote {
            let address = self.address.clone();
            Remote::start(move || zbus::blocking::connection::Builder::address(address.as_str())?.method_timeout(answer).build()).unwrap()
        }

        /// The next `n` players that have answered with their status.
        fn answered(&self, n: usize) -> Vec<&'static str> {
            let mut names: Vec<_> = (0..n).map(|_| self.reads.recv().unwrap()).collect();
            names.sort_unstable();
            names
        }

        /// The player `command` reaches.
        fn press(&self, remote: &Remote, command: Command) -> Asked {
            remote.send(command);
            self.heard.recv().unwrap()
        }
    }

    /// `test` with a bus of its own, ended by the hang guard at most.
    fn on_a_bus(test: impl FnOnce(&Stage) + Send + 'static) {
        let (done, finished) = mpsc::channel();
        let test = std::thread::spawn(move || {
            let dir = crate::test_dir::with_limit("mpris-", 103);
            let address = format!("unix:path={}", dir.path().join("bus").display());
            std::thread::scope(|scope| {
                let (stop, stopped) = async_channel::bounded::<()>(1);
                let (listening, ready) = mpsc::channel();
                let socket = &address;
                scope.spawn(move || {
                    async_io::block_on(async {
                        let mut bus = olo_bus::bus::Bus::for_address(Some(socket)).await.unwrap();
                        listening.send(()).unwrap();
                        futures_lite::future::or(bus.run(), async {
                            let _ = stopped.recv().await;
                            Ok(())
                        })
                        .await
                        .unwrap();
                        bus.cleanup().await.unwrap();
                    });
                });
                ready.recv().expect("private bus startup");
                let ((asked, heard), (read, reads)) = (mpsc::channel(), mpsc::channel());
                test(&Stage { address: address.clone(), asked, heard, read, reads });
                // (The bus stops as `stop` goes, a failed assertion's
                // unwinding too.)
                drop(stop);
            });
            let _ = done.send(());
        });
        match finished.recv_timeout(HANG_GUARD) {
            Ok(()) => test.join().unwrap(),
            Err(mpsc::RecvTimeoutError::Disconnected) => std::panic::resume_unwind(test.join().unwrap_err()),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("hit the hang guard ({HANG_GUARD:?}) on the private bus"),
        }
    }

    /// The media keys go to the player playing, or else to the one that
    /// played last, so the play key resumes what it paused, and a player
    /// played and paused with the mouse in between counts too. Players
    /// are two stand-ins on a bus of the test's own.
    #[test]
    fn a_key_goes_to_the_player_playing_or_else_the_one_that_played_last() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Paused");
            let b = stage.player("b", "Stopped");
            let remote = stage.remote(HANG_GUARD);
            let press = |command| stage.press(&remote, command);

            assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "with none played yet, the one paused");
            b.plays("Playing");
            assert_eq!(press(Command::Next), ("b", "Next"), "the one playing");
            a.plays("Playing");
            assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "of two playing, the one that started last");
            a.plays("Paused");
            assert_eq!(press(Command::PlayPause), ("b", "PlayPause"), "the one playing, over one paused since");
            b.plays("Paused");
            assert_eq!(press(Command::PlayPause), ("b", "PlayPause"), "the one the key paused resumes");
            a.plays("Playing");
            a.plays("Paused");
            assert_eq!(press(Command::PlayPause), ("a", "PlayPause"), "the one played and paused with the mouse since");
            a.leaves("a");
            assert_eq!(press(Command::Previous), ("b", "Previous"), "the one left when the other has gone");
        });
    }

    /// A player that was playing before the thread connected (app_server
    /// was reloaded with music on) and stopped with the mouse since is
    /// the one that played last. Before, the thread knew nothing of it,
    /// and the play key started another player.
    #[test]
    fn a_player_already_playing_at_the_start_counts() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let _b = stage.player("b", "Paused");
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"], "each asked at the start, before any key");
            a.plays("Stopped");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("a", "PlayPause"));
        });
    }

    /// A player that hangs (paused in Activity Monitor) gets no key, and
    /// the next player does. Before, it counted as the one that had just
    /// stopped, so it got every key until it left the bus.
    #[test]
    fn a_player_that_hangs_keeps_no_key_from_the_others() {
        // The one wait of the test, for an answer that never comes. The
        // other player has as long to give its own.
        const ANSWER: Duration = Duration::from_secs(10);
        on_a_bus(|stage| {
            let _b = stage.player("b", "Paused");
            let remote = stage.remote(ANSWER);
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"));

            // It says it plays, and answers nothing.
            let hung = stage.player("hung", "Paused");
            hung.does(Does::Hangs);
            hung.plays("Playing");

            for press in ["first", "second"] {
                assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the {press} key");
            }
        });
    }

    /// A player whose name is on the bus with nothing behind it, or that
    /// refuses to play, doesn't keep the keys from the next player. Before,
    /// its error counted as having just stopped, and each key it failed to
    /// take made it the first choice for the next.
    #[test]
    fn a_player_that_fails_keeps_no_key_from_the_others() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let _b = stage.player("b", "Paused");
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"]);
            a.does(Does::Fails);
            for press in ["first", "second"] {
                assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the {press} key, with a's object gone");
            }

            a.does(Does::Refuses);
            a.plays("Playing");
            a.plays("Paused");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("a", "PlayPause"), "the one that played last, which refuses");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the next key");
        });
    }

    /// What players do while another is slow to answer counts after the
    /// answers they gave before it, and a player that joins meanwhile
    /// counts too. Before, the older answers counted last, and the one that
    /// had joined was forgotten.
    #[test]
    fn what_players_do_during_a_slow_answer_counts_after_their_own() {
        on_a_bus(|stage| {
            let (a, b, slow) = (stage.player("a", "Playing"), stage.player("b", "Paused"), stage.player("slow", "Stopped"));
            let held = slow.state.lock().unwrap();
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"]);
            a.plays("Paused");
            b.plays("Playing");
            b.plays("Paused");
            let c = stage.player("c", "Paused");
            c.plays("Playing");
            c.plays("Paused");
            drop(held);
            assert_eq!(stage.press(&remote, Command::PlayPause), ("c", "PlayPause"), "the one that joined and played last");
            c.leaves("c");
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"), "the one that played last before it");
        });
    }

    /// A player that says only that its status changed is asked for it at
    /// once, so its place among the others is right at the next key.
    #[test]
    fn a_change_announced_without_its_value_counts() {
        on_a_bus(|stage| {
            let (a, b) = (stage.player("a", "Paused"), stage.player("b", "Paused"));
            let remote = stage.remote(HANG_GUARD);
            assert_eq!(stage.answered(2), ["a", "b"]);
            for status in ["Playing", "Paused"] {
                b.announces(status);
                assert_eq!(stage.answered(1), ["b"]);
            }
            assert_eq!(stage.press(&remote, Command::PlayPause), ("b", "PlayPause"));
            assert_eq!(stage.answered(2), ["a", "b"]);
            for status in ["Playing", "Paused"] {
                a.announces(status);
                assert_eq!(stage.answered(1), ["a"]);
            }
            assert_eq!(stage.press(&remote, Command::PlayPause), ("a", "PlayPause"));
        });
    }

    /// What BlueZ hears of the player registered with it.
    #[derive(Debug, PartialEq)]
    enum Heard {
        /// With an adapter: its status, and whether it says BlueZ may send
        /// it play, pause, next and previous.
        Registered {
            adapter: String,
            status: String,
            controls: bool,
        },
        Says(String),
        /// It has left the bus.
        Gone,
    }

    /// A stand-in for BlueZ: adapters with `Media1`, and what the player
    /// registered with them says, told in the order it came.
    struct Bluez {
        conn: Connection,
        adapters: Arc<Mutex<Vec<&'static str>>>,
        player: Arc<Mutex<Option<String>>>,
        heard: mpsc::Receiver<Heard>,
    }

    type Objects = HashMap<zvariant::OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

    impl Bluez {
        fn start(address: &str, adapter: &'static str) -> Bluez {
            let conn = zbus::blocking::connection::Builder::address(address).unwrap().build().unwrap();
            let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
            let changed = format!("type='signal',path='{}',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'", headphones::PATH);
            for rule in [changed.as_str(), "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged'"] {
                dbus.add_match_rule(rule.try_into().unwrap()).unwrap();
            }
            let (adapters, player, (tell, heard)) = (Arc::new(Mutex::new(vec![adapter])), Arc::new(Mutex::new(None::<String>)), mpsc::channel());
            let (c, known, registered) = (conn.clone(), adapters.clone(), player.clone());
            let messages = zbus::blocking::MessageIterator::from(&conn);
            std::thread::spawn(move || {
                for msg in messages.flatten() {
                    let header = msg.header();
                    let (member, sender) = (header.member().map(|m| m.to_string()).unwrap_or_default(), header.sender().map(|s| s.to_string()).unwrap_or_default());
                    let heard = match (msg.message_type(), member.as_str()) {
                        (zbus::message::Type::MethodCall, "GetManagedObjects") => {
                            let objects: Objects =
                                known.lock().unwrap().iter().map(|a| (zvariant::ObjectPath::try_from(*a).unwrap().into(), HashMap::from([("org.bluez.Media1".to_owned(), HashMap::new())]))).collect();
                            let _ = c.reply(&header, &objects);
                            None
                        }
                        (zbus::message::Type::MethodCall, "RegisterPlayer") => {
                            let (_, properties) = msg.body().deserialize::<(zvariant::OwnedObjectPath, HashMap<String, OwnedValue>)>().unwrap();
                            let said = |p: &str| properties.get(p).cloned();
                            let controls = ["CanControl", "CanPlay", "CanPause", "CanGoNext", "CanGoPrevious"].iter().all(|p| said(p).and_then(|v| bool::try_from(v).ok()) == Some(true));
                            *registered.lock().unwrap() = Some(sender);
                            let _ = c.reply(&header, &());
                            let status = said("PlaybackStatus").and_then(|v| String::try_from(v).ok()).unwrap_or_default();
                            Some(Heard::Registered { adapter: header.path().unwrap().to_string(), status, controls })
                        }
                        (zbus::message::Type::Signal, "PropertiesChanged") => {
                            let (_, changed, _) = msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>().unwrap();
                            changed.get("PlaybackStatus").cloned().map(|v| Heard::Says(String::try_from(v).unwrap()))
                        }
                        (zbus::message::Type::Signal, "NameOwnerChanged") => {
                            let (name, _, owner) = msg.body().deserialize::<(String, String, String)>().unwrap();
                            (owner.is_empty() && registered.lock().unwrap().as_deref() == Some(name.as_str())).then_some(Heard::Gone)
                        }
                        _ => None,
                    };
                    if let Some(heard) = heard {
                        let _ = tell.send(heard);
                    }
                }
            });
            conn.request_name("org.bluez").unwrap();
            Bluez { conn, adapters, player, heard }
        }

        fn heard(&self) -> Heard {
            self.heard.recv().unwrap()
        }

        /// The next registration's adapter, status and controls.
        fn registered(&self) -> (String, String, bool) {
            match self.heard() {
                Heard::Registered { adapter, status, controls } => (adapter, status, controls),
                other => panic!("expected a registration, heard {other:?}"),
            }
        }

        /// What it hears until the player says `status`, at registration or
        /// after.
        fn until(&self, status: &str) {
            loop {
                match self.heard() {
                    Heard::Registered { status: said, .. } | Heard::Says(said) if said == status => return,
                    Heard::Gone => panic!("the player left before it said {status}"),
                    _ => {}
                }
            }
        }

        /// The headphones taken off (`Pause`) or put back on (`Play`).
        fn sends(&self, method: &str) {
            let player = self.player.lock().unwrap().clone().expect("a player registered");
            self.conn.call_method(Some(player.as_str()), headphones::PATH, Some(PLAYER), method, &()).unwrap();
        }

        fn adds(&self, adapter: &'static str) {
            self.adapters.lock().unwrap().push(adapter);
            let interfaces: HashMap<&str, HashMap<&str, zvariant::Value<'_>>> = HashMap::from([("org.bluez.Media1", HashMap::new())]);
            self.conn.emit_signal(None::<&str>, "/", "org.freedesktop.DBus.ObjectManager", "InterfacesAdded", &(zvariant::ObjectPath::try_from(adapter).unwrap(), interfaces)).unwrap();
        }

        /// Gone as when bluetoothd stops (Olo Doctor restarts it).
        fn stops(&self) {
            self.conn.release_name("org.bluez").unwrap();
        }
    }

    /// Headphones with a wear sensor pause what they are told plays when
    /// taken off, and play it again when put back on. Before, nothing
    /// told them, and taking them off did nothing (a Bowers & Wilkins
    /// Px8, 2026-12-26). The player stays registered when BlueZ starts
    /// again or an adapter comes, says Stopped when the one playing leaves
    /// the bus, and leaves BlueZ when turned off.
    #[test]
    fn headphones_pause_what_plays_and_play_it_again() {
        on_a_bus(|stage| {
            let a = stage.player("a", "Playing");
            let mut remote = stage.remote(HANG_GUARD);
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            remote.headphones(true);
            let (adapter, _, controls) = bluez.registered();
            assert_eq!((adapter.as_str(), controls), ("/org/bluez/hci0", true), "registered, with its controls");
            bluez.until("Playing");

            bluez.sends("Pause");
            assert_eq!(stage.heard.recv().unwrap(), ("a", "Pause"), "taken off, the player playing pauses");
            a.plays("Paused");
            assert_eq!(bluez.heard(), Heard::Says("Paused".into()));
            bluez.sends("Play");
            assert_eq!(stage.heard.recv().unwrap(), ("a", "Play"), "put back on, it plays again");
            a.plays("Playing");
            assert_eq!(bluez.heard(), Heard::Says("Playing".into()));

            bluez.stops();
            let bluez = Bluez::start(&stage.address, "/org/bluez/hci0");
            assert_eq!(bluez.registered(), ("/org/bluez/hci0".into(), "Playing".into(), true), "BlueZ started again");
            bluez.adds("/org/bluez/hci1");
            assert_eq!(bluez.registered(), ("/org/bluez/hci1".into(), "Playing".into(), true), "an adapter that came");

            a.leaves("a");
            assert_eq!(bluez.heard(), Heard::Says("Stopped".into()), "the player playing has left");
            remote.headphones(false);
            assert_eq!(bluez.heard(), Heard::Gone, "turned off");
        });
    }
}
