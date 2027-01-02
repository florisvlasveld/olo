//! An app's own files: its settings (in the config folder) and what it
//! remembers (in the state folder), as JSON. Read whole or not at all;
//! written beside the file (`.NAME.saving.PID.N`, the writer's own) and
//! renamed over it, so neither a reader nor a crash halfway through ever
//! sees half a file. A file made new is the person's alone (0600); one
//! there already keeps its permissions.
//!
//! [`save`] writes off the caller's thread, one file after another in the
//! order saved (so the last of quick saves to a file is the one kept, and
//! only it is written); the kit writes what's still to be written as the
//! app quits or re-execs ([`flush`]), on the thread that quits, whether or
//! not the store's own thread has had its turn.

use std::{
    fs::{File, TryLockError},
    io::{self, Write as _},
    os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex, MutexGuard, Once,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Serialize, de::DeserializeOwned};

/// The JSON at `path` as a `T`, or None: no file, unreadable, or not a `T`.
pub fn load<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

static WRITES: AtomicU64 = AtomicU64::new(0);

/// `bytes` in place of `path`, whole (its folder made if need be), on the
/// calling thread. The new file has the mode of the one it replaces.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mode = std::fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o7777);
    write_with_mode(path, bytes, mode, &WRITES, false)
}

/// As [`write`], for a file only its owner may read, whatever the mode of
/// the one it replaces (a copy brought from elsewhere). The mode is set
/// before the rename, so a failure leaves the old file as it was.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with_mode(path, bytes, 0o600, &WRITES, false)
}

/// Write the new file with `mode` and sync it before replacing `path`.
/// Remote Desktop needs its private key in place before its certificate.
pub fn write_synced(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    write_with_mode(path, bytes, mode, &WRITES, true)
}

fn write_with_mode(path: &Path, bytes: &[u8], mode: u32, writes: &AtomicU64, sync: bool) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| io::Error::other(format!("{}: no file name", path.display())))?;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // A sibling of this writer's own: two programs keeping the same file
    // (a window and its service; every agent screen's notification
    // centre, until 2026-11-18) wrote through one ".NAME.saving", each
    // over the other's bytes, and the second rename found nothing.
    // A reused PID can leave us a name that already belongs to another file.
    // Only a successful exclusive create gives us a file we can remove on failure.
    let mut collisions = 0;
    let (tmp, mut f) = loop {
        let tmp = dir.join(format!(".{}.saving.{}.{}", name.to_string_lossy(), std::process::id(), writes.fetch_add(1, Ordering::Relaxed)));
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && collisions < 64 => collisions += 1,
            Err(e) => return Err(e),
        }
    };
    let written = (|| {
        // The umask may have removed permissions we need to preserve.
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.write_all(bytes)?;
        if sync {
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Locks `folder` for a program that shares a file in it with others:
/// each holds the lock while it reads the file, changes it and renames
/// the new one into place. False means another program still held the
/// lock after `patience`. A stopped program can hold it for good, so no
/// writer waits for it without end. The tries come 1 ms apart, then
/// twice as far each time up to 250 ms, and the waits between them add
/// up to `patience`.
pub fn lock_folder(folder: &File, patience: Duration) -> io::Result<bool> {
    let mut left = patience;
    let mut wait = Duration::from_millis(1);
    loop {
        match folder.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) if left.is_zero() => return Ok(false),
            Err(TryLockError::WouldBlock) => {
                let nap = wait.min(left);
                std::thread::sleep(nap);
                left -= nap;
                wait = (wait * 2).min(Duration::from_millis(250));
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// `value` as JSON (laid out to read: people look in these files) in
/// place of `path`, soon, off this thread.
pub fn save<T: Serialize + ?Sized>(path: impl Into<PathBuf>, value: &T) {
    if let Ok(bytes) = serde_json::to_vec_pretty(value) {
        save_bytes(path, bytes);
    }
}

/// Queue a JSON file for its owner alone, even when replacing a public
/// file. The store syncs the private file before renaming it into place.
pub fn save_private<T: Serialize + ?Sized>(path: impl Into<PathBuf>, value: &T) {
    let path = path.into();
    let Ok(bytes) = serde_json::to_vec_pretty(value) else { return };
    edit(move || {
        if let Err(e) = write_with_mode(&path, &bytes, 0o600, &WRITES, true) {
            tracing::warn!("keeping {}: {e}", path.display());
        }
    });
}

/// `bytes` in place of `path`, soon, off this thread (JSON an app lays
/// out itself, or keeps small).
pub fn save_bytes(path: impl Into<PathBuf>, bytes: Vec<u8>) {
    STORE.save(path.into(), bytes);
}

/// Keep a read, edit and write together on the store thread, or a short
/// request that must not be lost. Quitting or upgrading the app finishes
/// these too.
pub fn edit(f: impl FnOnce() + Send + 'static) {
    STORE.push(Job::Edit(Box::new(f)));
}

enum Job {
    Save(PathBuf, Vec<u8>),
    Edit(Box<dyn FnOnce() + Send>),
}

/// Everything saved so far written, on this thread, before it returns:
/// what the store's thread is writing, waited for; what it hasn't taken
/// yet, written here, as it would have written it. Bounded by the disk
/// alone: it had waited a second for the store's thread, and an app quit
/// on a busy computer with its last settings unwritten.
pub fn flush() {
    STORE.write_saved();
}

/// Keep the queue empty until the service has handed over to its new
/// version. A writer can have taken the last job and still be saving it.
pub(crate) struct Flushed {
    _queue: MutexGuard<'static, Queue>,
}

pub(crate) fn hold_flushed_until(deadline: Instant) -> Option<Flushed> {
    let queue = locked(&STORE.saved);
    let left = deadline.saturating_duration_since(Instant::now());
    let (queue, _) = STORE.drained.wait_timeout_while(queue, left, |q| q.writing || !q.jobs.is_empty()).unwrap_or_else(|e| e.into_inner());
    (!queue.writing && queue.jobs.is_empty()).then_some(Flushed { _queue: queue })
}

/// The app's one store: what is saved and not yet written, and its thread.
static STORE: Store = Store::new();

/// What is saved and not yet written, and who writes it: the store's own
/// thread, or [`flush`] on the thread that asks.
struct Store {
    saved: Mutex<Queue>,
    /// Something saved: its thread woken.
    more: Condvar,
    /// The writer finished its batch. Another writer or an upgrade can proceed.
    drained: Condvar,
    /// Its thread, started with the first save.
    thread: Once,
    #[cfg(test)]
    hold: tests::Hold,
}

struct Queue {
    jobs: Vec<Job>,
    /// The store thread and flush take turns. A later save never crosses
    /// an earlier write, even while the queue lock is free during I/O.
    writing: bool,
}

struct Writing<'a>(&'a Store);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        locked(&self.0.saved).writing = false;
        self.0.drained.notify_all();
    }
}

impl Store {
    const fn new() -> Store {
        Store {
            saved: Mutex::new(Queue { jobs: Vec::new(), writing: false }),
            more: Condvar::new(),
            drained: Condvar::new(),
            thread: Once::new(),
            #[cfg(test)]
            hold: tests::Hold::new(),
        }
    }

    fn save(&'static self, path: PathBuf, bytes: Vec<u8>) {
        self.push(Job::Save(path, bytes));
    }

    fn push(&'static self, job: Job) {
        locked(&self.saved).jobs.push(job);
        self.more.notify_one();
        self.thread.call_once(|| {
            // (Without its thread, what's saved is written by the next flush.)
            let _ = std::thread::Builder::new().name("store".into()).spawn(move || self.run());
        });
    }

    /// The store's thread: asleep till something is saved, then writes it.
    fn run(&self) {
        loop {
            {
                let mut saved = locked(&self.saved);
                while saved.jobs.is_empty() {
                    saved = self.more.wait(saved).unwrap_or_else(|e| e.into_inner());
                }
            }
            #[cfg(test)]
            self.hold.here(None);
            self.write_saved_by(true);
        }
    }

    /// What is saved, taken and written in the order saved (a file saved
    /// again since, only its last), the pen held throughout.
    fn write_saved(&self) {
        self.write_saved_by(false);
    }

    fn write_saved_by(&self, _thread: bool) {
        let mut queue = self.drained.wait_while(locked(&self.saved), |q| q.writing).unwrap_or_else(|e| e.into_inner());
        if queue.jobs.is_empty() {
            return;
        }
        queue.writing = true;
        let mut jobs = std::mem::take(&mut queue.jobs).into_iter();
        drop(queue);
        let _writing = Writing(self);
        while let Some(job) = jobs.next() {
            let (path, bytes) = match job {
                Job::Edit(edit) => {
                    edit();
                    continue;
                }
                Job::Save(path, bytes) => (path, bytes),
            };
            // An edit may need to read the preceding save.
            if jobs.as_slice().iter().take_while(|j| matches!(j, Job::Save(..))).any(|j| matches!(j, Job::Save(p, _) if *p == path)) {
                continue;
            }
            #[cfg(test)]
            if _thread {
                self.hold.here(Some(&path));
            }
            if let Err(e) = write(&path, &bytes) {
                tracing::warn!("keeping {}: {e}", path.display());
            }
        }
        #[cfg(test)]
        if _thread {
            self.hold.batch_done();
        }
    }
}

/// `m` locked, a panic while it was held passed over (what it guards is
/// whole between each change).
fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Where a test holds a store's thread: before it takes what is saved
    /// (as a busy computer may, giving it no turn), or as it writes one
    /// file.
    pub(super) struct Hold {
        at: Mutex<Holding>,
        moved: Condvar,
    }

    struct Holding {
        before: bool,
        path: Option<PathBuf>,
        reached: u32,
        /// Batches the store's thread has written.
        batches: u32,
    }

    impl Hold {
        pub(super) const fn new() -> Hold {
            Hold { at: Mutex::new(Holding { before: false, path: None, reached: 0, batches: 0 }), moved: Condvar::new() }
        }

        /// The store's thread has written a batch.
        pub(super) fn batch_done(&self) {
            locked(&self.at).batches += 1;
            self.moved.notify_all();
        }

        /// The store's thread, here: held while the test holds it here.
        pub(super) fn here(&self, path: Option<&Path>) {
            let held = |h: &Holding| match path {
                None => h.before,
                Some(p) => h.path.as_deref() == Some(p),
            };
            let mut h = locked(&self.at);
            if !held(&h) {
                return;
            }
            h.reached += 1;
            self.moved.notify_all();
            while held(&h) {
                h = self.moved.wait(h).unwrap_or_else(|e| e.into_inner());
            }
        }

        fn set(&self, before: bool, path: Option<PathBuf>) {
            let mut h = locked(&self.at);
            (h.before, h.path) = (before, path);
            self.moved.notify_all();
        }

        /// Waits till the store's thread is held (30 s at most: never
        /// reaching it is a failure, said).
        fn reached(&self) {
            self.until("the store's thread never came to its hold", |h| h.reached > 0);
        }

        /// Waits till the store's thread has written `n` batches.
        fn batches(&self, n: u32) {
            self.until("the store's thread never wrote its batch", |h| h.batches >= n);
        }

        fn until(&self, what: &str, done: impl Fn(&Holding) -> bool) {
            let end = Instant::now() + Duration::from_secs(30);
            let mut h = locked(&self.at);
            while !done(&h) {
                let left = end.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "{what}");
                h = self.moved.wait_timeout(h, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }

    /// A store of a test's own, its thread its own.
    fn a_store() -> &'static Store {
        Box::leak(Box::new(Store::new()))
    }

    /// [`flush`] writes what is saved though the store's thread has had no
    /// turn (a busy computer, an app quitting), whole and private as that
    /// thread writes it: it had waited a second for the thread, and
    /// returned with nothing written.
    #[test]
    fn flush_writes_what_is_saved_though_the_stores_thread_has_had_no_turn() {
        let dir = crate::test_dir::new("store-held-");
        let path = dir.path().join("deeper").join("settings.json");
        let store = a_store();
        store.hold.set(true, None);
        store.save(path.clone(), br#"{"size":12}"#.to_vec());
        store.save(path.clone(), br#"{"size":14}"#.to_vec());
        store.hold.reached();
        store.write_saved();
        assert_eq!(load::<serde_json::Value>(&path), Some(serde_json::json!({"size": 14})));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "something left beside it");
        store.hold.set(false, None);
    }

    /// What is saved later is never written over by what was saved before
    /// it: with the store's thread writing a file's older value, a flush
    /// waits for it, and then writes the newer.
    #[test]
    fn a_newer_save_is_never_written_over_by_an_older_one() {
        let dir = crate::test_dir::new("store-order-");
        let path = dir.path().join("settings.json");
        let store = a_store();
        store.hold.set(false, Some(path.clone()));
        store.save(path.clone(), b"older".to_vec());
        store.hold.reached();
        store.save(path.clone(), b"newer".to_vec());
        let flushing = std::thread::spawn(move || store.write_saved());
        // (Its chance to cross the thread's write, were it to.)
        std::thread::sleep(Duration::from_millis(200));
        store.hold.set(false, None);
        flushing.join().unwrap();
        // (The thread's write of the older one ended too, either way.)
        store.hold.batches(1);
        assert_eq!(std::fs::read(&path).unwrap(), b"newer");
    }

    /// Two writers of one file (two programs keeping the same file, as
    /// every agent screen's notification centre did the person's
    /// history): neither fails, the file is always the whole of one's,
    /// and nothing is left beside it.
    #[test]
    fn two_writers_of_one_file_never_mix() {
        let dir = crate::test_dir::new("store-two-");
        let path = dir.path().join("history.json");
        let (a, b) = (vec![b'a'; 200_000], vec![b'b'; 150_000]);
        let writers: Vec<_> = [a.clone(), b.clone()]
            .into_iter()
            .map(|bytes| {
                let path = path.clone();
                std::thread::spawn(move || (0..150).map(|_| write(&path, &bytes)).filter(Result::is_err).count())
            })
            .collect();
        let mut read = 0;
        while writers.iter().any(|w| !w.is_finished()) {
            if let Ok(got) = std::fs::read(&path) {
                assert!(got == a || got == b, "a file of {} bytes, neither writer's", got.len());
                read += 1;
            }
        }
        for w in writers {
            assert_eq!(w.join().unwrap(), 0, "a write failed");
        }
        assert!(read > 0);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from("history.json")]);
    }

    #[test]
    fn a_collision_keeps_the_existing_file_and_its_target_intact() {
        let dir = crate::test_dir::new("store-collision-");
        let path = dir.path().join("settings.json");
        let target = dir.path().join("other");
        std::fs::write(&target, b"unrelated").unwrap();
        // A previous process with the same PID left this name in use.
        let sibling = dir.path().join(format!(".settings.json.saving.{}.0", std::process::id()));
        std::os::unix::fs::symlink(&target, &sibling).unwrap();
        write_with_mode(&path, b"new", 0o600, &AtomicU64::new(0), false).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"unrelated");
        assert_eq!(std::fs::read_link(&sibling).unwrap(), target);
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"new");

        // If the rename fails, only the new temporary file should disappear.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(write_with_mode(&path, b"later", 0o600, &AtomicU64::new(0), false).is_err());
        assert_eq!(std::fs::read_link(&sibling).unwrap(), target);
        assert_eq!(std::fs::read(&target).unwrap(), b"unrelated");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
    }

    #[test]
    fn written_whole_and_private() {
        let dir = crate::test_dir::new("store-test-");
        let path = dir.path().join("deeper").join("settings.json");
        save(&path, &serde_json::json!({"size": 12}));
        save(&path, &serde_json::json!({"size": 14}));
        flush();
        assert_eq!(load::<serde_json::Value>(&path), Some(serde_json::json!({"size": 14})));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // One there already keeps its permissions; nothing's left beside.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write(&path, b"{\"size\":16}").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        // Not there, or not JSON of that shape: none.
        assert_eq!(load::<serde_json::Value>(&dir.path().join("none.json")), None);
        assert_eq!(load::<Vec<u32>>(&path), None);
    }
}
