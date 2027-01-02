//! olo-wlproxy: the Wayland socket other programs connect to.
//!
//! olo-session hands it the session's `wayland-N` listening socket and
//! the path of app_server's socket for proxied connections. Each program
//! that connects gets its own connection to app_server, opened with a
//! hello naming the program's pid (app_server would otherwise see ours).
//! When app_server restarts (an upgrade, a crash), the program's state is
//! replayed on the new one and the program carries on: see `client`.
//! Olo's own apps don't come through here; they reconnect by
//! themselves.
//!
//! When the proxy itself is upgraded, olo-session puts a new listening
//! socket in the old one's place and starts the new proxy on it, then
//! sends this one SIGWINCH (ignored by default, so a proxy from before
//! this carries on rather than dying): it stops accepting and serves the
//! programs it has until the last one closes, then exits.
//!
//! A program can be moved to another app_server, an agent screen's or
//! from one to the person's (`olo-screen take` and `give`), through the
//! proxy's control socket, `$XDG_RUNTIME_DIR/olo-wlproxy-PID.sock`: a
//! line a request, a line an answer (`control`). The program is told
//! what a restart ends and replayed on that app_server, as after a
//! restart; the same pid, so it never knows. Should that app_server's
//! session end (the screen stopped), the program comes back to the
//! proxy's own. A screen's proxy asked to end (SIGTERM, its session
//! ending) while it has programs on the person's display keeps serving
//! those until they close.

mod client;
mod control;
mod interfaces;
mod reconnect;
mod wire;

use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use client::{Client, Phase};
use wire::Conn;

const ACCEPTS_PER_TURN: usize = 8;
/// Requests a program may send while it waits.
const MAX_BACKLOG: usize = 64 << 20;

fn log(msg: impl AsRef<str>) {
    eprintln!("olo-wlproxy: {}", msg.as_ref());
}

/// How long a program moved to another app_server waits for its socket
/// to be listened on again (its session ended: the screen stopped) before
/// it comes back to ours.
const AWAY_GONE: Duration = Duration::from_secs(2);

/// A newer proxy has the socket now (SIGWINCH).
static RETIRE: AtomicBool = AtomicBool::new(false);
/// The session is ending (SIGTERM).
static TERM: AtomicBool = AtomicBool::new(false);

extern "C" fn retire(_: libc::c_int) {
    RETIRE.store(true, Ordering::Relaxed);
}

extern "C" fn term(_: libc::c_int) {
    TERM.store(true, Ordering::Relaxed);
}

/// The loop's realtime priority: as a kit program's display thread
/// (`olo_interface::app::DISPLAY_RT_PRIORITY`), below app_server's.
const PROXY_RT_PRIORITY: u32 = 9;

fn main() {
    olo_crash::install();
    // A session or install from before the rename (Tabula) carries on.
    olo_xdg::legacy::adopt();
    // Every outside program's Wayland traffic goes through here: with the
    // shell, above apps (olo_protocol::performance::tier; -5).
    let _ = olo_system::priority::raise_self(-5);
    // ...and realtime, guarded (`olo_xdg::realtime`): every key and frame
    // of Chrome's passes through this loop, and at its nice it waited on
    // a run queue under others' builds as app_server did. Not on an
    // agent's screen.
    olo_xdg::realtime::promote_if_wanted(PROXY_RT_PRIORITY, "the proxy's loop");
    olo_xdg::realtime::keep_in_memory("the proxy");
    let (Some(fd), Some(upstream)) = (std::env::var("OLO_WAYLAND_FD").ok().and_then(|f| f.parse::<i32>().ok()), std::env::var_os("OLO_WAYLAND_UPSTREAM")) else {
        eprintln!("olo-wlproxy is started by olo-session (OLO_WAYLAND_FD, OLO_WAYLAND_UPSTREAM)");
        std::process::exit(2);
    };
    // SAFETY: olo-session passes this listening socket to us alone.
    let mut listener = Some(unsafe { UnixListener::from_raw_fd(fd) });
    // SAFETY: fcntl on our own descriptor.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    listener.as_ref().unwrap().set_nonblocking(true).expect("non-blocking listener");
    // SAFETY: the handler only stores to an atomic; no SA_RESTART, so it
    // interrupts the poll.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = retire as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
        sa.sa_sigaction = term as *const () as usize;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
    let upstream = PathBuf::from(upstream);
    log(format!("listening; app_server at {}", upstream.display()));
    let mut control = control::listen();
    // A screen's: its programs given to the person outlive it.
    let screen = std::env::var_os("OLO_SCREEN").is_some();

    let mut clients: Vec<Client> = Vec::new();
    let mut reserve = olo_system::fds::Reserve::default();
    let mut reconnect_cursor = 0;
    loop {
        if RETIRE.load(Ordering::Relaxed) && listener.take().is_some() {
            log(format!("a newer proxy has the socket; serving {} program(s) until they close", clients.len()));
        }
        // (On another display: all of it, or a window of its own there.)
        let given_away = |c: &Client| c.away.is_some() || c.sides.iter().any(|s| s.away.is_some());
        if TERM.swap(false, Ordering::Relaxed) {
            let given = clients.iter().filter(|c| given_away(c)).count();
            if !screen || given == 0 {
                control::remove(&control);
                std::process::exit(0);
            }
            // Those still here end with the session; those on the
            // person's display carry on, in a process of their own: this
            // one exits at once, so the session isn't kept waiting for
            // it, and the one serving them is out of the screen's group.
            // SAFETY: this program has one thread (on a screen, never
            // realtime, so no keeper either); the child carries on with
            // every descriptor.
            match unsafe { libc::fork() } {
                0 => {
                    // SAFETY: setsid in the child.
                    unsafe { libc::setsid() };
                    control::remove(&control);
                    control = control::listen();
                    log(format!("the session is ending; serving the {given} program(s) on another display until they close"));
                    listener = None;
                    clients.retain(given_away);
                }
                pid if pid > 0 => std::process::exit(0),
                _ => {
                    log("the session is ending, and the programs on another display couldn't be kept (fork failed)");
                    std::process::exit(0);
                }
            }
        }
        if listener.is_none() && clients.is_empty() {
            log("retired, and its last program has closed");
            control::remove(&control);
            std::process::exit(0);
        }
        let listening = listener.as_ref().map_or(-1, |l| l.as_raw_fd());
        let mut fds = vec![libc::pollfd { fd: listening, events: libc::POLLIN, revents: 0 }];
        // Each program: its own socket, its connection to app_server, then
        // those of its windows on other app_servers (`client::split`).
        let mut spans = Vec::with_capacity(clients.len());
        for c in &clients {
            spans.push(fds.len());
            fds.push(libc::pollfd { fd: c.down.fd(), events: libc::POLLIN | if c.down.backlog() > 0 { libc::POLLOUT } else { 0 }, revents: 0 });
            for part in std::iter::once(c).chain(&c.sides) {
                let up = part.up.as_ref().map(|u| (u.fd(), u.backlog() > 0));
                fds.push(libc::pollfd { fd: up.map_or(-1, |u| u.0), events: libc::POLLIN | if up.is_some_and(|u| u.1) { libc::POLLOUT } else { 0 }, revents: 0 });
            }
        }
        let (pending, reconnect_at) = reconnect::poll_fds(&clients, &mut fds);
        let now = Instant::now();
        let launch_at = clients.iter().filter_map(Client::launch_timeout).min().map(|wait| now + wait);
        let control_start = fds.len();
        let control_at = control.as_ref().and_then(|control| control.poll_fds(&mut fds));
        let timeout = reconnect_at.into_iter().chain(launch_at).chain(control_at).min().map_or(-1, |deadline| {
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() { 0 } else { left.as_millis().saturating_add(1).min(i32::MAX as u128) as i32 }
        });
        // SAFETY: polling our own descriptors.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            log(format!("poll: {}", std::io::Error::last_os_error()));
            std::process::exit(1);
        }

        let mut gone = vec![false; clients.len()];
        for (i, c) in clients.iter_mut().enumerate() {
            let at = spans[i];
            let ups: Vec<i16> = fds[at + 1..at + 2 + c.sides.len()].iter().map(|f| f.revents).collect();
            if let Err(e) = step(c, fds[at].revents, &ups) {
                log(format!("pid {}: {e}; closing", c.pid));
                gone[i] = true;
            }
        }
        let mut i = 0;
        clients.retain(|_| {
            i += 1;
            !gone[i - 1]
        });

        if let Some(control) = &mut control {
            control.ready(&fds[control_start..], &mut clients, &upstream);
        }

        if fds[0].revents & libc::POLLIN != 0
            && let Some(listener) = &listener
        {
            accept_wayland(listener, &mut reserve, |stream| {
                let (pid, uid) = peer(&stream);
                match Conn::new(stream) {
                    Ok(down) => {
                        clients.push(Client::new(down, pid, uid));
                    }
                    Err(e) => log(format!("new connection: {e}")),
                }
            });
        }
        reconnect::advance(&mut clients, &upstream, &pending, &fds, &mut reconnect_cursor);
    }
}

fn accept_wayland(listener: &UnixListener, reserve: &mut olo_system::fds::Reserve, mut accepted: impl FnMut(UnixStream)) {
    for _ in 0..ACCEPTS_PER_TURN {
        match listener.accept() {
            Ok((stream, _)) => accepted(stream),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if reserve.refuse(&e, || listener.accept()) => {}
            Err(e) => {
                log(format!("accept: {e}"));
                break;
            }
        }
    }
}

#[test]
fn safety_wayland_accepts_leave_work_for_the_next_poll_turn() {
    use std::{os::linux::net::SocketAddrExt as _, os::unix::net::SocketAddr};
    let name = format!("wayland-turn-fixture-{}", std::process::id());
    let address = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let listener = UnixListener::bind_addr(&address).unwrap();
    listener.set_nonblocking(true).unwrap();
    let clients: Vec<_> = (0..12).map(|_| UnixStream::connect_addr(&address).unwrap()).collect();
    let mut count = 0;
    accept_wayland(&listener, &mut olo_system::fds::Reserve::default(), |_| count += 1);
    assert_eq!(count, 8, "one poll turn consumed the entire queue");
    drop(clients);
}

/// Handle one program's sockets: its own, its connection to app_server
/// (`ups[0]`), and those of its windows on other app_servers.
fn step(c: &mut Client, down: i16, ups: &[i16]) -> Result<(), String> {
    let hangup = libc::POLLHUP | libc::POLLERR;
    if down & (libc::POLLIN | hangup) != 0 {
        let open = c.down.fill().map_err(|e| e.to_string())?;
        c.read_client()?;
        if !open {
            return Err("closed".into());
        }
    }
    heard(c, ups[0])?;
    // (A window's own connection that can't go on ends, and its window
    // is asked to close: never the program. From the last, so the ones
    // before keep their place.)
    for i in (0..c.sides.len()).rev() {
        if c.sides[i].phase == Phase::Globals {
            c.refresh_avoid(i);
        }
        if let Err(e) = heard(&mut c.sides[i], ups.get(i + 1).copied().unwrap_or(0)) {
            log(format!("pid {}: a window's own connection: {e}; closing the window", c.pid));
            c.end_side(i, true);
        }
    }
    c.settle();
    flush_upstream(c)?;
    if c.phase == Phase::Down && (c.down.backlog() > MAX_BACKLOG || c.waiting() > 200_000) {
        return Err("too much waiting while app_server was away".into());
    }
    for i in (0..c.sides.len()).rev() {
        if let Err(e) = flush_upstream(&mut c.sides[i]) {
            log(format!("pid {}: a window's own connection: {e}; closing the window", c.pid));
            c.end_side(i, true);
        }
    }
    c.settle();
    if c.held_back() > 200_000 {
        return Err("too much waiting while a window's app_server was away".into());
    }
    c.down.flush().map_err(|e| e.to_string())?;
    if c.down.backlog() > MAX_BACKLOG {
        return Err("not reading its messages".into());
    }
    Ok(())
}

/// What a connection's app_server said, or that it has gone.
fn heard(c: &mut Client, up: i16) -> Result<(), String> {
    if up & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
        let open = match c.up.as_mut().map(|u| u.fill()) {
            Some(Ok(open)) => open,
            Some(Err(_)) => false,
            None => true,
        };
        c.read_server()?;
        if !open && !c.lost() {
            return Err("app_server ended the connection".into());
        }
    }
    Ok(())
}

fn flush_upstream(c: &mut Client) -> Result<(), String> {
    if c.phase == Phase::Down && c.down_since.is_some_and(|since| since.elapsed() >= reconnect::PATIENCE) {
        return Err("app_server didn't come back".into());
    }
    if let Some(u) = c.up.as_mut()
        && u.flush().is_err()
    {
        // It may have said why before it hung up. An error of the
        // program's ends the program: a new connection would only meet
        // the same one.
        let _ = u.fill();
        let _ = c.read_server();
        if !c.lost() {
            return Err("app_server ended the connection".into());
        }
    }
    Ok(())
}

fn peer(s: &UnixStream) -> (i32, u32) {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt into a ucred of the right size.
    unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) };
    (cred.pid, cred.uid)
}
