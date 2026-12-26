//! A session service (`--service`) upgraded in place, as olo-session does
//! it: its file is replaced and it is sent SIGURG. The program runs from a
//! folder of the test's own, with its own home, runtime folder, session bus
//! and notification centre.
//!
//! What replaces its file is a script. It stops before it starts the real
//! program, so a test can look at what the version before left behind.
//! A test includes `test_dir.rs` and `test_child.rs` beside this file.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io::{Read as _, Write as _},
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::{
        ffi::OsStrExt as _,
        fs::PermissionsExt as _,
        process::{CommandExt as _, ExitStatusExt as _},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Condvar, Mutex, mpsc},
    time::{Duration, Instant},
};

use zbus::{
    Address,
    address::transport::{Transport, Unix, UnixSocket},
    blocking::{Connection, connection::Builder},
    object_server::SignalEmitter,
    zvariant::OwnedValue,
};

use crate::{test_child, test_dir};

/// Only ends a broken test: counted for the whole test, from its start.
const HANG_GUARD: Duration = Duration::from_secs(75);

/// How long [`Service::waits_for_the_centre`] looks. The services gave their
/// notifications 5 s once, then became the new version without them. One
/// that waits passes however long this is, so a slow computer fails nothing.
const LONGER_THAN_IT_WAITED: Duration = Duration::from_secs(6);

/// The service's arguments. The second isn't UTF-8, and is kept as it is.
const ARGS: [&[u8]; 2] = [b"--service", b"kept-\xff"];

/// The new version, as far as the test lets it go: it says what it was
/// given and that it came, waits, then puts the real program in its own
/// place and becomes that. (`readlink` is a process of its own: the shell
/// opens nothing while it looks.)
const STAND_IN: &str = r#"#!/bin/sh
readlink /proc/$$/fd/[3-9] /proc/$$/fd/[1-9][0-9]* > "$OLO_TEST_FOLDER/open"
printf '%s\0' "$@" > "$OLO_TEST_FOLDER/args"
echo $$ > "$OLO_TEST_FOLDER/came"
read -r go < "$OLO_TEST_FOLDER/go"
mv "$OLO_TEST_FOLDER/next" "$0"
exec "$0" "$@"
"#;

/// Held while a test writes a program's file and while it starts one. A
/// process forked on another test's thread during the write holds the file
/// open for writing, and until it runs its own program the kernel refuses
/// to run the file ("Text file busy").
static FILES: Mutex<()> = Mutex::new(());

pub struct Service {
    folder: tempfile::TempDir,
    built: &'static str,
    program: PathBuf,
    address: String,
    child: Option<Child>,
    shown: mpsc::Receiver<String>,
    press: Arc<Mutex<Option<&'static str>>>,
    busy: Arc<(Mutex<bool>, Condvar)>,
    came: mpsc::Receiver<String>,
    marked: mpsc::Receiver<()>,
    deadline: Instant,
    _centre: Connection,
    _watch: olo_kit::watch::Watch,
}

/// The notification centre: it tells the test of each notification, presses
/// the button asked for ([`Service::presses`]), and answers once it isn't
/// busy ([`Service::the_centre_is_busy`]).
struct Centre {
    shown: Mutex<mpsc::Sender<String>>,
    press: Arc<Mutex<Option<&'static str>>>,
    busy: Arc<(Mutex<bool>, Condvar)>,
    last: u32,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Centre {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &mut self,
        _app: String,
        _replaces: u32,
        _icon: String,
        summary: String,
        _body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _timeout: i32,
        #[zbus(signal_emitter)] centre: SignalEmitter<'_>,
    ) -> u32 {
        let _ = self.shown.lock().unwrap().send(summary);
        self.last += 1;
        let press = self.press.lock().unwrap().take();
        if let Some(key) = press {
            Self::action_invoked(&centre, self.last, key).await.unwrap();
        }
        // (Nothing else runs on this thread, which is the centre's own.)
        let (busy, answers) = &*self.busy;
        drop(answers.wait_while(busy.lock().unwrap(), |busy| *busy).unwrap());
        self.last
    }

    fn close_notification(&self, _id: u32) {}

    #[zbus(signal)]
    async fn action_invoked(centre: &SignalEmitter<'_>, id: u32, key: &str) -> zbus::Result<()>;
}

impl Service {
    /// A folder for `built` (`env!("CARGO_BIN_EXE_…")`) to run in.
    pub fn new(built: &'static str) -> Service {
        let deadline = Instant::now() + HANG_GUARD;
        // (A bus address says other bytes escaped, and zbus reads them as
        // they are.)
        let plain = test_dir::root().to_str().is_some_and(|r| r.chars().all(|c| c.is_ascii_alphanumeric() || "-_/.".contains(c)));
        let folder = if plain { test_dir::with_limit("upgrade-", 90) } else { test_dir::create(Path::new("/var/tmp"), "upgrade-", 6) };
        let at = |name: &str| folder.path().join(name);
        let bin = folder.path().join(OsStr::from_bytes(b"bin-\xff"));
        let marks = at("run/olo-upgrade-waits");
        for dir in [&bin, &marks] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::set_permissions(at("run"), std::fs::Permissions::from_mode(0o700)).unwrap();
        fifo(&at("came"));
        fifo(&at("go"));

        let address = Address::new(Transport::Unix(Unix::new(UnixSocket::File(at("run/bus"))))).to_string();
        let mut bus = zbus::block_on(olo_bus::bus::Bus::for_address(Some(&address))).unwrap();
        std::thread::spawn(move || zbus::block_on(bus.run()));
        let (tx, shown) = mpsc::channel();
        let (press, busy) = (Arc::default(), Arc::default());
        let centre = Centre { shown: Mutex::new(tx), press: Arc::clone(&press), busy: Arc::clone(&busy), last: 0 };
        let centre = Builder::address(address.as_str()).unwrap().name("org.freedesktop.Notifications").unwrap().serve_at("/org/freedesktop/Notifications", centre).unwrap().build().unwrap();

        let (tx, marked) = mpsc::channel();
        let watch = olo_kit::watch::watch([marks], move |_| {
            let _ = tx.send(());
        })
        .expect("inotify");
        let (tx, came) = mpsc::channel();
        let pipe = at("came");
        std::thread::spawn(move || {
            while let Ok(pid) = std::fs::read_to_string(&pipe) {
                if tx.send(pid).is_err() {
                    break;
                }
            }
        });
        let program = bin.join(Path::new(built).file_name().unwrap());
        Service { folder, built, program, address, child: None, shown, press, busy, came, marked, deadline, _centre: centre, _watch: watch }
    }

    /// `name` in the test's folder.
    pub fn at(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// `text` as the file `name` in the test's folder.
    pub fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.at(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    pub fn start(&mut self, env: &[(&str, &OsStr)]) {
        let _files = FILES.lock().unwrap();
        std::fs::copy(self.built, &self.program).unwrap();
        let mut command = Command::new(&self.program);
        // The upgrade test counts every file the service hands on. Keep the
        // runner's sockets out of that count. Rust needs its error pipe until
        // exec succeeds, so mark the descriptors instead of closing them here.
        // SAFETY: only a system call and an errno read between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .args(ARGS.map(OsStr::from_bytes))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TZ", "UTC")
            .env("HOME", self.folder.path())
            .env("XDG_CONFIG_HOME", self.at("config"))
            .env("XDG_STATE_HOME", self.at("state"))
            .env("XDG_DATA_HOME", self.at("data"))
            .env("XDG_CACHE_HOME", self.at("cache"))
            .env("XDG_RUNTIME_DIR", self.at("run"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .env("OLO_TEST_FOLDER", self.folder.path())
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| {
                if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
                    panic!("the upgrade test needs close_range with CLOSE_RANGE_CLOEXEC to isolate the service's files: {e}");
                }
                panic!("could not start the service: {e}");
            });
        self.child = Some(child);
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("not started").id()
    }

    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// What `wait` gives, or a failure naming `what` it waited for.
    fn within<T: Send + 'static>(&self, what: &str, wait: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(wait()));
        rx.recv_timeout(self.left()).unwrap_or_else(|_| panic!("no {what}"))
    }

    /// The next notification it shows.
    pub fn shows(&self) -> String {
        self.shown.recv_timeout(self.left()).expect("no notification")
    }

    /// The notifications shown and not yet asked for.
    pub fn showed(&self) -> Vec<String> {
        self.shown.try_iter().collect()
    }

    /// The button `key` of the next notification is pressed as it comes.
    #[allow(dead_code)]
    pub fn presses(&self, key: &'static str) {
        *self.press.lock().unwrap() = Some(key);
    }

    /// The centre answers no notification until [`Service::the_centre_answers`].
    #[allow(dead_code)]
    pub fn the_centre_is_busy(&self) {
        *self.busy.0.lock().unwrap() = true;
    }

    pub fn the_centre_answers(&self) {
        *self.busy.0.lock().unwrap() = false;
        self.busy.1.notify_all();
    }

    /// It is still the old version while the centre is busy.
    #[allow(dead_code)]
    pub fn waits_for_the_centre(&self) {
        assert!(self.came.recv_timeout(LONGER_THAN_IT_WAITED).is_err(), "it became the new version with notifications still to send");
    }

    /// A new version put in place, and the service told of it.
    pub fn upgrade(&self) {
        self.replace(0o755);
    }

    /// [`Service::upgrade`], to a new version that can't be started.
    #[allow(dead_code)]
    pub fn upgrade_to_a_broken_one(&self) {
        self.replace(0o644);
    }

    fn replace(&self, mode: u32) {
        let new = self.program.with_file_name("new");
        {
            let _files = FILES.lock().unwrap();
            std::fs::copy(self.built, self.at("next")).unwrap();
            std::fs::write(&new, STAND_IN).unwrap();
        }
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::rename(&new, &self.program).unwrap();
        self.signal(libc::SIGURG);
    }

    fn signal(&self, signal: i32) {
        // SAFETY: the child is ours and hasn't been waited for.
        assert_eq!(unsafe { libc::kill(self.pid() as i32, signal) }, 0);
    }

    pub fn marker(&self) -> PathBuf {
        self.at("run/olo-upgrade-waits").join(self.pid().to_string())
    }

    /// Waits until it says that an upgrade waits for it.
    pub fn waits(&self) {
        while !self.marker().exists() {
            self.marked.recv_timeout(self.left()).expect("it didn't say that an upgrade waits for it");
        }
    }

    /// Waits for the new version: this process, with the same arguments and
    /// no marker left. The files it was handed besides stdin, stdout and
    /// stderr.
    pub fn becomes_new(&self) -> Vec<PathBuf> {
        let pid = self.came.recv_timeout(self.left()).expect("no new version");
        assert_eq!(pid.trim(), self.pid().to_string(), "another process");
        let args = std::fs::read(self.at("args")).unwrap();
        assert_eq!(args.strip_suffix(b"\0").unwrap().split(|b| *b == 0).collect::<Vec<_>>(), ARGS, "other arguments");
        assert!(!self.marker().exists(), "it still says that an upgrade waits for it");
        let open = std::fs::read(self.at("open")).unwrap();
        let open = open.split(|b| *b == b'\n').filter(|file| !file.is_empty()).map(|file| PathBuf::from(OsStr::from_bytes(file)));
        // (The shell has the script open.)
        open.filter(|file| *file != self.program).collect()
    }

    /// Lets the new version start: the real program again.
    pub fn goes_on(&self) {
        let go = self.at("go");
        self.within("new version waiting", move || std::fs::write(go, "go\n").unwrap());
    }

    /// Ends it with SIGTERM: the signal that ended it.
    #[allow(dead_code)]
    pub fn end(&mut self) -> Option<i32> {
        self.signal(libc::SIGTERM);
        test_child::wait(self.child.as_mut().unwrap(), self.deadline).signal()
    }

    /// `path` read by the service, up to where it waits for the text: a pipe
    /// in its place, held until [`Reading::gives`].
    #[allow(dead_code)]
    pub fn reads(&self, path: PathBuf) -> Reading {
        let pipe = path.clone();
        let text = self.within("reading", move || std::fs::File::options().write(true).open(pipe).unwrap());
        Reading { path, text }
    }

    /// Waits until `gate` holds the answers of one more connection.
    #[allow(dead_code)]
    pub fn is_held_at(&self, gate: &Gate) {
        gate.held.recv_timeout(self.left()).expect("nothing was asked of the server");
    }

    /// Waits until the service closes a connection that `gate` holds.
    #[allow(dead_code)]
    pub fn lets_go_at(&self, gate: &Gate) {
        gate.closed.recv_timeout(self.left()).expect("it didn't let go of its connection");
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.the_centre_answers();
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A pipe at `path`: whoever opens it waits for the other end.
pub fn fifo(path: &Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a terminated path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
}

pub struct Reading {
    path: PathBuf,
    text: std::fs::File,
}

impl Reading {
    /// The text it waits for. The path is an ordinary file of it from here.
    #[allow(dead_code)]
    pub fn gives(mut self, text: &str) {
        let file = self.path.with_extension("new");
        std::fs::write(&file, text).unwrap();
        std::fs::rename(&file, &self.path).unwrap();
        self.text.write_all(text.as_bytes()).unwrap();
    }
}

/// A server reached through the test, which can hold what it answers.
pub struct Gate {
    pub address: String,
    hold: Arc<(Mutex<Hold>, Condvar)>,
    held: mpsc::Receiver<()>,
    closed: mpsc::Receiver<()>,
}

#[derive(Default)]
struct Hold {
    at: Option<&'static str>,
    /// The connections held, by their numbers.
    holding: HashSet<usize>,
}

#[allow(dead_code)]
impl Gate {
    /// To the server at `address`.
    pub fn to(address: String) -> Gate {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = listener.local_addr().unwrap().to_string();
        let hold: Arc<(Mutex<Hold>, Condvar)> = Arc::default();
        let ((tx, held), (gone, closed)) = (mpsc::channel(), mpsc::channel());
        let theirs = hold.clone();
        std::thread::spawn(move || {
            for (n, client) in listener.incoming().flatten().enumerate() {
                let Ok(server) = TcpStream::connect(&address) else { continue };
                let (from, to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                let (hold, tx, gone) = (theirs.clone(), tx.clone(), gone.clone());
                std::thread::spawn(move || {
                    asks(n, from, to, &hold.0, &tx);
                    if hold.0.lock().unwrap().holding.contains(&n) {
                        let _ = gone.send(());
                    }
                });
                let hold = theirs.clone();
                std::thread::spawn(move || answers(n, server, client, &hold));
            }
        });
        Gate { address: gate, hold, held, closed }
    }

    /// Each connection's next request with `word` in it is passed on, and no
    /// answer after it until [`Gate::open`], or until this is called again.
    pub fn hold_at(&self, word: &'static str) {
        self.set(Some(word));
    }

    pub fn open(&self) {
        self.set(None);
    }

    fn set(&self, at: Option<&'static str>) {
        *self.hold.0.lock().unwrap() = Hold { at, holding: HashSet::new() };
        self.hold.1.notify_all();
    }
}

fn asks(n: usize, mut client: TcpStream, mut server: TcpStream, hold: &Mutex<Hold>, held: &mpsc::Sender<()>) {
    let (mut chunk, mut said) = ([0; 4096], Vec::new());
    while let Ok(read @ 1..) = client.read(&mut chunk) {
        {
            let mut hold = hold.lock().unwrap();
            match hold.at {
                None => said.clear(),
                Some(word) => {
                    said.extend_from_slice(&chunk[..read]);
                    if said.windows(word.len()).any(|w| w == word.as_bytes()) {
                        hold.holding.insert(n);
                        said.clear();
                        let _ = held.send(());
                    }
                }
            }
        }
        if server.write_all(&chunk[..read]).is_err() {
            break;
        }
    }
    let _ = server.shutdown(Shutdown::Both);
}

fn answers(n: usize, mut server: TcpStream, mut client: TcpStream, (hold, opened): &(Mutex<Hold>, Condvar)) {
    let mut chunk = [0; 4096];
    while let Ok(read @ 1..) = server.read(&mut chunk) {
        drop(opened.wait_while(hold.lock().unwrap(), |h| h.holding.contains(&n)).unwrap());
        if client.write_all(&chunk[..read]).is_err() {
            break;
        }
    }
    let _ = client.shutdown(Shutdown::Both);
}
