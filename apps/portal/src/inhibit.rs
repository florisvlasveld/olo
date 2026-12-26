//! Keeping the screens awake for apps: during a call, a video, a
//! presentation. Two ways in, both here: the Inhibit portal
//! (`org.freedesktop.impl.portal.Inhibit`: an inhibition lasts until the
//! portal closes its request object), and `org.freedesktop.ScreenSaver`
//! (what Chromium's and Electron's wake locks, and older apps, call: a
//! cookie, until UnInhibit or the caller leaves the bus). Each one holds
//! a connection to app_server open with `KeepAwake`, which keeps the
//! screens from dimming, sleeping or locking until it closes; app_server
//! counts them with the app inhibitors (Deskbar's cup shows them).
//!
//! A hold outlasts both programs. app_server closes its connections when
//! it restarts, and is asked again ([`Holds::stay`]). Unless a screen is
//! shared, the kit then has olo-portal start again in place too, as it
//! does when olo-portal's own file is replaced, and the holds go with it
//! ([`Holds::hand_over`]).

use olo_sync::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    hash::{BuildHasher as _, RandomState},
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

use zbus::{
    Connection, fdo,
    message::Header,
    names::OwnedUniqueName,
    object_server::ResponseDispatchNotifier,
    zvariant::{OwnedObjectPath, OwnedValue},
};

use crate::session::Registry;

/// Inhibition flags (bits): logging out, switching user, suspending, idle.
const SUSPEND: u32 = 4;
const IDLE: u32 = 8;

/// How long a call may take to get its hold: the owner check, the wait
/// for a worker and app_server's answer together. A D-Bus caller gives up
/// after 25 s. A hold granted later would have a cookie that nobody was
/// given.
const ANSWER: Duration = Duration::from_secs(10);

/// How soon app_server is asked again if it isn't there. For a hold it has
/// granted before, the wait doubles each time, up to the longest. A first
/// grant has [`ANSWER`] and no more.
const AGAIN: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(32);

/// How long the hand-over waits for cookies on their way to their callers.
pub const COOKIES_OUT: Duration = Duration::from_secs(1);

/// A connection to app_server keeping the screens awake while it lives.
struct Awake(UnixStream);

impl Awake {
    /// Connecting can take a while too, so `wanted` is asked before and
    /// after. Asking lights a sleeping display.
    fn keep(why: impl FnOnce() -> String, deadline: Instant, wanted: impl Fn() -> bool) -> Result<Option<Awake>, olo_protocol::ClientError> {
        if !wanted() {
            return Ok(None);
        }
        let why = why();
        let mut c = olo_protocol::Client::connect_until(deadline)?;
        if !wanted() {
            return Ok(None);
        }
        c.request(&olo_protocol::Request::KeepAwake { why, sleep_only: false })?;
        c.clear_deadline()?;
        Ok(Some(Awake(c.closer()?)))
    }

    /// Waits until the connection has closed, from either end.
    fn closed(&self) -> std::io::Result<impl Future<Output = std::io::Result<()>> + use<>> {
        let connection = async_io::Async::new_nonblocking(self.0.try_clone()?)?;
        Ok(async move { connection.readable().await })
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // (`closed` has the connection too.)
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// The holds asked for in either way, by cookie. A hold is here before
/// app_server is asked for it, so that a caller who lets go or leaves
/// meanwhile ends it.
#[derive(Default, Clone)]
pub struct Holds(Arc<Mutex<Table>>);

#[derive(Serialize, Deserialize)]
struct Table {
    last: u32,
    holds: HashMap<u32, Hold>,
    /// There once the next process has been given the holds. Until this one
    /// goes on after all, which closes the channel, nothing is added here
    /// and no caller is told that a hold has ended.
    #[serde(skip)]
    handed_over: Option<(async_channel::Sender<()>, async_channel::Receiver<()>)>,
}

impl Default for Table {
    /// An app can still have a cookie from a portal that crashed. The
    /// first one here is random, so that letting go of that one doesn't
    /// end another app's hold.
    fn default() -> Self {
        Table { last: (RandomState::new().hash_one(0) >> 33) as u32, holds: HashMap::new(), handed_over: None }
    }
}

#[derive(Serialize, Deserialize)]
struct Hold {
    /// Who asked. The hold ends when this connection leaves the bus.
    owner: OwnedUniqueName,
    /// Where its [`Held`] is, for the portal's.
    request: Option<OwnedObjectPath>,
    /// The program (its id, for the portal's) and its reason.
    app: String,
    reason: String,
    /// Until when app_server may grant it for the first time. None once it
    /// has.
    #[serde(with = "monotonic")]
    first: Option<Instant>,
    /// Closes once the reply to a program is sent: until then it has no
    /// cookie to let go of the hold with. None for the portal's.
    #[serde(skip)]
    replied: Option<async_channel::Receiver<()>>,
    /// None until app_server answers, and if it refuses.
    #[serde(skip)]
    awake: Option<Awake>,
}

/// An `Instant` can't be stored, so the time on its clock goes over. That
/// clock, CLOCK_MONOTONIC, goes on while olo-portal starts again.
mod monotonic {
    use super::*;

    fn now() -> Duration {
        let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `now` is ours to write to.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    }

    pub fn serialize<S: serde::Serializer>(until: &Option<Instant>, to: S) -> Result<S::Ok, S::Error> {
        until.map(|until| now() + until.saturating_duration_since(Instant::now())).serialize(to)
    }

    pub fn deserialize<'a, D: serde::Deserializer<'a>>(from: D) -> Result<Option<Instant>, D::Error> {
        let until = Option::<Duration>::deserialize(from)?;
        Ok(until.map(|until| Instant::now() + until.saturating_sub(now()).min(ANSWER)))
    }
}

/// What this process leaves for the next one in its place.
#[derive(Serialize, Deserialize)]
struct Left<T> {
    wake_locks: T,
}

impl Holds {
    /// A cookie that no hold has, for [`begin`](Self::begin).
    fn cookie(&self) -> u32 {
        let mut table = self.0.lock().unwrap();
        loop {
            table.last = table.last.wrapping_add(1).max(1);
            if !table.holds.contains_key(&table.last) {
                return table.last;
            }
        }
    }

    /// Record a hold. Its `request` is exported already: `end` removes
    /// both, and can come as soon as the hold is here. False once the
    /// holds are handed over: the next process wouldn't know of it.
    fn begin(&self, cookie: u32, hold: Hold) -> bool {
        let mut table = self.0.lock().unwrap();
        if table.handed_over.is_some() {
            return false;
        }
        table.holds.insert(cookie, hold);
        true
    }

    fn has(&self, cookie: u32) -> bool {
        self.0.lock().unwrap().holds.contains_key(&cookie)
    }

    /// What app_server is told: the program and its reason, those there
    /// are. (The program's name can take reading files.)
    fn why(&self, cookie: u32) -> String {
        let hold = self.0.lock().unwrap().holds.get(&cookie).map(|hold| (hold.request.is_some(), hold.app.clone(), hold.reason.clone()));
        let Some((is_id, app, reason)) = hold else { return String::new() };
        let app = if is_id { crate::app_name(&app) } else { app };
        [app, reason].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(": ")
    }

    /// Get a new hold from app_server. False when it has ended meanwhile,
    /// its time is over or app_server doesn't take it.
    async fn keep(&self, conn: &Connection, cookie: u32) -> bool {
        let Some(owner) = self.0.lock().unwrap().holds.get(&cookie).map(|hold| hold.owner.clone()) else { return false };
        // The owner might have left before `begin`. If it leaves after
        // this check, `left` finds the hold.
        match Registry::connected(conn, &owner).await {
            Ok(true) => {}
            result => {
                if let Err(e) = result {
                    tracing::warn!("portal: couldn't check who asked to keep awake: {e}");
                }
                self.end(conn, cookie).await;
                return false;
            }
        }
        let kept = self.get(cookie).await;
        if kept {
            conn.executor().spawn(self.clone().stay(cookie), "portal-awake").detach();
        }
        kept
    }

    /// Get a hold from app_server, asking again while it isn't there. False
    /// if app_server refuses, stays away too long or the hold has ended.
    async fn get(&self, cookie: u32) -> bool {
        let mut wait = AGAIN;
        loop {
            let Some(first) = self.0.lock().unwrap().holds.get(&cookie).map(|hold| hold.first) else { return false };
            let e = match self.ask(cookie, first).await {
                Ok(kept) => return kept,
                Err(e) => e,
            };
            if matches!(e, olo_protocol::ClientError::Server(_)) || first.is_some_and(|until| until <= Instant::now()) || wait > LONGEST {
                tracing::warn!("portal: app_server won't keep awake: {e}");
                return false;
            }
            async_io::Timer::after(wait).await;
            if first.is_none() {
                wait *= 2;
            }
        }
    }

    /// Ask app_server for a hold, on a worker. Workers can be busy for as
    /// long as a person takes to pick a colour, and the hold can end or a
    /// `first` grant be too late meanwhile (false). A hold granted before
    /// is never too late, and its time to answer starts on the worker.
    async fn ask(&self, cookie: u32, first: Option<Instant>) -> Result<bool, olo_protocol::ClientError> {
        let holds = self.clone();
        let in_time = move || first.is_none_or(|until| Instant::now() < until);
        let ask = move || Awake::keep(|| holds.why(cookie), first.unwrap_or_else(|| Instant::now() + ANSWER), || in_time() && holds.has(cookie));
        let Some(awake) = blocking::unblock(ask).await? else { return Ok(false) };
        let mut table = self.0.lock().unwrap();
        // If the hold has ended or this is too late, its connection closes
        // here.
        let Some(hold) = table.holds.get_mut(&cookie).filter(|_| in_time()) else { return Ok(false) };
        hold.awake = Some(awake);
        hold.first = None;
        Ok(true)
    }

    /// Keep a hold that its caller has until it ends. app_server closes
    /// the connection when it restarts, and the next one is asked. One
    /// call for each hold: a second would replace the first's connection,
    /// and the first would then ask again.
    async fn stay(self, cookie: u32) {
        loop {
            let closed = match self.0.lock().unwrap().holds.get(&cookie) {
                Some(hold) => hold.awake.as_ref().map(Awake::closed),
                None => return,
            };
            if let Some(closed) = closed {
                let closed = async { closed?.await };
                if let Err(e) = closed.await {
                    tracing::warn!("portal: a wake lock won't outlast app_server: {e}");
                    return;
                }
            }
            if !self.get(cookie).await {
                return;
            }
        }
    }

    async fn end(&self, conn: &Connection, cookie: u32) {
        let hold = self.0.lock().unwrap().holds.remove(&cookie);
        self.ended(conn, hold).await;
    }

    /// End a hold for its caller, who is told so when this returns. Once
    /// the next process has been given the hold, it returns only if this
    /// one goes on after all. Otherwise the bus answers with an error.
    async fn let_go(&self, conn: &Connection, cookie: u32) {
        loop {
            let hold = {
                let mut table = self.0.lock().unwrap();
                match &table.handed_over {
                    Some((_, goes_on)) => Err(goes_on.clone()),
                    None => Ok(table.holds.remove(&cookie)),
                }
            };
            match hold {
                Ok(hold) => return self.ended(conn, hold).await,
                Err(goes_on) => _ = goes_on.recv().await,
            }
        }
    }

    async fn ended(&self, conn: &Connection, hold: Option<Hold>) {
        if let Some(path) = hold.and_then(|hold| hold.request)
            && let Err(e) = conn.object_server().remove::<Held, _>(path.as_ref()).await
        {
            tracing::warn!("portal: couldn't remove the request {path}: {e}");
        }
    }

    /// The connection `owner` left the bus, and its holds end.
    async fn left(&self, conn: &Connection, owner: &str) {
        let cookies: Vec<u32> = self.0.lock().unwrap().holds.iter().filter(|(_, hold)| hold.owner.as_str() == owner).map(|(cookie, _)| *cookie).collect();
        for cookie in cookies {
            self.end(conn, cookie).await;
        }
    }

    /// The holds, for the process that starts in this one's place. This
    /// one takes no more, unless it goes on after all
    /// ([`carry_on`](Self::carry_on)). It waits `within` this time for
    /// cookies on their way to their programs, and ends the hold of a
    /// program whose cookie hasn't left by then.
    pub fn hand_over(&self, within: Duration) -> Option<String> {
        let replied: Vec<_> = {
            let mut table = self.0.lock().unwrap();
            table.handed_over = Some(async_channel::bounded(1));
            // (Before the first grant the reply is that there is no hold.)
            table.holds.retain(|_, hold| hold.request.is_some() || hold.first.is_none());
            table.holds.values().filter_map(|hold| hold.replied.clone()).collect()
        };
        let all = async {
            for replied in replied {
                _ = replied.recv().await;
            }
        };
        let late = async { _ = async_io::Timer::after(within).await };
        zbus::block_on(futures_lite::future::or(all, late));
        let mut table = self.0.lock().unwrap();
        table.holds.retain(|_, hold| hold.replied.as_ref().is_none_or(|replied| replied.is_closed()));
        serde_json::to_string(&Left { wake_locks: &*table }).map_err(|e| tracing::warn!("portal: couldn't hand over the wake locks: {e}")).ok()
    }

    /// The next process didn't start.
    pub fn carry_on(&self) {
        self.0.lock().unwrap().handed_over = None;
    }

    /// The holds that the process before handed over, if there was one.
    pub fn taken_over(left: Option<String>) -> Holds {
        let Some(left) = left else { return Holds::default() };
        match serde_json::from_str::<Left<Table>>(&left) {
            Ok(left) => Holds(Arc::new(Mutex::new(left.wake_locks))),
            Err(e) => {
                tracing::warn!("portal: couldn't take over the wake locks: {e}");
                Holds::default()
            }
        }
    }

    /// The cookies of the holds taken over, for [`resume`](Self::resume).
    /// Callers can ask for more as soon as the portal is on the bus.
    pub fn cookies(&self) -> Vec<u32> {
        self.0.lock().unwrap().holds.keys().copied().collect()
    }

    /// Another service has the ScreenSaver name now, so the programs among
    /// the holds `taken` over can't let go of theirs here any more.
    pub fn end_programs(&self, taken: &[u32]) {
        self.0.lock().unwrap().holds.retain(|cookie, hold| hold.request.is_some() || !taken.contains(cookie));
    }

    /// The requests taken over, to export before the portal has its name.
    pub fn requests(&self) -> Vec<(OwnedObjectPath, Held)> {
        let table = self.0.lock().unwrap();
        table.holds.iter().filter_map(|(cookie, hold)| Some((hold.request.clone()?, Held { holds: self.clone(), cookie: *cookie }))).collect()
    }

    /// Get the holds taken over from app_server again, those still wanted.
    /// Nobody was there to hear of one that ended meanwhile, so this comes
    /// after the portal has its names back and hears of the rest. A request
    /// that app_server never granted in time stays for its Close alone.
    pub fn resume(&self, conn: &Connection, taken: Vec<u32>) {
        for cookie in taken {
            let Some((owner, request)) = self.0.lock().unwrap().holds.get(&cookie).map(|hold| (hold.owner.clone(), hold.request.clone())) else { continue };
            let (holds, bus) = (self.clone(), conn.clone());
            let resume = async move {
                if still_wanted(&bus, &owner, request.as_ref()).await {
                    drop(bus);
                    holds.stay(cookie).await;
                } else {
                    holds.end(&bus, cookie).await;
                }
            };
            conn.executor().spawn(resume, "portal-awake").detach();
        }
    }
}

/// Whether the caller of a hold is still on the bus and, for the
/// portal's, still has the request. xdg-desktop-portal closes its own when
/// the app lets go or leaves, and doesn't tell a backend that was away.
/// An unclear answer keeps the hold.
async fn still_wanted(conn: &Connection, owner: &OwnedUniqueName, request: Option<&OwnedObjectPath>) -> bool {
    match Registry::connected(conn, owner).await {
        Ok(connected) if !connected || request.is_none() => return connected,
        Ok(_) => {}
        Err(e) => tracing::warn!("portal: couldn't check who asked to keep awake: {e}"),
    }
    let Some(request) = request else { return true };
    let answer = async { Some(conn.call_method(Some(owner), request, Some("org.freedesktop.DBus.Introspectable"), "Introspect", &()).await) };
    let late = async {
        async_io::Timer::after(ANSWER).await;
        None
    };
    match futures_lite::future::or(answer, late).await {
        Some(Ok(reply)) => reply.body().deserialize::<&str>().map_or(true, |objects| objects.contains("\"org.freedesktop.portal.Request\"")),
        Some(Err(zbus::Error::MethodError(name, ..))) => name.as_str() != "org.freedesktop.DBus.Error.UnknownObject",
        _ => true,
    }
}

/// `org.freedesktop.impl.portal.Inhibit`.
pub struct Inhibit {
    pub registry: Registry,
    pub holds: Holds,
}

// A Close can come right behind its Inhibit, and zbus looks for the
// request's object as soon as it takes up the Close. With `spawn = false`
// it finishes each call here before it takes up the next. So nothing here
// may wait for app_server, for files or for a reply from the bus. The
// portal's other calls would wait too, and with 64 of them queued zbus
// no longer reads the reply.
#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit", spawn = false)]
impl Inhibit {
    #[allow(clippy::too_many_arguments)]
    async fn inhibit(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        _window: String,
        flags: u32,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        let deadline = Instant::now() + ANSWER;
        if flags & (SUSPEND | IDLE) == 0 {
            return Ok(());
        }
        let Some(owner) = header.sender() else { return Ok(()) };
        let reason = options.get("reason").and_then(|v| String::try_from(v.try_clone().ok()?).ok()).unwrap_or_default();
        let cookie = self.holds.cookie();
        match conn.object_server().at(handle.as_ref(), Held { holds: self.holds.clone(), cookie }).await {
            Ok(true) => {}
            result => {
                tracing::warn!("portal: couldn't export the request {handle}: {result:?}");
                return Ok(());
            }
        }
        // Kept until the portal closes the request (the app let go, or
        // left), or leaves the bus itself.
        let hold = Hold { owner: owner.to_owned().into(), request: Some(handle.clone()), app: app_id, reason, first: Some(deadline), replied: None, awake: None };
        if !self.holds.begin(cookie, hold) {
            let _ = conn.object_server().remove::<Held, _>(handle.as_ref()).await;
            return Err(fdo::Error::Failed("Olo's portal is starting again.".into()));
        }
        let (holds, bus) = (self.holds.clone(), conn.clone());
        let keep = async move { holds.keep(&bus, cookie).await };
        conn.executor().spawn(keep, "portal-inhibit").detach();
        Ok(())
    }

    /// Session state isn't reported (logging out isn't held up).
    async fn create_monitor(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _window: String,
        #[zbus(connection)] conn: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> u32 {
        // The frontend calls Session.Close even on failure. A monitor
        // grants nothing and never holds a wake lock.
        self.registry.refuse(conn, header, &session_handle).await;
        2
    }

    fn query_end_response(&self, _session_handle: OwnedObjectPath) {}

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }
}

/// The request an inhibition lives in. It stays if app_server refuses the
/// hold, since the frontend passes an error from Close on to the app.
pub struct Held {
    holds: Holds,
    cookie: u32,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Held {
    async fn close(&self, #[zbus(connection)] conn: &Connection) {
        self.holds.let_go(conn, self.cookie).await;
    }
}

/// `org.freedesktop.ScreenSaver`'s inhibitions.
#[derive(Clone)]
pub struct ScreenSaver(pub Holds);

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    async fn inhibit(&self, application_name: String, reason_for_inhibit: String, #[zbus(connection)] conn: &Connection, #[zbus(header)] header: Header<'_>) -> ResponseDispatchNotifier<u32> {
        let (replying, replied) = async_channel::bounded(1);
        let cookie = match header.sender() {
            Some(owner) => self.hold(conn, owner.to_owned().into(), application_name, reason_for_inhibit, replied).await,
            None => 0,
        };
        let (reply, sent) = ResponseDispatchNotifier::new(cookie);
        let told = async move {
            sent.await;
            drop(replying);
        };
        conn.executor().spawn(told, "portal-replied").detach();
        reply
    }

    async fn un_inhibit(&self, cookie: u32, #[zbus(connection)] conn: &Connection) {
        // (A request of the portal's has no cookie to give.)
        let given = self.0.0.lock().unwrap().holds.get(&cookie).is_some_and(|hold| hold.request.is_none());
        if given {
            self.0.let_go(conn, cookie).await;
        }
    }

    fn get_active(&self) -> bool {
        false
    }

    fn get_active_time(&self) -> u32 {
        0
    }

    fn simulate_user_activity(&self) {}
}

impl ScreenSaver {
    /// The cookie of a new hold, or 0 if there is none.
    async fn hold(&self, conn: &Connection, owner: OwnedUniqueName, app: String, reason: String, replied: async_channel::Receiver<()>) -> u32 {
        let deadline = Instant::now() + ANSWER;
        let cookie = self.0.cookie();
        if !self.0.begin(cookie, Hold { owner, request: None, app, reason, first: Some(deadline), replied: Some(replied), awake: None }) {
            return 0;
        }
        let kept = self.0.keep(conn, cookie);
        // The caller is answered in time even if every worker is busy.
        let late = async {
            async_io::Timer::at(deadline).await;
            tracing::warn!("portal: a wake lock wasn't granted in time");
            false
        };
        if !futures_lite::future::or(kept, late).await {
            self.0.end(conn, cookie).await;
            return 0;
        }
        cookie
    }
}

/// Serve `org.freedesktop.ScreenSaver` on `conn` (both paths apps use),
/// if no one else has the name.
pub fn serve_screensaver(conn: &zbus::blocking::Connection, saver: ScreenSaver) -> zbus::Result<()> {
    for path in ["/org/freedesktop/ScreenSaver", "/ScreenSaver"] {
        conn.object_server().at(path, saver.clone())?;
    }
    let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
    match conn.request_name_with_flags("org.freedesktop.ScreenSaver", flags)? {
        zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner => {}
        _ => return Err(zbus::Error::NameTaken),
    }
    Ok(())
}

/// End the holds and sessions of a connection that leaves the bus. Watch
/// before taking a name on it, even if another service already owns
/// ScreenSaver.
pub fn watch_owners(conn: &zbus::blocking::Connection, holds: Holds, registry: Registry) -> zbus::Result<()> {
    let bus = conn.inner().clone();
    let dbus = zbus::blocking::fdo::DBusProxy::new(conn)?;
    let changes = dbus.receive_name_owner_changed()?;
    std::thread::Builder::new()
        .name("portal-owners".into())
        .spawn(move || {
            for change in changes {
                if let Ok(args) = change.args()
                    && args.new_owner().is_none()
                    && args.name().starts_with(':')
                {
                    zbus::block_on(holds.left(&bus, args.name()));
                    registry.left(&bus, args.name());
                }
            }
        })
        .map_err(|e| zbus::Error::Failure(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        portal,
        session_tests::{WORKERS, on_a_private_bus},
    };
    use std::{
        io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _},
        os::{fd::AsRawFd as _, unix::net::UnixListener},
        sync::{
            Barrier,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
    };
    use zbus::{
        Message,
        blocking::{Connection, MessageIterator, Proxy, connection::Builder},
        message::Type,
        zvariant::DynamicType,
    };

    const INHIBIT: &str = "org.freedesktop.impl.portal.Inhibit";
    const REQUEST: &str = "org.freedesktop.impl.portal.Request";
    const SAVER: &str = "org.freedesktop.ScreenSaver";

    #[test]
    #[ignore = "live: wake locks on a private olo-bus"]
    fn a_wake_lock_ends_with_its_request_and_its_caller() {
        on_a_private_bus(exercise);
    }

    #[test]
    #[ignore = "live: wake locks through restarts on a private olo-bus"]
    fn a_wake_lock_outlasts_app_server_and_the_portal() {
        on_a_private_bus(restarts);
    }

    #[test]
    #[ignore = "live: a wake lock's cookie through a restart on a private olo-bus"]
    fn a_wake_lock_is_handed_over_if_its_caller_has_the_cookie() {
        on_a_private_bus(cookies);
    }

    /// app_server's socket.
    struct Display(UnixListener);

    impl Display {
        fn new() -> Display {
            Display(UnixListener::bind(olo_protocol::socket_path().unwrap()).unwrap())
        }

        /// The next KeepAwake (settings and notifications are turned away,
        /// and some connections ask for nothing).
        fn next(&self) -> (String, Asked) {
            loop {
                let mut socket = BufReader::new(self.0.accept().unwrap().0);
                let mut line = String::new();
                socket.read_line(&mut line).unwrap();
                if let Ok(olo_protocol::Request::KeepAwake { why, .. }) = serde_json::from_str(&line) {
                    return (why, Asked(socket));
                }
            }
        }

        /// The next for `reason`. Earlier cases' late ones are turned away.
        fn asked(&self, reason: &str) -> Asked {
            loop {
                let (why, socket) = self.next();
                if why == reason {
                    return socket;
                }
            }
        }

        /// One for each of `reasons`, which can come in any order, and
        /// nothing else.
        fn each<const N: usize>(&self, reasons: [&str; N]) -> [Asked; N] {
            let mut asked: HashMap<String, Asked> = HashMap::new();
            while asked.len() < N {
                let (why, socket) = self.next();
                assert!(reasons.contains(&why.as_str()), "app_server was asked for {why}");
                assert!(asked.insert(why, socket).is_none(), "app_server was asked twice");
            }
            reasons.map(|reason| asked.remove(reason).unwrap())
        }

        /// How many connections may wait to be accepted, and one more.
        fn queue(&self, length: i32) {
            // SAFETY: the socket is ours and stays open.
            assert_eq!(unsafe { libc::listen(self.0.as_raw_fd(), length) }, 0);
        }
    }

    /// Said before each wait, so the hang guard's end has a place.
    fn step(what: &str) {
        eprintln!("wake locks: {what}");
    }

    fn connect() -> Connection {
        Builder::address(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap().as_str()).unwrap().build().unwrap()
    }

    fn serve(holds: Holds) -> Connection {
        portal::serve(Some(&std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap()), |_| {}, holds).unwrap()
    }

    /// A portal's way to the bus, which can get stuck.
    struct Line {
        address: String,
        stop: Arc<AtomicBool>,
        stopped: mpsc::Receiver<()>,
        go_on: mpsc::Sender<()>,
    }

    impl Line {
        fn new() -> Line {
            let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
            let bus = bus.strip_prefix("unix:path=").unwrap().to_owned();
            let line = format!("{bus}-line");
            let listener = UnixListener::bind(&line).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let ((stopping, stopped), (go_on, going_on)) = (mpsc::channel(), mpsc::channel());
            let stops = stop.clone();
            std::thread::spawn(move || {
                let mut portal = listener.accept().unwrap().0;
                let mut bus = UnixStream::connect(bus).unwrap();
                let (mut from, mut to) = (bus.try_clone().unwrap(), portal.try_clone().unwrap());
                std::thread::spawn(move || std::io::copy(&mut from, &mut to));
                let mut some = [0; 4096];
                while let Ok(n @ 1..) = portal.read(&mut some) {
                    // (The portal sends other messages too, before the long one.)
                    if some[..n].iter().all(|byte| *byte == b'x') && stops.swap(false, Ordering::SeqCst) {
                        stopping.send(()).unwrap();
                        if going_on.recv().is_err() {
                            break;
                        }
                    }
                    bus.write_all(&some[..n]).unwrap();
                }
                let _ = bus.shutdown(std::net::Shutdown::Both);
                let _ = portal.shutdown(std::net::Shutdown::Both);
            });
            Line { address: format!("unix:path={line}"), stop, stopped, go_on }
        }

        /// Returns once the portal is sending a message too long for the
        /// line, which nothing it sends later can pass.
        fn stop(&self, portal: &Connection) {
            self.stop.store(true, Ordering::SeqCst);
            let portal = portal.clone();
            std::thread::spawn(move || portal.emit_signal(None::<&str>, "/", "org.example.Long", "Message", &"x".repeat(1 << 25)));
            self.stopped.recv().unwrap();
        }
    }

    /// Returns once the bus has seen `who` leave.
    fn off_the_bus(who: Connection) {
        let watching = connect();
        let names = zbus::blocking::fdo::DBusProxy::new(&watching).unwrap();
        let mut changes = names.receive_name_owner_changed().unwrap();
        let name = who.unique_name().unwrap().to_string();
        who.close().unwrap();
        assert!(changes.any(|change| change.args().is_ok_and(|args| args.name().as_str() == name && args.new_owner().is_none())));
    }

    fn send(from: &Connection, to: &str, path: &str, interface: &str, member: &str, body: &(impl serde::Serialize + DynamicType)) -> std::num::NonZeroU32 {
        let call = Message::method_call(path, member).unwrap().destination(to).unwrap().interface(interface).unwrap().build(body).unwrap();
        from.send(&call).unwrap();
        call.primary_header().serial_num()
    }

    fn handle(i: u32) -> String {
        format!("{}/request/example/t{i}", portal::PATH)
    }

    fn inhibit(from: &Connection, handle: &str, reason: &'static str) -> std::num::NonZeroU32 {
        inhibit_by(from, portal::NAME, handle, reason)
    }

    fn inhibit_by(from: &Connection, portal: &str, handle: &str, reason: &'static str) -> std::num::NonZeroU32 {
        let handle = zbus::zvariant::ObjectPath::try_from(handle).unwrap();
        send(from, portal, portal::PATH, INHIBIT, "Inhibit", &(handle, "", "", IDLE, HashMap::from([("reason", portal::value(reason))])))
    }

    fn close(from: &Connection, handle: &str) -> zbus::Result<()> {
        Proxy::new(from, portal::NAME, handle.to_owned(), REQUEST).unwrap().call("Close", &())
    }

    fn ask(from: &Connection, app: &'static str) -> std::thread::JoinHandle<u32> {
        let saver = Proxy::new_owned(from.clone(), SAVER, "/org/freedesktop/ScreenSaver", SAVER).unwrap();
        std::thread::spawn(move || saver.call::<_, _, u32>("Inhibit", &(app, "")).unwrap())
    }

    /// Lets go of holds, and gets the answers when they are wanted.
    struct Caller {
        bus: Connection,
        replies: MessageIterator,
        answers: HashMap<std::num::NonZeroU32, Message>,
    }

    impl Caller {
        fn new() -> Caller {
            let bus = connect();
            Caller { replies: MessageIterator::from(&bus), bus, answers: HashMap::new() }
        }

        /// Returns once the portal has taken up both calls.
        fn let_go(&mut self, cookie: u32, request: u32) -> [std::num::NonZeroU32; 2] {
            let calls = [send(&self.bus, SAVER, "/ScreenSaver", SAVER, "UnInhibit", &cookie), send(&self.bus, portal::NAME, &handle(request), REQUEST, "Close", &())];
            let ping = send(&self.bus, portal::NAME, portal::PATH, "org.freedesktop.DBus.Peer", "Ping", &());
            assert_eq!(self.answer(ping).message_type(), Type::MethodReturn);
            calls
        }

        fn answer(&mut self, call: std::num::NonZeroU32) -> Message {
            loop {
                if let Some(answer) = self.answers.remove(&call) {
                    return answer;
                }
                let message = self.replies.next().unwrap().unwrap();
                if let Some(call) = message.header().reply_serial() {
                    self.answers.insert(call, message);
                }
            }
        }
    }

    /// Waits until the portal has no request at `handle`.
    fn no_request(from: &Connection, handle: String) {
        let request = Proxy::new(from, portal::NAME, handle, "org.freedesktop.DBus.Introspectable").unwrap();
        while request.call::<_, _, String>("Introspect", &()).is_ok() {}
    }

    /// The app's end of a request, as xdg-desktop-portal exports it.
    struct AppRequest;

    #[zbus::interface(name = "org.freedesktop.portal.Request")]
    impl AppRequest {
        fn close(&self) {}
    }

    /// app_server's end of a connection that asked to keep awake.
    struct Asked(BufReader<UnixStream>);

    impl Asked {
        /// (On a slow machine the portal may have given up already.)
        fn grant(&mut self) {
            let _ = writeln!(self.0.get_mut(), "{}", serde_json::to_string(&olo_protocol::Reply::Ok).unwrap());
        }

        fn held(&mut self) -> bool {
            self.0.get_ref().set_nonblocking(true).unwrap();
            let open = matches!(self.0.read_line(&mut String::new()), Err(e) if e.kind() == ErrorKind::WouldBlock);
            self.0.get_ref().set_nonblocking(false).unwrap();
            open
        }

        /// Waits for the portal to let go. Only the harness's hang guard
        /// ends the wait for one that never does.
        fn released(mut self) {
            let end = self.0.read_line(&mut String::new());
            assert!(matches!(&end, Ok(0)) || matches!(&end, Err(e) if e.kind() == ErrorKind::ConnectionReset), "{end:?}");
        }
    }

    fn exercise() {
        let display = Display::new();
        let holds = Holds::default();
        let backend = serve(holds.clone());
        let asked = |reason: &str| display.asked(reason);
        // Returns once the portal has dealt with the departure. It takes
        // them in order, and a witness who leaves next has lost its hold.
        let leave = |who: Connection| {
            let witness = connect();
            let held = ask(&witness, "Witness");
            let mut hold = asked("Witness");
            hold.grant();
            held.join().unwrap();
            off_the_bus(who);
            witness.close().unwrap();
            hold.released();
        };
        let owner = connect();
        let saver = Proxy::new(&owner, SAVER, "/ScreenSaver", SAVER).unwrap();

        // app_server never answers this one (checked at the end).
        let unanswered = ask(&owner, "Stuck");
        let stuck = asked("Stuck");

        step("a hold lasts until UnInhibit");
        let cookie = ask(&owner, "Player");
        let mut wanted = asked("Player");
        wanted.grant();
        let cookie = cookie.join().unwrap();
        assert_ne!(cookie, 0);
        assert!(wanted.held(), "let go while it was wanted");
        saver.call::<_, _, ()>("UnInhibit", &cookie).unwrap();
        wanted.released();

        step("a program leaves while app_server is answering");
        let caller = connect();
        send(&caller, SAVER, "/ScreenSaver", SAVER, "Inhibit", &("sdl-freerdp", "RDP session running"));
        let mut early = asked("sdl-freerdp: RDP session running");
        leave(caller);
        early.grant();
        early.released();

        // The portal can hear that they left before it has taken up their
        // calls. That is a race, so there are many of them. (Connecting to
        // the bus takes a worker too, so app_server is there meanwhile.)
        step("programs leave as soon as they have asked");
        let last = owner.clone();
        let after = std::thread::spawn(move || {
            for _ in 0..200 {
                let caller = connect();
                send(&caller, SAVER, "/ScreenSaver", SAVER, "Inhibit", &("Gone", ""));
                caller.close().unwrap();
            }
            ask(&last, "After them").join().unwrap()
        });
        let mut gone = Vec::new();
        let mut wanted = loop {
            let (why, mut socket) = display.next();
            socket.grant();
            if why != "Gone" {
                break socket;
            }
            gone.push(socket);
        };
        gone.into_iter().for_each(Asked::released);
        assert!(wanted.held(), "let go while it was wanted");
        saver.call::<_, _, ()>("UnInhibit", &after.join().unwrap()).unwrap();
        wanted.released();

        step("an app closes its request while app_server is answering");
        let frontend = connect();
        inhibit(&frontend, &handle(0), "Call");
        let mut early = asked("Call");
        close(&frontend, &handle(0)).expect("Close reaches a request that app_server hasn't answered");
        early.grant();
        early.released();

        step("the Close is right behind the Inhibit");
        let mut replies = MessageIterator::from(&frontend);
        for i in 1..=50 {
            inhibit(&frontend, &handle(i), "Closed at once");
            let closing = send(&frontend, portal::NAME, &handle(i), REQUEST, "Close", &());
            let reply = replies.by_ref().map(Result::unwrap).find(|m| m.header().reply_serial() == Some(closing)).unwrap();
            assert_eq!(reply.message_type(), Type::MethodReturn, "a Close right behind its Inhibit found no request");
        }
        drop(replies);

        // The next frontend can use the same handle.
        step("the frontend stops, and nobody is left to close its requests");
        inhibit(&frontend, &handle(51), "Film");
        let mut orphan = asked("Film");
        orphan.grant();
        leave(frontend);
        orphan.released();
        let frontend = connect();
        inhibit(&frontend, &handle(51), "Film");
        let mut wanted = asked("Film");
        wanted.grant();
        assert!(wanted.held(), "let go while it was wanted");
        close(&frontend, &handle(51)).unwrap();
        wanted.released();

        // The portal can hear that they left while it exports a request.
        // That is a race too, and more likely while other objects come and
        // go. A request left at its handle keeps the next frontend from
        // using it.
        step("frontends leave as soon as they have asked");
        let busy = AtomicBool::new(true);
        std::thread::scope(|scope| {
            for path in ["/busy/a", "/busy/b"] {
                let (busy, server) = (&busy, backend.object_server());
                scope.spawn(move || {
                    while busy.load(Ordering::Relaxed) {
                        server.at(path, Held { holds: Holds::default(), cookie: 0 }).unwrap();
                        server.remove::<Held, _>(path).unwrap();
                    }
                });
            }
            let after = scope.spawn(|| {
                for n in 0..400 {
                    let frontend = connect();
                    for i in 0..4 {
                        inhibit(&frontend, &handle(100 + 4 * n + i), "Gone");
                    }
                    frontend.close().unwrap();
                }
                ask(&owner, "After them").join().unwrap()
            });
            let mut last = asked("After them");
            last.grant();
            saver.call::<_, _, ()>("UnInhibit", &after.join().unwrap()).unwrap();
            last.released();
            leave(connect());
            busy.store(false, Ordering::Relaxed);
        });
        for i in 100..1700 {
            no_request(&owner, handle(i));
        }

        // Calls ahead of it have the portal busy, and more than zbus queues
        // are there behind it once it is taken up. A reply from the bus
        // would be behind them all.
        step("calls queue up behind a CreateMonitor");
        let mut replies = MessageIterator::from(&frontend);
        let (request, session) = (handle(52), format!("{}/session/example/t52", portal::PATH));
        let path = |p: &str| OwnedObjectPath::try_from(p.to_owned()).unwrap();
        let ping = || send(&frontend, portal::NAME, portal::PATH, "org.freedesktop.DBus.Peer", "Ping", &());
        for _ in 0..500 {
            ping();
        }
        send(&frontend, portal::NAME, portal::PATH, INHIBIT, "CreateMonitor", &(path(&request), path(&session), "", ""));
        for _ in 0..500 {
            ping();
        }
        let last = ping();
        replies.find(|m| m.as_ref().unwrap().header().reply_serial() == Some(last)).unwrap().unwrap();
        // (zbus stops reading a connection once 64 messages wait in one of
        // its iterators.)
        drop(replies);

        step("app_server never answers");
        assert_eq!(unanswered.join().unwrap(), 0, "a hold that app_server never granted has no cookie");
        stuck.released();

        // Puts a job on every worker, and returns once they all run one.
        // They take jobs in order, so any before these are done by then.
        let every_worker = |job: fn(&async_channel::Receiver<()>)| {
            let met = Arc::new(Barrier::new(WORKERS + 1));
            let (done, wait) = async_channel::bounded::<()>(1);
            for _ in 0..WORKERS {
                let (met, wait) = (met.clone(), wait.clone());
                blocking::unblock(move || {
                    met.wait();
                    job(&wait);
                })
                .detach();
            }
            met.wait();
            done
        };
        // Nothing gets past these until they are let go.
        let all_busy = || every_worker(|wait| _ = wait.recv_blocking());
        // What app_server has been asked for before `last`, which is asked
        // now.
        let asked_until = |last: &'static str| {
            every_worker(|_| {});
            let cookie = ask(&owner, last);
            let mut reasons = Vec::new();
            loop {
                let (why, mut hold) = display.next();
                if why == last {
                    hold.grant();
                    saver.call::<_, _, ()>("UnInhibit", &cookie.join().unwrap()).unwrap();
                    hold.released();
                    break reasons;
                }
                reasons.push(why);
            }
        };

        // (Whatever the steps before this one left goes first.)
        const NOTHING: Vec<String> = Vec::new();
        asked_until("Before the queue");
        step("holds end while they wait for a worker");
        let workers = all_busy();
        for i in 60..80 {
            inhibit(&frontend, &handle(i), "Ended in the queue");
        }
        for i in 60..80 {
            close(&frontend, &handle(i)).unwrap();
        }
        drop(workers);
        assert_eq!(asked_until("After the queue"), NOTHING, "app_server was asked for a hold that had ended");

        // The portal's request is taken up first, so its time is over too
        // when the program is answered.
        step("every worker is busy until it is too late");
        let program = connect();
        let kept = ask(&program, "Kept");
        let mut hold = asked("Kept");
        hold.grant();
        kept.join().unwrap();
        let workers = all_busy();
        // (app_server restarts, and only a new hold can be too late.)
        drop(hold);
        inhibit(&frontend, &handle(80), "Too late");
        Proxy::new(&frontend, portal::NAME, portal::PATH, "org.freedesktop.DBus.Peer").unwrap().call::<_, _, ()>("Ping", &()).unwrap();
        let left = holds.hand_over(Duration::MAX);
        holds.carry_on();
        assert_eq!(ask(&owner, "Too late").join().unwrap(), 0, "a hold that was never granted has no cookie");
        drop(workers);
        let [mut hold] = display.each(["Kept"]);
        hold.grant();
        off_the_bus(program);
        hold.released();
        assert_eq!(asked_until("After the time limit"), NOTHING, "app_server was asked for a hold too late");
        step("a request's time is over while the next olo-portal starts");
        frontend.object_server().at(handle(80), AppRequest).unwrap();
        off_the_bus(backend);
        let mut calls = MessageIterator::from(&frontend);
        let _next = serve(Holds::taken_over(left));
        // (It asks the frontend about the request first.)
        calls.find(|call| call.as_ref().unwrap().header().member().is_some_and(|member| member == "Introspect")).unwrap().unwrap();
        drop(calls);
        assert_eq!(asked_until("After the restart"), NOTHING, "app_server was asked for a hold too late");
        close(&frontend, &handle(80)).expect("the request stays until its Close");

        step("a hold ends while its worker waits to connect");
        display.queue(0);
        // (One that has closed still has its place in the queue.)
        while olo_protocol::Client::connect_until(Instant::now() + Duration::from_secs(1)).is_ok() {}
        inhibit(&frontend, &handle(81), "Ended in the connect");
        while !a_worker_connects() {}
        close(&frontend, &handle(81)).unwrap();
        display.queue(128);
        assert_eq!(asked_until("After the connect"), NOTHING, "app_server was asked for a hold that had ended");
    }

    /// Whether one of the threads for blocking work is in `connect`.
    fn a_worker_connects() -> bool {
        let connect = libc::SYS_connect.to_string();
        std::fs::read_dir("/proc/self/task").unwrap().flatten().any(|thread| {
            let read = |name: &str| std::fs::read_to_string(thread.path().join(name)).unwrap_or_default();
            read("comm").starts_with("blocking-") && read("syscall").split(' ').next() == Some(&connect)
        })
    }

    fn restarts() {
        let display = Display::new();
        let holds = Holds::default();
        let first = serve(holds.clone());
        let (app, frontend) = (connect(), connect());
        let let_go = |cookie: u32| Proxy::new(&app, SAVER, "/ScreenSaver", SAVER).unwrap().call::<_, _, ()>("UnInhibit", &cookie).unwrap();
        let grant = |holds: &mut [Asked]| holds.iter_mut().for_each(Asked::grant);
        let mut caller = Caller::new();
        for i in 1..=5 {
            frontend.object_server().at(handle(i), AppRequest).unwrap();
        }

        // It does while a screen is shared.
        step("app_server starts again, and olo-portal stays");
        let player = ask(&app, "Player");
        // (app_server goes before it has answered.)
        drop(display.asked("Player"));
        let mut held = vec![display.asked("Player")];
        grant(&mut held);
        let player = player.join().unwrap();
        inhibit(&frontend, &handle(1), "Call");
        drop(display.asked("Call"));
        held.push(display.asked("Call"));
        grant(&mut held[1..]);
        // (The portal's hold has the next number, but isn't a program's.)
        let_go(player + 1);
        assert!(held[1].held(), "a program ended a hold of the portal's");
        drop(held);
        // (The next one is busy at first.)
        drop(display.each(["Player", "Call"]));
        // (Kept to the end: the first portal of this test never exits.)
        let mut before = display.each(["Player", "Call"]);
        grant(&mut before);

        step("the next olo-portal can't start");
        let ended = ask(&app, "Ended");
        let [mut hold] = display.each(["Ended"]);
        hold.grant();
        let ended = ended.join().unwrap();
        inhibit(&frontend, &handle(4), "Closed");
        let [mut closed] = display.each(["Closed"]);
        closed.grant();
        assert!(holds.hand_over(Duration::MAX).is_some());
        assert_eq!(ask(&app, "Between them").join().unwrap(), 0, "the next portal wouldn't know this hold");
        let calls = caller.let_go(ended, 4);
        holds.carry_on();
        for call in calls {
            assert_eq!(caller.answer(call).message_type(), Type::MethodReturn);
        }
        hold.released();
        closed.released();
        let more = ask(&app, "More");
        let [mut hold] = display.each(["More"]);
        hold.grant();
        let_go(more.join().unwrap());
        hold.released();

        step("the next olo-portal takes over");
        let leaving = connect();
        inhibit(&frontend, &handle(2), "Closed meanwhile");
        inhibit(&leaving, &handle(3), "Left meanwhile");
        let mut gone = display.each(["Closed meanwhile", "Left meanwhile"]);
        grant(&mut gone);
        let unanswered = ask(&app, "Unanswered");
        let mut late = display.asked("Unanswered");
        inhibit(&frontend, &handle(4), "In time");
        let waiting = display.asked("In time");
        let left = holds.hand_over(Duration::MAX);
        late.grant();
        assert_eq!(unanswered.join().unwrap(), 0, "the next portal wouldn't know this hold");
        let calls = caller.let_go(player, 1);
        off_the_bus(first);
        for call in calls {
            assert_eq!(caller.answer(call).message_type(), Type::Error, "a caller was told that a hold had ended, and the next portal has it");
        }
        off_the_bus(leaving);
        frontend.object_server().remove::<AppRequest, _>(handle(2)).unwrap();
        let second = serve(Holds::taken_over(left));
        let [mut players, mut call, mut in_time] = display.each(["Player", "Call", "In time"]);
        players.grant();
        call.grant();
        in_time.grant();
        no_request(&app, handle(2));
        no_request(&app, handle(3));
        let other = ask(&app, "Other");
        let [mut others] = display.each(["Other"]);
        others.grant();
        let other = other.join().unwrap();
        let_go(ended);
        let_go(player);
        players.released();
        assert!(call.held() && others.held() && in_time.held(), "let go while they were wanted");
        close(&frontend, &handle(1)).expect("the frontend can close a request from before");
        call.released();
        let_go(other);
        others.released();

        step("olo-portal crashes, and an app still has its cookie");
        off_the_bus(second);
        let third = serve(Holds::default());
        let fresh = ask(&app, "Fresh");
        let [mut hold] = display.each(["Fresh"]);
        hold.grant();
        let fresh = fresh.join().unwrap();
        let_go(player);
        assert!(hold.held(), "an old cookie ended another app's hold");
        let_go(fresh);
        hold.released();

        // It can be called by the connection's own name before it has the
        // others, while it still takes over the holds.
        step("apps ask as soon as olo-portal is on the bus");
        let mut portal = third;
        for _ in 0..5 {
            off_the_bus(portal);
            let mut joined = zbus::blocking::fdo::DBusProxy::new(&app).unwrap().receive_name_owner_changed().unwrap();
            let asking = frontend.clone();
            let early = std::thread::spawn(move || {
                let name = joined.find_map(|change| change.args().ok()?.new_owner().as_ref().map(|name| name.to_string())).unwrap();
                inhibit_by(&asking, &name, &handle(5), "Early");
            });
            portal = serve(Holds::default());
            early.join().unwrap();
            // (Not granted yet, so that a second one would be asked for.)
            let [mut hold] = display.each(["Early"]);
            let after = ask(&app, "After it");
            let [mut last] = display.each(["After it"]);
            last.grant();
            let_go(after.join().unwrap());
            last.released();
            hold.grant();
            assert!(hold.held(), "let go while it was wanted");
            close(&frontend, &handle(5)).unwrap();
            hold.released();
        }

        // Nobody could let go of the program's hold here any more.
        step("another service gets the ScreenSaver name");
        off_the_bus(portal);
        let holds = Holds::default();
        let portal = serve(holds.clone());
        let program = ask(&app, "Program");
        let [mut first] = display.each(["Program"]);
        first.grant();
        program.join().unwrap();
        inhibit(&frontend, &handle(5), "Request");
        let [mut second] = display.each(["Request"]);
        second.grant();
        let service = connect();
        let queue = zbus::fdo::RequestNameFlags::AllowReplacement.into();
        assert_eq!(service.request_name_with_flags(SAVER, queue).unwrap(), zbus::fdo::RequestNameReply::InQueue);
        let left = holds.hand_over(Duration::MAX);
        off_the_bus(portal);
        let _portal = serve(Holds::taken_over(left));
        let [mut request] = display.each(["Request"]);
        request.grant();
        inhibit(&frontend, &handle(6), "After it");
        display.each(["After it"])[0].grant();
        assert!(request.held(), "let go while it was wanted");
        close(&frontend, &handle(5)).unwrap();
        request.released();
        drop((before, gone, waiting, first, second));
    }

    fn cookies() {
        let display = Display::new();
        let mut caller = Caller::new();
        let holds = Holds::default();
        let line = Line::new();
        let portal = portal::serve(Some(&line.address), |_| {}, holds.clone()).unwrap();
        // Returns once `app` has its hold, with its cookie stuck.
        let grant = |from: &Connection, app: &'static str| {
            let call = send(from, SAVER, "/ScreenSaver", SAVER, "Inhibit", &(app, ""));
            let mut hold = display.asked(app);
            line.stop(&portal);
            hold.grant();
            while holds.0.lock().unwrap().holds.values().any(|hold| hold.first.is_some()) {}
            (call, hold)
        };

        step("a cookie leaves during the hand-over");
        let (call, mut told) = grant(&caller.bus, "Told");
        let handing_over = std::thread::spawn({
            let holds = holds.clone();
            move || holds.hand_over(Duration::MAX)
        });
        while holds.0.lock().unwrap().handed_over.is_none() {}
        line.go_on.send(()).unwrap();
        let left = handing_over.join().unwrap();
        let cookie: u32 = caller.answer(call).body().deserialize().unwrap();
        assert_eq!(Holds::taken_over(left).cookies(), [cookie], "the next portal doesn't know a program's hold");
        holds.carry_on();

        step("olo-portal ends before a cookie has left");
        let (call, untold) = grant(&caller.bus, "Untold");
        let left = holds.hand_over(Duration::ZERO);
        assert_eq!(Holds::taken_over(left).cookies(), [cookie], "the next portal has a hold that its caller has no cookie for");
        drop(line);
        assert_eq!(caller.answer(call).message_type(), Type::Error);
        untold.released();
        assert!(told.held(), "let go while it was wanted");
    }
}
