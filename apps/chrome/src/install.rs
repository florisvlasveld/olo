//! Installing Google Chrome for this user, natively: Google's rpm
//! repository is read for the newest `google-chrome-stable` for this CPU,
//! the package is downloaded (its sha256 checked against the repository's)
//! and unpacked here in Rust (rpm headers, then the compressed cpio
//! payload). Chrome goes into `~/.local/share/olo/chrome/<version>`, with
//! `current` pointing at it, its icons into the hicolor theme and a desktop
//! entry that starts it through `olo-chrome`. Nothing needs root, and
//! nothing outside the user's home is touched.

use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Seek, Write},
    os::{
        fd::AsRawFd as _,
        unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use olo_xdg::file;
use sha2::{Digest, Sha256};

/// Google's repository (the one its own Fedora package adds).
const REPO: &str = "https://dl.google.com/linux/chrome/rpm/stable";
const PACKAGE: &str = "google-chrome-stable";
/// Where in the package Chrome lives.
const PREFIX: &str = "./opt/google/chrome/";
/// The most the repository's index may hold, packed and unpacked.
const INDEX_LIMIT: u64 = 64 << 20;
/// The longest name or link target an archive entry may declare.
const CPIO_PATH_LIMIT: u64 = 4096;
/// The most the names of a package's files may add up to.
const NAMES_LIMIT: u64 = 16 << 20;
/// An unpacked package waits in a private folder with this prefix.
const UNPACK_PREFIX: &str = ".olo-chrome-unpack-";
/// The replacement `current` link waits in a private folder with this prefix.
const SWITCH_PREFIX: &str = ".olo-chrome-current-";

/// How far an install has got.
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    Looking,
    Downloading { version: String, got: u64, total: u64 },
    Unpacking { version: String },
    Done(PathBuf),
    Failed(String),
    Cancelled,
}

/// The newest package in the repository.
#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    pub version: String,
    pub href: String,
    pub sha256: String,
    pub size: u64,
}

fn data_home() -> PathBuf {
    olo_xdg::user_data_home().unwrap_or_else(|| PathBuf::from("/dev/null"))
}

pub use olo_xdg::chrome::root;

/// Chrome's own launcher script, if Chrome is installed.
pub fn installed() -> Option<PathBuf> {
    olo_xdg::chrome::runnable(root().join("current/google-chrome"))
}

/// The Chrome installed on the computer (Google's package's launcher
/// script), if there is one. The system keeps it up to date, and its
/// install folder is root's: Olo Passwords goes into it once Olo Doctor
/// lists it for every Chrome on the computer (`olo_system::chrome`).
pub fn on_computer() -> Option<PathBuf> {
    olo_xdg::chrome::runnable(PathBuf::from(olo_xdg::chrome::SYSTEM))
}

/// The Chrome Olo starts, if it has one to start: the one installed on
/// the computer where the person chose it (`use_installed`, the setting:
/// asked the first time, with no copy of Olo's own), else Olo's own copy.
/// `true` with Olo's own.
pub fn chosen(use_installed: bool) -> Option<(PathBuf, bool)> {
    chosen_in(&root(), Path::new(olo_xdg::chrome::SYSTEM), use_installed)
}

fn chosen_in(root: &Path, system: &Path, use_installed: bool) -> Option<(PathBuf, bool)> {
    let installed = use_installed.then(|| olo_xdg::chrome::runnable(system.to_owned())).flatten().map(|p| (p, false));
    installed.or_else(|| olo_xdg::chrome::runnable(root.join("current/google-chrome")).map(|p| (p, true)))
}

/// The repository's name for this computer's CPU.
fn arch() -> Result<&'static str, String> {
    match std::env::consts::ARCH {
        "aarch64" => Ok("aarch64"),
        "x86_64" => Ok("x86_64"),
        other => Err(format!("Google doesn't make Chrome for Linux on {other}.")),
    }
}

fn agent() -> ureq::Agent {
    olo_pqc::tls::install_default();
    let tls = ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
    let config =
        ureq::Agent::config_builder().tls_config(tls).max_redirects(10).user_agent("Olo").timeout_connect(Some(Duration::from_secs(30))).timeout_per_read(Some(Duration::from_secs(60))).build();
    olo_net::http::download_agent(config)
}

/// `url`'s answer (asked again across a network change: `olo_net`).
fn get(agent: &ureq::Agent, url: &str) -> Result<ureq::Body, String> {
    olo_net::http::request(url, Duration::from_secs(30), None, || agent.get(url).call()).map(|r| r.into_body()).map_err(|e| match e {
        ureq::Error::StatusCode(code) => format!("Google's server answered {code} for {url}."),
        e => format!("Couldn't reach Google's server: {e}."),
    })
}

fn read_all(body: ureq::Body, limit: u64) -> Result<Vec<u8>, String> {
    body.into_with_config().limit(limit).read_to_vec().map_err(|e| e.to_string())
}

/// `data` unpacked by its file name's extension.
fn decompress(name: &str, data: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    let damaged = |e: io::Error| format!("The repository's index is damaged: {e}.");
    let reader: Box<dyn Read + '_> = if name.ends_with(".gz") {
        Box::new(flate2::read::GzDecoder::new(data))
    } else if name.ends_with(".zst") {
        let mut decoder = zstd::stream::read::Decoder::new(data).map_err(damaged)?;
        decoder.window_log_max(26).map_err(damaged)?;
        Box::new(decoder)
    } else if name.ends_with(".xz") {
        let stream = liblzma::stream::Stream::new_stream_decoder(INDEX_LIMIT, 0).map_err(io::Error::other).map_err(damaged)?;
        Box::new(liblzma::read::XzDecoder::new_stream(data, stream))
    } else {
        Box::new(data)
    };
    let mut out = Vec::new();
    reader.take(limit.saturating_add(1)).read_to_end(&mut out).map_err(damaged)?;
    if out.len() as u64 > limit {
        return Err(damaged(io::ErrorKind::FileTooLarge.into()));
    }
    Ok(out)
}

/// Elements and text, in order (what reading a repository's XML needs).
enum X {
    Start(String, Vec<(String, String)>),
    End(String),
    Text(String),
}

/// Visit one element at a time. A package near the start of a broken
/// index is no reason to accept the rest of the download.
fn xml(text: &str, mut visit: impl FnMut(usize, X)) -> Option<()> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(text);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0;
    let mut root = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => {
                if depth == 0 && std::mem::replace(&mut root, true) || depth >= 128 || e.len() > 64 * 1024 {
                    return None;
                }
                depth += 1;
                let mut attrs = Vec::new();
                for a in e.attributes() {
                    let a = a.ok()?;
                    let key = a.key.local_name().as_ref().to_owned();
                    if matches!(key.as_str(), "type" | "href" | "ver" | "package") {
                        attrs.push((key, a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok()?.into_owned()));
                    }
                }
                visit(depth, X::Start(e.local_name().as_ref().to_owned(), attrs));
            }
            Event::End(e) => {
                visit(depth, X::End(e.local_name().as_ref().to_owned()));
                depth = depth.checked_sub(1)?;
            }
            Event::Text(t) => {
                let text = t.xml10_content();
                if depth == 0 && !text.trim().is_empty() {
                    return None;
                }
                if depth == 3 {
                    visit(depth, X::Text(text.into_owned()));
                }
            }
            Event::Eof => return (root && depth == 0).then_some(()),
            Event::DocType(_) => return None,
            _ => {}
        }
    }
}

fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Where repomd.xml says the primary index is.
fn primary_href(repomd: &str) -> Option<String> {
    let mut primary = false;
    let mut href = None;
    xml(repomd, |depth, x| match x {
        X::Start(n, a) if depth == 2 && n == "data" => primary = attr(&a, "type") == Some("primary"),
        X::End(n) if depth == 2 && n == "data" => primary = false,
        X::Start(n, a) if depth == 3 && n == "location" && primary && href.is_none() => href = attr(&a, "href").map(str::to_owned),
        _ => {}
    })?;
    href
}

/// A version's numbers, for a version of digits and dots only (`148.0.7778.96`).
/// A version names its folder, so nothing else is accepted.
fn version_key(version: &str) -> Option<Vec<u64>> {
    if version.len() > 128 {
        return None;
    }
    version.split('.').map(|part| if part.bytes().all(|b| b.is_ascii_digit()) { part.parse().ok() } else { None }).collect()
}

/// The newest `google-chrome-stable` in a primary index.
fn newest(primary: &str) -> Option<Package> {
    let mut best: Option<(Vec<u64>, Package)> = None;
    let (mut name, mut version, mut href, mut sha256, mut size) = (String::new(), String::new(), String::new(), String::new(), 0u64);
    let mut field = String::new();
    let mut sha = false;
    xml(primary, |depth, x| match x {
        X::Start(n, _) if depth == 2 && n == "package" => {
            field.clear();
            (name, version, href, sha256, size) = Default::default();
        }
        X::Start(n, a) if depth == 3 => {
            match n.as_str() {
                "version" => version = attr(&a, "ver").unwrap_or_default().to_owned(),
                "location" => href = attr(&a, "href").unwrap_or_default().to_owned(),
                "size" => size = attr(&a, "package").and_then(|s| s.parse().ok()).unwrap_or(0),
                "checksum" => sha = attr(&a, "type") == Some("sha256"),
                _ => {}
            }
            field = n;
        }
        X::Text(t) => match field.as_str() {
            "name" => name.push_str(t.trim()),
            "checksum" if sha => sha256.push_str(t.trim()),
            _ => {}
        },
        X::End(n) if depth == 2 && n == "package" => {
            if name == PACKAGE
                && !href.is_empty()
                && sha256.len() == 64
                && let Some(key) = version_key(&version)
                && best.as_ref().is_none_or(|(k, _)| key > *k)
            {
                best = Some((key, Package { version: version.clone(), href: href.clone(), sha256: sha256.clone(), size }));
            }
        }
        X::End(_) => field.clear(),
        _ => {}
    })?;
    best.map(|(_, p)| p)
}

/// Ask the repository for the newest Chrome.
pub fn latest() -> Result<Package, String> {
    let agent = agent();
    let base = format!("{REPO}/{}", arch()?);
    let repomd = read_all(get(&agent, &format!("{base}/repodata/repomd.xml"))?, 1 << 20)?;
    let href = primary_href(&String::from_utf8_lossy(&repomd)).ok_or("The repository has no package index.")?;
    let packed = read_all(get(&agent, &format!("{base}/{href}"))?, INDEX_LIMIT)?;
    let primary = decompress(&href, &packed, INDEX_LIMIT)?;
    newest(&String::from_utf8_lossy(&primary)).ok_or_else(|| format!("The repository has no {PACKAGE}."))
}

/// Download, check, unpack and set up Chrome; `tell` hears how it goes
/// (from this thread) and `cancel` stops it between reads.
pub fn install(cancel: &AtomicBool, tell: &dyn Fn(Progress)) {
    tell(match run(cancel, tell) {
        Ok(Some(path)) => Progress::Done(path),
        Ok(None) => Progress::Cancelled,
        Err(_) if cancel.load(Ordering::Relaxed) => Progress::Cancelled,
        Err(e) => Progress::Failed(e),
    });
}

fn run(cancel: &AtomicBool, tell: &dyn Fn(Progress)) -> Result<Option<PathBuf>, String> {
    run_with(cancel, tell, latest)
}

fn run_with(cancel: &AtomicBool, tell: &dyn Fn(Progress), latest: impl FnOnce() -> Result<Package, String>) -> Result<Option<PathBuf>, String> {
    tell(Progress::Looking);
    let _lock = lock_install(&root()).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock => "Chrome is already being installed or updated. Try again when that has finished.".into(),
        _ => e.to_string(),
    })?;
    let package = latest()?;
    put_in(package, cancel, tell)
}

/// The version `current` points at.
pub fn current_version() -> Option<String> {
    current_in(&root())
}

fn current_in(root: &Path) -> Option<String> {
    let target = fs::read_link(root.join("current")).ok()?;
    let name = target.file_name()?.to_str()?;
    version_key(name)?;
    let folder = root.join(target.as_path());
    (folder == root.join(name) || fs::canonicalize(&folder).ok()? == fs::canonicalize(root.join(name)).ok()?).then(|| name.to_owned())
}

/// How often to look for a newer Chrome.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether it's time to look for a newer Chrome (not looked for a day).
pub fn update_due() -> bool {
    let stamp = root().join(".checked");
    stamp.symlink_metadata().ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_none_or(|age| age >= CHECK_EVERY)
}

/// Foreground installs and the quiet updater hold this descriptor throughout
/// an update. The lock file stays in place so both paths lock the same inode.
/// Scratch folders found once the lock is held belong to an installer that
/// was killed, so they are removed.
fn lock_install(root: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(root)?;
    let path = root.join(".install.lock");
    let file = match fs::File::options().write(true).create_new(true).mode(0o600).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let pinned = fs::File::options().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(&path)?;
            if !pinned.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            fs::File::options().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?
        }
        Err(e) => return Err(e),
    };
    file.try_lock()?;
    let current = path.symlink_metadata()?;
    let held = file.metadata()?;
    if !current.is_file() || (current.dev(), current.ino()) != (held.dev(), held.ino()) {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(UNPACK_PREFIX) || name.starts_with(SWITCH_PREFIX)) && entry.file_type().is_ok_and(|ty| ty.is_dir()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    Ok(file)
}

/// Look for a newer Chrome and put it in beside the one in use (which
/// keeps running; the next start is the new one). Quiet: what happened
/// goes to the log. One at a time.
pub fn update_quietly() {
    update_with(|| {
        olo_net::http::wait_for_network();
        let package = latest()?;
        if current_version().as_deref() == Some(package.version.as_str()) {
            return Ok(None);
        }
        eprintln!("olo-chrome: updating Chrome to {}", package.version);
        put_in(package, &AtomicBool::new(false), &|_| {})
    });
}

fn update_with(update: impl FnOnce() -> Result<Option<PathBuf>, String>) {
    let root = root();
    let Ok(_lock) = lock_install(&root) else { return };
    let _ = publish(&root, ".checked", b"");
    match update() {
        Ok(Some(p)) => eprintln!("olo-chrome: Chrome updated: {}", p.display()),
        Ok(None) => {}
        Err(e) => eprintln!("olo-chrome: couldn't update Chrome: {e}"),
    }
}

/// Download, check and unpack `package`, and make it the current one.
fn put_in(package: Package, cancel: &AtomicBool, tell: &dyn Fn(Progress)) -> Result<Option<PathBuf>, String> {
    put_in_with(package, cancel, tell, download)
}

fn put_in_with(
    package: Package,
    cancel: &AtomicBool,
    tell: &dyn Fn(Progress),
    download: impl FnOnce(&Package, &mut fs::File, &AtomicBool, &dyn Fn(Progress)) -> Result<Option<()>, String>,
) -> Result<Option<PathBuf>, String> {
    version_key(&package.version).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData).to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let root = root();
    // Another installer put this version in while this one waited. Its
    // files are left alone, since Chrome may be running from them, and
    // its icons and desktop entry are written again in case that failed.
    if current_version().as_deref() == Some(package.version.as_str())
        && let Some(path) = installed()
    {
        set_up(&root.join(&package.version))?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        return Ok(Some(path));
    }
    fs::create_dir_all(&root).map_err(|e| format!("Couldn't make {}: {e}.", root.display()))?;
    let mut rpm = tempfile::tempfile_in(&root).map_err(|e| e.to_string())?;
    if download(&package, &mut rpm, cancel, tell)?.is_none() {
        return Ok(None);
    }
    tell(Progress::Unpacking { version: package.version.clone() });
    rpm.rewind().map_err(|e| e.to_string())?;
    let scratch = tempfile::Builder::new().prefix(UNPACK_PREFIX).permissions(fs::Permissions::from_mode(0o700)).tempdir_in(&root).map_err(|e| e.to_string())?;
    let staging = scratch.path().join("payload");
    if !unpack_rpm(io::BufReader::new(rpm), &staging, cancel)? {
        return Ok(None);
    }
    finish_install(&root, &package.version, &staging).map(Some)
}

fn finish_install(root: &Path, version: &str, staging: &Path) -> Result<PathBuf, String> {
    version_key(version).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData).to_string())?;
    // A link could stop resolving once the folder moves to its version's name.
    let launcher = staging.join("google-chrome");
    if !launcher.symlink_metadata().is_ok_and(|m| m.is_file()) || olo_xdg::chrome::runnable(launcher).is_none() {
        let _ = fs::remove_dir_all(staging);
        return Err("The package didn't hold Chrome.".into());
    }
    let desktop = DesktopFiles::prepare(staging).inspect_err(|_| {
        let _ = fs::remove_dir_all(staging);
    })?;
    let switch = tempfile::Builder::new().prefix(SWITCH_PREFIX).permissions(fs::Permissions::from_mode(0o700)).tempdir_in(root).map_err(|e| e.to_string())?;
    let link = switch.path().join("current");
    symlink(version, &link).map_err(|e| e.to_string())?;
    let dest = root.join(version);
    let before = current_in(root);
    let _ = fs::remove_dir_all(&dest);
    fs::rename(staging, &dest).map_err(|e| e.to_string())?;
    // `current` switches over in one step.
    fs::rename(&link, root.join("current")).map_err(|e| e.to_string())?;
    // Older versions go, but not the one just replaced: it may still be
    // running, and Chrome reads its files as it goes.
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = e.file_name();
        if let Some(n) = name.to_str()
            && n != version
            && before.as_deref() != Some(n)
            && version_key(n).is_some()
            && e.file_type().is_ok_and(|ty| ty.is_dir())
        {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    desktop.publish()?;
    Ok(dest.join("google-chrome"))
}

/// Into `to`, checking the sha256; None if cancelled. Across a network
/// change (a cable pulled, Wi-Fi left) it goes on where it broke off, on
/// the new one (`olo_net::http::Download`; Cancel ends a wait for one).
fn download(package: &Package, file: &mut fs::File, cancel: &AtomicBool, tell: &dyn Fn(Progress)) -> Result<Option<()>, String> {
    let agent = agent();
    let url = format!("{REPO}/{}/{}", arch()?, package.href);
    let mut body = olo_net::http::Download::start(&agent, &url, None, Some(cancel)).map_err(|e| format!("Couldn't download Chrome: {e}."))?;
    let total = body.total().unwrap_or(package.size);
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let (mut got, mut told) = (0u64, Instant::now() - Duration::from_secs(1));
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let n = body.read(&mut buf).map_err(|e| format!("The download stopped: {e}."))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        got += n as u64;
        if told.elapsed() >= Duration::from_millis(100) {
            tell(Progress::Downloading { version: package.version.clone(), got, total });
            told = Instant::now();
        }
    }
    tell(Progress::Downloading { version: package.version.clone(), got, total });
    let sum: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !sum.eq_ignore_ascii_case(&package.sha256) {
        return Err("The download doesn't match the repository's checksum, so it wasn't installed.".into());
    }
    Ok(Some(()))
}

/// An rpm header: its strings by tag (the payload's compressor), and
/// the rest as it is, for the files' arrays ([`Header::files`]).
#[derive(Default)]
struct Header {
    /// Each entry: its tag, type, offset in `data` and count.
    index: Vec<(u32, u32, usize, usize)>,
    data: Vec<u8>,
}

/// A file of the package as its header says it: what the payload's
/// newer form leaves out of the archive (rpm 6's "stripped" cpio, whose
/// entries are only a number: the file's place in these).
#[derive(Debug, Clone, PartialEq)]
struct PackageFile {
    /// As an archive names it: `./opt/google/chrome/chrome`.
    name: String,
    mode: u32,
    size: u64,
    inode: u64,
    /// How many names the file has (hard links: its data comes with the
    /// last of them).
    links: u64,
}

impl Header {
    fn get(&self, tag: u32) -> Option<(u32, usize, usize)> {
        self.index.iter().find(|e| e.0 == tag).map(|e| (e.1, e.2, e.3))
    }

    /// An array of numbers (16, 32 or 64 bits each, big-endian).
    fn numbers(&self, tag: u32) -> Vec<u64> {
        let Some((kind, offset, count)) = self.get(tag) else { return Vec::new() };
        let width = match kind {
            3 => 2,
            4 => 4,
            5 => 8,
            _ => return Vec::new(),
        };
        (0..count).map_while(|i| self.data.get(offset + i * width..offset + (i + 1) * width)).map(|b| b.iter().fold(0u64, |n, byte| n << 8 | u64::from(*byte))).collect()
    }

    /// An array of strings (each ended by a zero).
    fn texts(&self, tag: u32) -> Vec<String> {
        let Some((kind, mut offset, count)) = self.get(tag) else { return Vec::new() };
        if !matches!(kind, 6 | 8 | 9) {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count.min(100_000));
        for _ in 0..count {
            let Some(rest) = self.data.get(offset..) else { break };
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            out.push(String::from_utf8_lossy(&rest[..end]).into_owned());
            offset += end + 1;
        }
        out
    }

    /// The package's files, in the header's order: names from the
    /// folders' and the files' own (DIRNAMES, DIRINDEXES, BASENAMES),
    /// sizes (LONGFILESIZES, else FILESIZES), modes, and inodes (and
    /// link counts, where given) for hard links. A name longer than an
    /// archive entry's may be, or names that add up past [`NAMES_LIMIT`],
    /// are refused before any of them is built: many files can share one
    /// long folder name.
    fn files(&self) -> Result<Vec<PackageFile>, String> {
        const FILESIZES: u32 = 1028;
        const FILEMODES: u32 = 1030;
        const FILEINODES: u32 = 1096;
        const DIRINDEXES: u32 = 1116;
        const BASENAMES: u32 = 1117;
        const DIRNAMES: u32 = 1118;
        const LONGFILESIZES: u32 = 5008;
        const FILENLINKS: u32 = 5045;
        // A count in the index alone must never drive an allocation.
        // Bound each decoded column as well as the original header.
        for tag in [BASENAMES, DIRNAMES, DIRINDEXES, FILESIZES, LONGFILESIZES, FILEMODES, FILEINODES, FILENLINKS] {
            let Some((kind, offset, count)) = self.get(tag) else { continue };
            let unit = match kind {
                3 => 2,
                4 => 4,
                5 => 8,
                6 | 8 | 9 => 1,
                _ => return Err("The package's header is damaged.".into()),
            };
            if count > (INDEX_LIMIT as usize / std::mem::size_of::<PackageFile>()) || count > self.data.len().saturating_sub(offset) / unit {
                return Err("The package's header is damaged.".into());
            }
        }
        let (bases, dirs, at) = (self.texts(BASENAMES), self.texts(DIRNAMES), self.numbers(DIRINDEXES));
        let sizes = Some(self.numbers(LONGFILESIZES)).filter(|s| !s.is_empty()).unwrap_or_else(|| self.numbers(FILESIZES));
        let (modes, inodes, links) = (self.numbers(FILEMODES), self.numbers(FILEINODES), self.numbers(FILENLINKS));
        // Without FILENLINKS, count each regular inode once.
        let mut counts = HashMap::<u64, u64>::new();
        if links.len() < inodes.len() {
            for (&inode, &mode) in inodes.iter().zip(&modes) {
                if mode & 0o170000 == 0o100000 {
                    *counts.entry(inode).or_default() += 1;
                }
            }
        }
        let sharing = |i: usize| links.get(i).or_else(|| inodes.get(i).and_then(|inode| counts.get(inode))).copied().unwrap_or(1);
        let mut left = NAMES_LIMIT;
        bases
            .iter()
            .enumerate()
            .map(|(i, base)| {
                let dir = at.get(i).and_then(|d| dirs.get(*d as usize)).map_or("/", String::as_str);
                // The leading dot, the folder, the name and its terminator.
                let len = dir.len() as u64 + base.len() as u64 + 2;
                if len > CPIO_PATH_LIMIT.min(left) {
                    return Err("The package's header is damaged.".to_owned());
                }
                left -= len;
                Ok(PackageFile {
                    name: format!(".{dir}{base}"),
                    mode: modes.get(i).copied().unwrap_or(0) as u32,
                    size: sizes.get(i).copied().unwrap_or(0),
                    inode: inodes.get(i).copied().unwrap_or(0),
                    links: sharing(i),
                })
            })
            .collect()
    }
}

fn read_header(r: &mut impl Read, pad: bool) -> Result<Header, String> {
    let mut head = [0u8; 16];
    r.read_exact(&mut head).map_err(|_| "The package is cut short.")?;
    if head[..3] != [0x8e, 0xad, 0xe8] {
        return Err("This isn't an rpm package.".into());
    }
    let count = u32::from_be_bytes(head[8..12].try_into().unwrap()) as usize;
    let size = u32::from_be_bytes(head[12..16].try_into().unwrap()) as usize;
    if count > 100_000 || size > 64 << 20 {
        return Err("The package's header is damaged.".into());
    }
    let mut index = vec![0u8; count * 16];
    let mut data = vec![0u8; size];
    r.read_exact(&mut index).and_then(|_| r.read_exact(&mut data)).map_err(|_| "The package is cut short.")?;
    if pad && !size.is_multiple_of(8) {
        let mut skip = vec![0u8; 8 - size % 8];
        r.read_exact(&mut skip).map_err(|_| "The package is cut short.")?;
    }
    let mut out = Header::default();
    for e in index.chunks(16) {
        let word = |i: usize| u32::from_be_bytes(e[i..i + 4].try_into().unwrap());
        let (tag, kind, offset, count) = (word(0), word(4), word(8) as usize, word(12) as usize);
        out.index.push((tag, kind, offset, count));
    }
    out.data = data;
    Ok(out)
}

const PAYLOAD_COMPRESSOR: u32 = 1125;

/// Unpack Chrome's files from an rpm into `dest`; false if cancelled.
fn unpack_rpm(mut r: impl Read, dest: &Path, cancel: &AtomicBool) -> Result<bool, String> {
    let mut lead = [0u8; 96];
    r.read_exact(&mut lead).map_err(|_| "The package is cut short.")?;
    if lead[..4] != [0xed, 0xab, 0xee, 0xdb] {
        return Err("This isn't an rpm package.".into());
    }
    read_header(&mut r, true)?; // the signature
    let header = read_header(&mut r, false)?;
    let files = header.files()?;
    let compressor = match header.get(PAYLOAD_COMPRESSOR) {
        None => "gzip",
        Some((6, offset, 1)) => {
            let data = header.data.get(offset..).ok_or("The package's header is damaged.")?;
            let end = data.iter().take(64).position(|&b| b == 0).ok_or("The package's header is damaged.")?;
            std::str::from_utf8(&data[..end]).map_err(|_| "The package's header is damaged.")?
        }
        _ => return Err("The package's header is damaged.".into()),
    };
    let payload: Box<dyn Read> = match compressor {
        "xz" | "lzma" => {
            let stream = liblzma::stream::Stream::new_stream_decoder(128 << 20, 0).map_err(|e| e.to_string())?;
            Box::new(liblzma::read::XzDecoder::new_stream(r, stream))
        }
        "zstd" => Box::new(zstd::stream::read::Decoder::new(r).map_err(|e| e.to_string())?),
        "gzip" => Box::new(flate2::read::GzDecoder::new(r)),
        other => return Err(format!("The package is compressed with {other}, which Olo can't unpack.")),
    };
    unpack_cpio(payload, dest, cancel, &files)
}

/// Open each folder from its parent. An earlier package link must
/// never become a directory for a later file.
fn folder(root: &fs::File, path: &Path) -> io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    let mut dir = root.try_clone()?;
    for name in path.components() {
        let std::path::Component::Normal(name) = name else { return Err(io::ErrorKind::InvalidData.into()) };
        let open = || openat(&dir, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty());
        let child = match open() {
            Err(rustix::io::Errno::NOENT) => {
                mkdirat(&dir, name, Mode::from_raw_mode(0o755))?;
                open()?
            }
            other => other?,
        };
        dir = child.into();
    }
    Ok(dir)
}

fn parent<'a>(root: &fs::File, path: &'a Path) -> io::Result<(fs::File, &'a std::ffi::OsStr)> {
    let dir = folder(root, path.parent().ok_or(io::ErrorKind::InvalidData)?)?;
    Ok((dir, path.file_name().ok_or(io::ErrorKind::InvalidData)?))
}

/// The files under [`PREFIX`] in a cpio archive, into `dest`: "newc"
/// (each entry says its name, mode and size), or rpm 6's stripped form
/// (`07070X` and a number: the file's place in `files`, the package
/// header's list, which says the rest; Chrome's packages since
/// 157.0.8103.78, built with rpm 6: the updater said "in a form Olo
/// can't unpack" and Chrome stayed as it was, 2026-11-17). An archive
/// may hold both, and ends as newc's do.
fn unpack_cpio(mut r: impl Read, dest: &Path, cancel: &AtomicBool, files: &[PackageFile]) -> Result<bool, String> {
    let damaged = |e: io::Error| format!("The package's contents are damaged: {e}.");
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    use rustix::fs::{AtFlags, Mode, OFlags, linkat, openat, symlinkat};
    let root = fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(dest).map_err(damaged)?;
    // Hard links: names waiting for the data that comes with the last one.
    let mut links: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    // (Stripped: how many of an inode's names have come; its data is
    // with the last.)
    let mut seen: HashMap<u64, u64> = HashMap::new();
    let mut at = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let mut magic = [0u8; 6];
        r.read_exact(&mut magic).map_err(damaged)?;
        // What the entry is, and how much of the archive is its data.
        let (name, ino, mode, nlink, size) = match &magic {
            b"070701" | b"070702" => {
                let mut head = [0u8; 104];
                r.read_exact(&mut head).map_err(damaged)?;
                let field = |i: usize| u64::from_str_radix(std::str::from_utf8(&head[i * 8..8 + i * 8]).unwrap_or("0"), 16).unwrap_or(0);
                let (ino, mode, nlink, size, namesize) = (field(0), field(1) as u32, field(4), field(6), field(11));
                if !(1..=CPIO_PATH_LIMIT).contains(&namesize) {
                    return Err(damaged(io::ErrorKind::InvalidData.into()));
                }
                let namesize = namesize as usize;
                let mut name = vec![0u8; namesize];
                r.read_exact(&mut name).map_err(damaged)?;
                at += 110 + namesize as u64;
                (String::from_utf8_lossy(&name[..namesize.saturating_sub(1)]).into_owned(), ino, mode, nlink, size)
            }
            b"07070X" => {
                let mut number = [0u8; 8];
                r.read_exact(&mut number).map_err(damaged)?;
                at += 14;
                let file = std::str::from_utf8(&number).ok().and_then(|n| usize::from_str_radix(n, 16).ok()).and_then(|i| files.get(i));
                let Some(f) = file else { return Err("The package's contents name a file its header doesn't have.".into()) };
                let kind = f.mode & 0o170000;
                // Data for a file, with the last of its names, and for a
                // link (where it goes, as in newc); none for a folder.
                let last = f.links <= 1 || {
                    let n = seen.entry(f.inode).or_insert(0);
                    *n += 1;
                    *n == f.links
                };
                let size = match kind {
                    0o100000 if last => f.size,
                    0o120000 => f.size,
                    _ => 0,
                };
                (f.name.clone(), f.inode, f.mode, f.links, size)
            }
            _ => return Err("The package's contents are in a form Olo can't unpack.".into()),
        };
        skip(&mut r, pad4(at))?;
        at += pad4(at);
        if name == "TRAILER!!!" {
            return Ok(true);
        }
        if mode & 0o170000 == 0o120000 && size > CPIO_PATH_LIMIT {
            return Err(damaged(io::ErrorKind::InvalidData.into()));
        }
        let path = name.strip_prefix(PREFIX).filter(|r| !r.is_empty() && !r.split('/').any(|c| c == ".." || c == "." || c.is_empty())).map(Path::new);
        match (mode & 0o170000, path) {
            (0o040000, Some(p)) => {
                folder(&root, p).map_err(damaged)?;
            }
            (0o120000, Some(p)) => {
                let mut target = vec![0u8; size as usize];
                r.read_exact(&mut target).map_err(damaged)?;
                let (dir, leaf) = parent(&root, p).map_err(damaged)?;
                symlinkat(target.as_slice(), dir, leaf).map_err(|e| damaged(e.into()))?;
                at += size;
                skip(&mut r, pad4(at))?;
                at += pad4(at);
                continue;
            }
            (0o100000, Some(p)) if size == 0 && nlink > 1 => links.entry(ino).or_default().push(p.to_owned()),
            (0o100000, Some(p)) => {
                let (dir, leaf) = parent(&root, p).map_err(damaged)?;
                let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                let mut f = fs::File::from(openat(&dir, leaf, flags, Mode::from_raw_mode(0o600)).map_err(|e| damaged(e.into()))?);
                if io::copy(&mut (&mut r).take(size), &mut f).map_err(damaged)? != size {
                    return Err(damaged(io::ErrorKind::UnexpectedEof.into()));
                }
                // No setuid or setgid bits in a per-user installation.
                f.set_permissions(fs::Permissions::from_mode(mode & 0o777)).map_err(damaged)?;
                for other in links.remove(&ino).unwrap_or_default() {
                    let (to, name) = parent(&root, &other).map_err(damaged)?;
                    linkat(&dir, leaf, to, name, AtFlags::empty()).map_err(|e| damaged(e.into()))?;
                }
                at += size;
                skip(&mut r, pad4(at))?;
                at += pad4(at);
                continue;
            }
            _ => {}
        }
        skip(&mut r, size)?;
        at += size;
        skip(&mut r, pad4(at))?;
        at += pad4(at);
    }
}

fn pad4(at: u64) -> u64 {
    (4 - at % 4) % 4
}

fn skip(r: &mut impl Read, n: u64) -> Result<(), String> {
    let copied = io::copy(&mut r.take(n), &mut io::sink()).map_err(|e| e.to_string())?;
    if copied == n { Ok(()) } else { Err("The package is cut short.".into()) }
}

/// Chrome's icons into the hicolor theme and a desktop entry that starts
/// it through this program (so it can be set up and updated here).
pub fn set_up(dir: &Path) -> Result<(), String> {
    DesktopFiles::prepare(dir)?.publish()
}

struct DesktopFiles {
    icons: Vec<(u16, Vec<u8>)>,
    entry: String,
}

impl DesktopFiles {
    fn prepare(dir: &Path) -> Result<Self, String> {
        const MOST_ICON_BYTES: u64 = 4 << 20;
        let mut icons = Vec::new();
        for px in [16, 24, 32, 48, 64, 128, 256] {
            let from = dir.join(format!("product_logo_{px}.png"));
            let icon = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&from) {
                Ok(icon) if !icon.metadata().map_err(|e| e.to_string())?.is_file() => continue,
                Ok(icon) => icon,
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidInput) => continue,
                Err(e) => return Err(e.to_string()),
            };
            let bytes = file::read_bounded(icon, MOST_ICON_BYTES).map_err(|e| e.to_string())?;
            icons.push((px, bytes));
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        exe.to_str().ok_or("The path to olo-chrome isn’t valid UTF-8.")?;
        Ok(Self { icons, entry: desktop_entry(&exe) })
    }

    fn publish(self) -> Result<(), String> {
        let data = data_home();
        let icons = data.join("icons/hicolor");
        for (px, bytes) in self.icons {
            let to = icons.join(format!("{px}x{px}/apps"));
            publish(&to, "google-chrome.png", &bytes).map_err(|e| e.to_string())?;
        }
        let apps = data.join("applications");
        publish_launcher(&apps, &self.entry).map_err(|e| e.to_string())?;
        // The default browser, unless the person chose another.
        olo_xdg::open::offer_browser(&apps).map(drop).map_err(|e| e.to_string())
    }
}

fn publish(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut staging = tempfile::Builder::new().prefix(".olo-chrome-").permissions(fs::Permissions::from_mode(0o666)).tempfile_in(dir)?;
    staging.write_all(bytes)?;
    staging.persist(dir.join(name)).map_err(|e| e.error)?;
    Ok(())
}

/// Recognize complete entries from earlier releases, including the
/// unquoted executable and the name before Olo. Extra arguments, a
/// different application or any other customization belong to the user.
fn generated(entry: &str) -> bool {
    let Some(word) = entry.lines().find_map(|line| line.strip_prefix("Exec=")).and_then(|line| line.strip_suffix(" %U")) else { return false };
    let path = word.strip_prefix('"').and_then(|word| word.strip_suffix('"')).unwrap_or(word);
    if !path.starts_with('/') || !matches!(path.rsplit('/').next(), Some("olo-chrome" | "tabula-chrome")) {
        return false;
    }
    let original = entry_text(word);
    entry == original || entry == original.replace("# Olo lists", "# Tabula lists")
}

fn publish_launcher(apps: &Path, wanted: &str) -> io::Result<()> {
    fs::create_dir_all(apps)?;
    let path = apps.join(olo_xdg::open::CHROME_ENTRY);
    let mut draft = tempfile::Builder::new().prefix(".olo-chrome-").permissions(fs::Permissions::from_mode(0o666)).tempfile_in(apps)?;
    draft.write_all(wanted.as_bytes())?;
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            let Some(current) = olo_xdg::reference::read_text(&path, olo_xdg::desktop_entry::LARGEST) else { return Ok(()) };
            if current != wanted && generated(&current) {
                draft.as_file().set_permissions(fs::Permissions::from_mode(meta.mode() & 0o777))?;
                let fresh = path.symlink_metadata()?;
                if meta.dev() == fresh.dev() && meta.ino() == fresh.ino() && meta.ctime() == fresh.ctime() && meta.ctime_nsec() == fresh.ctime_nsec() {
                    draft.persist(path).map_err(|e| e.error)?;
                }
            }
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Err(e) = draft.persist_noclobber(path)
                && e.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.error);
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Leave a customized launcher in place on subsequent starts too.
pub fn entry_is_current(exe: &Path) -> bool {
    let path = data_home().join("applications").join(olo_xdg::open::CHROME_ENTRY);
    olo_xdg::reference::read_text(&path, olo_xdg::desktop_entry::LARGEST).is_some_and(|t| t == desktop_entry(exe) || !generated(&t))
}

/// A path with white space or a character the Desktop Entry specification
/// reserves is quoted, and escaped as a string value and then as a quoted
/// argument. Any other path is written as it is, which every reader of the
/// entry takes as one word.
fn exec_word(exe: &Path) -> String {
    const RESERVED: &str = "\"'\\><~|&;$*?#()`";
    let path = exe.to_string_lossy();
    if !path.contains(|ch: char| ch.is_whitespace() || ch.is_control() || RESERVED.contains(ch)) {
        return path.replace('%', "%%");
    }
    let mut word = String::with_capacity(path.len() + 2);
    word.push('"');
    // The desktop-entry value is unescaped before the quoted word is split.
    for ch in path.chars() {
        match ch {
            '\\' => word.push_str(r"\\\\"),
            '"' | '$' | '`' => {
                word.push_str(r"\\");
                word.push(ch);
            }
            '%' => word.push_str("%%"),
            '\n' => word.push_str(r"\n"),
            '\r' => word.push_str(r"\r"),
            '\t' => word.push_str(r"\t"),
            _ => word.push(ch),
        }
    }
    word.push('"');
    word
}

fn desktop_entry(exe: &Path) -> String {
    entry_text(&exec_word(exe))
}

fn entry_text(exe: &str) -> String {
    format!(
        "[Desktop Entry]
Version=1.0
Name=Google Chrome
GenericName=Web Browser
Comment=Access the Internet
Exec={exe} %U
StartupNotify=true
Terminal=false
Icon=google-chrome
Type=Application
Categories=Network;WebBrowser;
MimeType=application/pdf;application/rdf+xml;application/rss+xml;application/xhtml+xml;application/xhtml_xml;application/xml;image/gif;image/jpeg;image/png;image/webp;text/html;text/xml;x-scheme-handler/http;x-scheme-handler/https;
StartupWMClass=google-chrome
# Olo lists Google Chrome among its own applications.
NoDisplay=true
Actions=new-window;new-private-window;

[Desktop Action new-window]
Name=New Window
Exec={exe} --new-window

[Desktop Action new-private-window]
Name=New Incognito Window
Exec={exe} --incognito
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_private_data(run: impl FnOnce(&Path)) {
        const CHILD: &str = "OLO_TEST_CHROME_INSTALL_DATA";
        let thread = std::thread::current();
        let args = ["--exact", thread.name().unwrap(), "--nocapture"];
        // SAFETY: getppid takes no arguments.
        let parent = unsafe { libc::getppid() };
        if std::env::var(CHILD).ok() == Some(parent.to_string()) && std::env::args_os().skip(1).collect::<Vec<_>>() == args {
            let root = std::env::current_dir().unwrap();
            assert_eq!(std::env::var_os("HOME").as_deref(), Some(root.join("home").as_os_str()));
            assert_eq!(std::env::var_os("XDG_DATA_HOME").as_deref(), Some(root.join("data").as_os_str()));
            run(&root);
            fs::write(root.join("finished"), []).unwrap();
            return;
        }
        let dir = crate::test_dir::new("chrome-install-data-");
        let root = dir.path();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(args)
            .current_dir(root)
            .env_clear()
            .env(CHILD, std::process::id().to_string())
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("TMPDIR", root)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success() && root.join("finished").is_file());
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("Chrome file setup did not return");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn fifo(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The name is NUL-terminated and inside the fixture directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn setup_leaves_the_old_desktop_temporary_file_in_place() {
        in_private_data(|root| {
            let apps = root.join("data/applications");
            fs::create_dir_all(&apps).unwrap();
            let temporary = apps.join(".google-chrome.desktop.new");
            fs::write(&temporary, b"keep these bytes").unwrap();
            set_up(&root.join("package")).unwrap();
            assert_eq!(fs::read(&temporary).unwrap(), b"keep these bytes");
            assert!(entry_is_current(&std::env::current_exe().unwrap()));
            let entry = apps.join(olo_xdg::open::CHROME_ENTRY);
            assert_eq!(fs::metadata(&entry).unwrap().permissions().mode() & 0o777, fs::metadata(&temporary).unwrap().permissions().mode() & 0o777);
        });
    }

    #[test]
    fn setup_does_not_open_the_old_desktop_temporary_fifo() {
        use std::os::unix::fs::FileTypeExt;

        in_private_data(|root| {
            let apps = root.join("data/applications");
            fs::create_dir_all(&apps).unwrap();
            let temporary = apps.join(".google-chrome.desktop.new");
            fifo(&temporary);
            set_up(&root.join("package")).unwrap();
            assert!(temporary.symlink_metadata().unwrap().file_type().is_fifo());
            assert!(entry_is_current(&std::env::current_exe().unwrap()));
        });
    }

    #[test]
    fn the_entry_check_rejects_a_fifo_without_waiting() {
        in_private_data(|root| {
            let apps = root.join("data/applications");
            fs::create_dir_all(&apps).unwrap();
            fifo(&apps.join(olo_xdg::open::CHROME_ENTRY));
            assert!(!entry_is_current(&std::env::current_exe().unwrap()));
        });
    }

    #[test]
    fn setup_publishes_the_whole_icon_without_opening_the_old_fifo() {
        in_private_data(|root| {
            let png = include_bytes!("../../../crates/richtext/testdata/printer.png");
            let package = root.join("package");
            fs::create_dir(&package).unwrap();
            let from = package.join("product_logo_32.png");
            fs::write(&from, png).unwrap();
            let icons = root.join("data/icons/hicolor/32x32/apps");
            fs::create_dir_all(&icons).unwrap();
            let icon = icons.join("google-chrome.png");
            fifo(&icon);
            set_up(&package).unwrap();
            assert!(icon.symlink_metadata().unwrap().is_file());
            assert_eq!(fs::read(&icon).unwrap(), png);
            assert_eq!(fs::metadata(&icon).unwrap().permissions().mode() & 0o777, fs::metadata(&from).unwrap().permissions().mode() & 0o777);
        });
    }

    fn bad_icon_package(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("product_logo_16.png"), include_bytes!("../../../crates/richtext/testdata/printer.png")).unwrap();
        fs::File::create(dir.join("product_logo_32.png")).unwrap().set_len((4 << 20) + 1).unwrap();
    }

    fn seed_published_files(data: &Path) -> [(PathBuf, &'static [u8]); 3] {
        let files = [
            (data.join("icons/hicolor/16x16/apps/google-chrome.png"), b"previous small icon".as_slice()),
            (data.join("icons/hicolor/32x32/apps/google-chrome.png"), b"previous larger icon".as_slice()),
            (data.join("applications").join(olo_xdg::open::CHROME_ENTRY), b"previous desktop entry".as_slice()),
        ];
        for (path, bytes) in &files {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        files
    }

    #[test]
    fn setup_refuses_an_oversized_icon_before_replacing_any_installed_file() {
        in_private_data(|root| {
            let package = root.join("package");
            bad_icon_package(&package);
            let published = seed_published_files(&root.join("data"));
            assert!(set_up(&package).is_err());
            for (path, bytes) in published {
                assert!(fs::read(&path).unwrap() == bytes, "{} was replaced", path.display());
            }
        });
    }

    #[test]
    fn a_package_with_an_oversized_icon_leaves_the_previous_chrome_active() {
        in_private_data(|root| {
            let install_root = super::root();
            let previous = install_root.join("147.0");
            let existing = install_root.join("148.0");
            let staging = install_root.join(".148.0.new");
            let launcher = b"#!/bin/sh\nexit 0\n";
            fs::create_dir_all(&previous).unwrap();
            fs::create_dir(&existing).unwrap();
            fs::write(existing.join("kept"), b"the existing 148.0 directory").unwrap();
            fs::write(previous.join("google-chrome"), launcher).unwrap();
            fs::set_permissions(previous.join("google-chrome"), fs::Permissions::from_mode(0o755)).unwrap();
            symlink("147.0", install_root.join("current")).unwrap();
            let published = seed_published_files(&root.join("data"));
            bad_icon_package(&staging);
            fs::write(staging.join("google-chrome"), b"#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(staging.join("google-chrome"), fs::Permissions::from_mode(0o755)).unwrap();

            assert!(finish_install(&install_root, "148.0", &staging).is_err());
            assert_eq!(current_version().as_deref(), Some("147.0"));
            assert_eq!(fs::read(installed().unwrap()).unwrap(), launcher);
            assert_eq!(fs::read(existing.join("kept")).unwrap(), b"the existing 148.0 directory");
            assert!(!staging.exists());
            for (path, bytes) in published {
                assert!(fs::read(&path).unwrap() == bytes, "{} was replaced", path.display());
            }
        });
    }

    /// Which Chrome Olo starts: with only the computer's installed, none
    /// (the person is asked) until they choose it; chosen, it even with a
    /// copy of Olo's own there; chosen and since removed, Olo's own; Olo's
    /// own as ever where not chosen.
    #[test]
    fn olo_starts_the_installed_chrome_once_chosen() {
        let dir = crate::test_dir::new("chrome-choice-");
        let (root, system) = (dir.path().join("data/olo/chrome"), dir.path().join("opt/google/chrome"));
        let script = |at: &Path| {
            fs::create_dir_all(at).unwrap();
            fs::write(at.join("google-chrome"), b"#!/bin/sh\n").unwrap();
            fs::set_permissions(at.join("google-chrome"), fs::Permissions::from_mode(0o755)).unwrap();
        };
        let (installed, own) = (system.join("google-chrome"), root.join("current/google-chrome"));
        script(&system);
        assert_eq!(chosen_in(&root, &installed, false), None, "not chosen yet");
        assert_eq!(chosen_in(&root, &installed, true), Some((installed.clone(), false)));
        script(&root.join("147.0"));
        symlink("147.0", root.join("current")).unwrap();
        assert_eq!(chosen_in(&root, &installed, true), Some((installed.clone(), false)), "chosen over Olo's own");
        assert_eq!(chosen_in(&root, &installed, false), Some((own.clone(), true)));
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(chosen_in(&root, &installed, true), Some((own.clone(), true)), "the installed launcher cannot execute");
        fs::remove_dir_all(&system).unwrap();
        assert_eq!(chosen_in(&root, &installed, true), Some((own, true)), "the installed one gone");
    }

    #[test]
    fn finds_the_newest_package() {
        let repomd = r#"<repomd><data type="other"><location href="repodata/o.xml.gz"/></data>
            <data type="primary"><location href="repodata/abc-primary.xml.gz"/></data></repomd>"#;
        assert_eq!(primary_href(repomd).as_deref(), Some("repodata/abc-primary.xml.gz"));
        let sum = "a".repeat(64);
        let primary = format!(
            r#"<metadata>
            <package type="rpm"><name>google-chrome-stable</name><version epoch="0" ver="9.0.1.2" rel="1"/>
              <checksum type="sha256" pkgid="YES">{sum}</checksum><size package="10"/><location href="x/old.rpm"/></package>
            <package type="rpm"><name>google-chrome-stable</name><version epoch="0" ver="10.0.0.1" rel="1"/>
              <checksum type="sha256" pkgid="YES">{sum}</checksum><size package="20"/><location href="x/new.rpm"/></package>
            <package type="rpm"><name>google-chrome-beta</name><version epoch="0" ver="11.0.0.0" rel="1"/>
              <checksum type="sha256" pkgid="YES">{sum}</checksum><location href="x/beta.rpm"/></package>
            </metadata>"#
        );
        let p = newest(&primary).unwrap();
        assert_eq!((p.version.as_str(), p.href.as_str(), p.size), ("10.0.0.1", "x/new.rpm", 20));
    }

    #[test]
    fn the_repository_requires_a_dotted_numeric_version() {
        let record = |version: &str| format!("<package><name>google-chrome-stable</name>{version}<location href=\"stable.rpm\"/><checksum type=\"sha256\">{}</checksum></package>", "a".repeat(64));
        let records = ["", "<version/>", "<version ver=\"\"/>", "<version ver=\".\"/>", "<version ver=\"..\"/>", "<version ver=\"99..0\"/>", "<version ver=\"99/b\"/>"];
        assert!(records.into_iter().all(|version| newest(&format!("<metadata>{}</metadata>", record(version))).is_none()));
        let valid = record("<version ver=\"10.0.0.1\"/>");
        let invalid = record("<version ver=\"9999..0\"/>");
        assert_eq!(newest(&format!("<metadata>{invalid}{valid}</metadata>")).unwrap().version, "10.0.0.1");
    }

    #[test]
    fn an_incomplete_or_deeply_nested_index_never_supplies_a_download() {
        let package = format!(r#"<package><name>google-chrome-stable</name><version ver="1.2"/><location href="stable.rpm"/><checksum type="sha256">{}</checksum></package>"#, "a".repeat(64));
        let deep = format!("<metadata>{package}{}{}</metadata>", "<x>".repeat(256), "</x>".repeat(256));
        assert!(newest(&deep).is_none());
        assert!(newest(&format!("<metadata>{package}<package>")).is_none());
        assert!(primary_href(r#"<repomd><data type="primary"></data><location href="wrong.xml"/></repomd>"#).is_none());
    }

    #[test]
    fn repository_index_reads_stop_at_the_decoded_limit() {
        let index = b"<metadata/>";
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(index).unwrap();
        let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 1);
        xz.write_all(index).unwrap();
        let cases = [
            ("index.xml", index.to_vec()),
            ("index.xml.gz", gzip.finish().unwrap()),
            ("index.xml.zst", zstd::stream::encode_all(index.as_slice(), 1).unwrap()),
            ("index.xml.xz", xz.finish().unwrap()),
        ];
        let mut accepted = Vec::new();
        for (kind, bytes) in cases {
            assert_eq!(decompress(kind, &bytes, index.len() as u64).unwrap(), index);
            if decompress(kind, &bytes, index.len() as u64 - 1).is_ok() {
                accepted.push(kind);
            }
        }
        assert!(accepted.is_empty(), "accepted above the decoded limit: {accepted:?}");
    }

    #[test]
    fn a_foreground_install_stays_out_while_the_quiet_update_holds_the_lock() {
        in_private_data(|_| {
            fs::create_dir_all(root()).unwrap();
            let cancel = AtomicBool::new(false);
            let attempted = std::cell::Cell::new(0);
            let latest = || {
                attempted.set(attempted.get() + 1);
                Err("end the fixture here".into())
            };
            update_with(|| {
                let busy = run_with(&cancel, &|_| {}, latest).unwrap_err();
                assert_eq!(busy, "Chrome is already being installed or updated. Try again when that has finished.");
                assert_eq!(attempted.get(), 0);
                Ok(None)
            });
            assert!(run_with(&cancel, &|_| {}, latest).is_err());
            assert_eq!(attempted.get(), 1);
        });
    }

    #[test]
    fn the_install_lock_refuses_special_files() {
        in_private_data(|_| {
            let dir = root();
            fs::create_dir_all(&dir).unwrap();
            let lock = dir.join(".install.lock");
            fifo(&lock);
            assert_eq!(lock_install(&dir).unwrap_err().kind(), io::ErrorKind::InvalidInput);
            fs::remove_file(&lock).unwrap();
            let target = dir.join("other");
            fs::write(&target, b"keep these bytes").unwrap();
            symlink(&target, &lock).unwrap();
            assert_eq!(lock_install(&dir).unwrap_err().kind(), io::ErrorKind::InvalidInput);
            assert_eq!(fs::read(&target).unwrap(), b"keep these bytes");
        });
    }

    #[test]
    fn the_next_installer_removes_what_a_killed_one_left() {
        in_private_data(|_| {
            let root = root();
            let left = [root.join(".olo-chrome-unpack-killed/payload/locales"), root.join(".olo-chrome-current-killed")];
            let kept = [root.join(".148.0.new"), root.join("147.0")];
            for dir in left.iter().chain(&kept) {
                fs::create_dir_all(dir).unwrap();
            }
            update_with(|| {
                assert!(left.iter().all(|dir| !dir.exists()));
                Ok(None)
            });
            assert!(kept.iter().all(|dir| dir.is_dir()));
        });
    }

    #[test]
    fn an_update_replaces_a_fifo_check_stamp_without_opening_it() {
        in_private_data(|_| {
            let root = root();
            fs::create_dir_all(&root).unwrap();
            let stamp = root.join(".checked");
            fifo(&stamp);
            update_with(|| Ok(None));
            assert!(stamp.symlink_metadata().unwrap().is_file());
        });
    }

    #[test]
    fn an_interrupted_download_leaves_no_rpm_partial() {
        in_private_data(|_| {
            let package = Package { version: "148.0".into(), href: String::new(), sha256: String::new(), size: 0 };
            let cancel = AtomicBool::new(false);
            let options = [Err("fixture download stopped".into()), Ok(None)];
            for outcome in options {
                let result = put_in_with(package.clone(), &cancel, &|_| {}, |_, to, _, _| {
                    to.write_all(b"part of a download").unwrap();
                    outcome.clone()
                });
                assert_eq!(result, outcome.map(|_| None));
                assert_eq!(fs::read_dir(root()).unwrap().count(), 0);
            }
        });
    }

    /// 147.0 stays current when 148.0 is staged with the launcher `stage` makes.
    fn refuses_the_launcher(stage: impl FnOnce(&Path)) {
        let root = root();
        let staging = root.join("staged");
        fs::create_dir_all(&staging).unwrap();
        stage(&staging);
        symlink("147.0", root.join("current")).unwrap();
        assert!(finish_install(&root, "148.0", &staging).is_err());
        assert_eq!(current_version().as_deref(), Some("147.0"));
        assert!(!root.join("148.0").exists());
    }

    fn script(path: &Path, mode: u32) {
        fs::write(path, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn an_unrunnable_launcher_leaves_the_previous_version_active() {
        in_private_data(|_| refuses_the_launcher(|staging| script(&staging.join("google-chrome"), 0o644)));
    }

    #[test]
    fn a_launcher_its_owner_cannot_run_leaves_the_previous_version_active() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root runs a file with any execute bit
        }
        in_private_data(|_| refuses_the_launcher(|staging| script(&staging.join("google-chrome"), 0o655)));
    }

    #[test]
    fn a_linked_launcher_leaves_the_previous_version_active() {
        in_private_data(|_| {
            refuses_the_launcher(|staging| {
                script(&staging.join("chrome-wrapper"), 0o755);
                symlink("../staged/chrome-wrapper", staging.join("google-chrome")).unwrap();
            });
        });
    }

    #[test]
    fn an_invalid_version_leaves_the_install_root_intact() {
        in_private_data(|_| {
            let dir = root();
            let previous = dir.join("147.0");
            let staging = dir.join(".stage");
            fs::create_dir_all(&previous).unwrap();
            fs::create_dir(&staging).unwrap();
            fs::write(staging.join("google-chrome"), b"#!/bin/sh\n").unwrap();
            fs::set_permissions(staging.join("google-chrome"), fs::Permissions::from_mode(0o755)).unwrap();
            symlink("147.0", dir.join("current")).unwrap();
            let cancel = AtomicBool::new(false);
            let intact = || fs::read_link(dir.join("current")).is_ok_and(|to| to == Path::new("147.0")) && previous.is_dir() && staging.is_dir();
            for version in ["", ".", "..", ".148", "148/0", "148\\0", "148.\0", "148.\n"] {
                assert!(finish_install(&dir, version, &staging).is_err());
                assert!(intact(), "activating {version:?} changed the install folder");
                let package = Package { version: version.into(), href: String::new(), sha256: String::new(), size: 0 };
                assert!(put_in_with(package, &cancel, &|_| {}, |_, _, _, _| panic!("started a download")).is_err());
                assert!(intact(), "installing {version:?} changed the install folder");
            }
        });
    }

    /// Asks for 148.0 while it is installed, current and runnable.
    fn put_in_the_current_version(cancel: bool) -> Result<Option<PathBuf>, String> {
        let root = root();
        if !root.join("current").exists() {
            fs::create_dir_all(root.join("148.0")).unwrap();
            script(&root.join("148.0/google-chrome"), 0o755);
            symlink("148.0", root.join("current")).unwrap();
        }
        let package = Package { version: "148.0".into(), href: String::new(), sha256: String::new(), size: 0 };
        put_in_with(package, &AtomicBool::new(cancel), &|_| {}, |_, _, _, _| panic!("started a download"))
    }

    #[test]
    fn the_current_runnable_version_is_not_downloaded_again() {
        in_private_data(|_| assert_eq!(put_in_the_current_version(false), Ok(Some(root().join("current/google-chrome")))));
    }

    #[test]
    fn a_cancelled_install_does_not_answer_with_the_current_version() {
        in_private_data(|_| assert_eq!(put_in_the_current_version(true), Ok(None)));
    }

    #[test]
    fn a_retry_of_the_current_version_finishes_its_desktop_files() {
        in_private_data(|_| {
            let apps = data_home().join("applications");
            fs::create_dir_all(data_home()).unwrap();
            fs::write(&apps, b"in the way").unwrap();
            assert!(put_in_the_current_version(false).is_err());
            fs::remove_file(&apps).unwrap();
            assert_eq!(put_in_the_current_version(false), Ok(Some(root().join("current/google-chrome"))));
            assert!(entry_is_current(&std::env::current_exe().unwrap()));
        });
    }

    #[test]
    fn activation_leaves_the_legacy_symlink_temporary_name_alone() {
        in_private_data(|_| {
            let root = root();
            let staging = root.join(".stage");
            fs::create_dir_all(&staging).unwrap();
            fs::write(staging.join("google-chrome"), b"#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(staging.join("google-chrome"), fs::Permissions::from_mode(0o755)).unwrap();
            let old_temporary = root.join(".current.new");
            fs::write(&old_temporary, b"keep these bytes").unwrap();
            assert_eq!(finish_install(&root, "148.0", &staging).unwrap(), root.join("148.0/google-chrome"));
            assert_eq!(fs::read_link(root.join("current")).unwrap(), Path::new("148.0"));
            assert_eq!(fs::read(&old_temporary).unwrap(), b"keep these bytes");
        });
    }

    #[test]
    fn an_update_keeps_the_version_named_by_an_absolute_current_link() {
        in_private_data(|_| {
            let root = root();
            let previous = root.join("147.0");
            let staging = root.join(".stage");
            fs::create_dir_all(&previous).unwrap();
            fs::create_dir(root.join("146.0")).unwrap();
            fs::create_dir(&staging).unwrap();
            script(&previous.join("google-chrome"), 0o755);
            script(&staging.join("google-chrome"), 0o755);
            symlink(&previous, root.join("current")).unwrap();
            finish_install(&root, "148.0", &staging).unwrap();
            assert!(previous.join("google-chrome").is_file(), "the running version was pruned");
            assert!(!root.join("146.0").exists());
        });
    }

    #[test]
    fn repair_and_upgrade_leave_a_custom_launcher_alone() {
        in_private_data(|_| {
            put_in_the_current_version(false).unwrap();
            let entry = data_home().join("applications").join(olo_xdg::open::CHROME_ENTRY);
            let wanted = fs::read_to_string(&entry).unwrap();
            for previous in [entry_text("/home/a b/bin/olo-chrome"), entry_text("/opt/tabula-chrome").replace("# Olo lists", "# Tabula lists"), desktop_entry(Path::new("/old app/olo-chrome"))] {
                fs::write(&entry, previous).unwrap();
                put_in_the_current_version(false).unwrap();
                assert_eq!(fs::read_to_string(&entry).unwrap(), wanted);
            }
            let custom = fs::read_to_string(&entry).unwrap().replace(" %U", " --profile-directory=Work %U");
            fs::write(&entry, &custom).unwrap();
            put_in_the_current_version(false).unwrap();
            assert_eq!(fs::read_to_string(&entry).unwrap(), custom);
            let staging = root().join(".stage");
            fs::create_dir(&staging).unwrap();
            script(&staging.join("google-chrome"), 0o755);
            finish_install(&root(), "149.0", &staging).unwrap();
            assert_eq!(fs::read_to_string(entry).unwrap(), custom);
        });
    }

    #[test]
    fn the_desktop_entry_keeps_the_executable_path_in_one_word() {
        let dir = crate::test_dir::new("chrome-exec-");
        let exe = Path::new("/opt/Olo Tools 100%/olo-chrome");
        let file = dir.path().join(olo_xdg::open::CHROME_ENTRY);
        fs::write(&file, desktop_entry(exe)).unwrap();
        let entry = olo_xdg::desktop_entry::parse_file(&file).unwrap();
        let url = "https://example.invalid/notes";
        let words = olo_xdg::open::command_line(&entry, &olo_xdg::open::Target::Url(url.into())).unwrap();
        assert_eq!(words, [exe.as_os_str(), url.as_ref()]);
        assert_eq!(entry.actions.len(), 2);
        for (action, flag) in entry.actions.iter().zip(["--new-window", "--incognito"]) {
            let cmd = olo_xdg::desktop_entry::DesktopEntry { exec: action.exec.clone(), ..entry.clone() };
            assert_eq!(olo_xdg::open::launch_line(&cmd).unwrap(), [exe.as_os_str(), flag.as_ref()]);
        }
    }

    #[test]
    fn the_desktop_entry_escapes_the_value_and_the_quoted_word() {
        assert_eq!(exec_word(Path::new("/opt/olo-1.2_x+y/bin/olo-chrome")), "/opt/olo-1.2_x+y/bin/olo-chrome");
        assert_eq!(exec_word(Path::new("/opt/100%/olo-chrome")), "/opt/100%%/olo-chrome");
        assert_eq!(exec_word(Path::new("/opt/Olo Tools/olo-chrome")), r#""/opt/Olo Tools/olo-chrome""#);
        let path = Path::new("/opt/a\\b\"$\n\t\r/olo-chrome");
        assert_eq!(exec_word(path), r#""/opt/a\\\\b\\"\\$\n\t\r/olo-chrome""#);
    }

    /// A newc archive entry.
    fn entry(out: &mut Vec<u8>, name: &str, mode: u32, data: &[u8]) {
        let fields = [1, mode, 0, 0, 1, 0, data.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0];
        out.extend_from_slice(b"070701");
        for f in fields {
            out.extend_from_slice(format!("{f:08X}").as_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out.extend_from_slice(data);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }

    #[test]
    fn an_overlong_cpio_name_is_refused_at_the_header() {
        let scratch = crate::test_dir::new("chrome-cpio-name-");
        let mut bytes = Vec::new();
        entry(&mut bytes, &"n".repeat(4096), 0o100644, b"");
        entry(&mut bytes, "TRAILER!!!", 0, b"");
        let mut input = io::Cursor::new(bytes);
        let result = unpack_cpio(&mut input, scratch.path(), &AtomicBool::new(false), &[]);
        assert!(result.is_err(), "{result:?}");
        assert_eq!(input.position(), 110);
    }

    #[test]
    fn an_overlong_cpio_symlink_is_refused_before_its_payload() {
        let scratch = crate::test_dir::new("chrome-cpio-link-");
        let name = "./opt/google/chrome/link";
        let target = vec![b'a'; 4097];
        let mut bytes = Vec::new();
        entry(&mut bytes, name, 0o120777, &target);
        let mut input = io::Cursor::new(bytes);
        assert!(unpack_cpio(&mut input, scratch.path(), &AtomicBool::new(false), &[]).is_err());
        assert_eq!(input.position(), (110 + name.len() + 1).next_multiple_of(4) as u64);

        let file = PackageFile { name: name.into(), mode: 0o120777, size: target.len() as u64, inode: 1, links: 1 };
        let mut bytes = b"07070X00000000\0\0".to_vec();
        bytes.extend(target);
        let mut input = io::Cursor::new(bytes);
        assert!(unpack_cpio(&mut input, scratch.path(), &AtomicBool::new(false), &[file]).is_err());
        assert_eq!(input.position(), 16);
    }

    /// An rpm whose header lists `names` files in the folder `dir`, with an
    /// empty archive.
    fn package_listing(dir: &str, names: usize) -> Vec<u8> {
        let (mut index, mut data) = (Vec::new(), Vec::<u8>::new());
        let mut add = |tag: u32, kind: u32, count: usize, bytes: &[u8]| {
            for word in [tag, kind, data.len() as u32, count as u32] {
                index.extend(word.to_be_bytes());
            }
            data.extend(bytes);
        };
        add(1118, 8, 1, format!("{dir}\0").as_bytes());
        add(1117, 8, names, "f\0".repeat(names).as_bytes());
        add(1116, 4, names, &vec![0; names * 4]);
        let mut rpm = vec![0u8; 96];
        rpm[..4].copy_from_slice(&[0xed, 0xab, 0xee, 0xdb]);
        rpm.extend([0x8e, 0xad, 0xe8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        rpm.extend([0x8e, 0xad, 0xe8, 1, 0, 0, 0, 0]);
        rpm.extend(3u32.to_be_bytes());
        rpm.extend((data.len() as u32).to_be_bytes());
        rpm.extend(index);
        rpm.extend(data);
        let mut archive = Vec::new();
        entry(&mut archive, "TRAILER!!!", 0, b"");
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&archive).unwrap();
        rpm.extend(gzip.finish().unwrap());
        rpm
    }

    #[test]
    fn a_header_whose_file_names_are_too_long_is_refused() {
        let scratch = crate::test_dir::new("chrome-rpm-names-");
        let unpack = |dir: String, names| unpack_rpm(package_listing(&dir, names).as_slice(), &scratch.path().join("payload"), &AtomicBool::new(false));
        assert_eq!(unpack("/opt/google/chrome/".into(), 3), Ok(true));
        // One name past the limit, and many names that add up past it.
        let cases = [(4998, 1), (3998, 5000)];
        let accepted: Vec<_> = cases.into_iter().filter(|(folder, names)| unpack(format!("/{}/", "d".repeat(*folder)), *names).is_ok()).collect();
        assert!(accepted.is_empty(), "accepted (folder bytes, names): {accepted:?}");
    }

    #[test]
    fn an_rpm_cannot_expand_a_small_header_into_an_oversized_file_array() {
        let scratch = crate::test_dir::new("chrome-rpm-count-");
        let mut rpm = package_listing("/opt/google/chrome/", 1);
        // BASENAMES is the second index entry after the lead and headers.
        let count = 96 + 16 + 16 + 16 + 12;
        rpm[count..count + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(unpack_rpm(rpm.as_slice(), scratch.path(), &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn cpio_writes_never_follow_package_links() {
        for name in ["redirect", "redirect/file", "redirect/directory", "redirect/alias", "redirect/hard"] {
            let scratch = crate::test_dir::new("chrome-cpio-link-");
            let dest = scratch.path().join("payload");
            let outside = scratch.path().join("other");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("file"), b"keep").unwrap();
            let mut archive = Vec::new();
            let leaf = name == "redirect";
            entry(&mut archive, &format!("{PREFIX}redirect"), 0o120777, if leaf { b"../other/file" } else { b"../other" });
            let target = format!("{PREFIX}{name}");
            match name {
                "redirect/directory" => entry(&mut archive, &target, 0o040755, b""),
                "redirect/alias" => entry(&mut archive, &target, 0o120777, b"file"),
                "redirect/hard" => {
                    let at = archive.len();
                    entry(&mut archive, &target, 0o100644, b"");
                    archive[at + 38..at + 46].copy_from_slice(b"00000002");
                    entry(&mut archive, &format!("{PREFIX}actual"), 0o100644, b"replace");
                }
                _ => entry(&mut archive, &target, 0o100644, b"replace"),
            }
            entry(&mut archive, "TRAILER!!!", 0, b"");
            let result = unpack_cpio(archive.as_slice(), &dest, &AtomicBool::new(false), &[]);
            assert_eq!(fs::read(outside.join("file")).unwrap(), b"keep", "{name}");
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 1, "{name}");
            assert!(result.is_err(), "{name} was accepted");
        }
    }

    #[test]
    fn unpacks_only_chrome() {
        let mut a = Vec::new();
        entry(&mut a, "./opt/google/chrome", 0o040755, b"");
        entry(&mut a, "./opt/google/chrome/google-chrome", 0o104755, b"#!/bin/sh\n");
        entry(&mut a, "./opt/google/chrome/lib/x.so", 0o100644, b"elf");
        entry(&mut a, "./opt/google/chrome/link", 0o120777, b"lib/x.so");
        entry(&mut a, "./usr/bin/google-chrome", 0o100755, b"no");
        entry(&mut a, "./opt/google/chrome/../../etc/evil", 0o100644, b"no");
        entry(&mut a, "TRAILER!!!", 0, b"");
        let scratch = crate::test_dir::new("chrome-payload-");
        let dest = scratch.path().join("unpacked");
        assert!(unpack_cpio(a.as_slice(), &dest, &AtomicBool::new(false), &[]).unwrap());
        assert_eq!(fs::read(dest.join("google-chrome")).unwrap(), b"#!/bin/sh\n");
        // The setuid bit isn't kept.
        assert_eq!(fs::metadata(dest.join("google-chrome")).unwrap().permissions().mode() & 0o7777, 0o755);
        assert_eq!(fs::read(dest.join("link")).unwrap(), b"elf");
        assert!(!dest.join("usr").exists() && !dest.parent().unwrap().join("etc/evil").exists());
    }

    /// rpm 6's stripped payload: each entry a number, the file's place in
    /// the header's list, which says its name, mode and size (and that
    /// two names are one file, whose data comes with the last); a
    /// link's target is its data, as in newc.
    #[test]
    fn unpacks_a_stripped_archive_by_the_header() {
        let file = |name: &str, mode: u32, size: u64, _link: &str, inode: u64, links: u64| PackageFile { name: name.into(), mode, size, inode, links };
        let files = [
            file("./opt/google/chrome", 0o040755, 0, "", 1, 2),
            file("./opt/google/chrome/google-chrome", 0o104755, 10, "", 2, 1),
            file("./opt/google/chrome/lib/x.so", 0o100644, 3, "", 3, 1),
            file("./opt/google/chrome/link", 0o120777, 8, "lib/x.so", 4, 1),
            file("./usr/bin/google-chrome", 0o100755, 2, "", 5, 1),
            file("./opt/google/chrome/one", 0o100644, 4, "", 6, 2),
            file("./opt/google/chrome/two", 0o100644, 4, "", 6, 2),
            file("./opt/google/chrome/../../etc/evil", 0o100644, 2, "", 7, 1),
        ];
        let mut a = Vec::new();
        let mut put = |i: usize, data: &[u8]| {
            a.extend_from_slice(format!("07070X{i:08x}").as_bytes());
            while a.len() % 4 != 0 {
                a.push(0);
            }
            a.extend_from_slice(data);
            while a.len() % 4 != 0 {
                a.push(0);
            }
        };
        put(0, b"");
        put(1, b"#!/bin/sh\n");
        put(2, b"elf");
        put(3, b"lib/x.so");
        put(4, b"no");
        put(5, b"");
        put(6, b"same");
        put(7, b"no");
        entry(&mut a, "TRAILER!!!", 0, b"");
        let scratch = crate::test_dir::new("cpio-");
        let dest = scratch.path().join("unpacked");
        assert!(unpack_cpio(a.as_slice(), &dest, &AtomicBool::new(false), &files).unwrap());
        assert_eq!(fs::read(dest.join("google-chrome")).unwrap(), b"#!/bin/sh\n");
        assert_eq!(fs::metadata(dest.join("google-chrome")).unwrap().permissions().mode() & 0o7777, 0o755);
        assert_eq!(fs::read_link(dest.join("link")).unwrap(), Path::new("lib/x.so"));
        assert_eq!(fs::read(dest.join("link")).unwrap(), b"elf");
        assert_eq!((fs::read(dest.join("one")).unwrap(), fs::read(dest.join("two")).unwrap()), (b"same".to_vec(), b"same".to_vec()));
        assert!(!dest.join("usr").exists() && !dest.parent().unwrap().join("etc/evil").exists());
        // A number the header hasn't: said, not guessed at.
        let mut odd = Vec::new();
        odd.extend_from_slice(b"07070X00000063\0\0");
        assert!(unpack_cpio(odd.as_slice(), &dest, &AtomicBool::new(false), &files).unwrap_err().contains("header doesn't have"));
    }

    /// A package as Google ships it (`OLO_CHROME_RPM`, a file fetched by
    /// hand; unpacked under `OLO_CHROME_UNPACK_TO`): Chrome's own files
    /// come out, its program whole. `cargo test --release -p olo-chrome
    /// unpacks_a_real_package -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn unpacks_a_real_package() {
        let (Some(rpm), Some(dest)) = (std::env::var_os("OLO_CHROME_RPM"), std::env::var_os("OLO_CHROME_UNPACK_TO")) else { return };
        let dest = PathBuf::from(dest);
        let _ = fs::remove_dir_all(&dest);
        let t = std::time::Instant::now();
        assert!(unpack_rpm(io::BufReader::new(fs::File::open(rpm).unwrap()), &dest, &AtomicBool::new(false)).unwrap());
        let chrome = fs::metadata(dest.join("chrome")).unwrap();
        let count = walk(&dest);
        println!("unpacked {count} files in {:.1} s; chrome is {} MB, mode {:o}", t.elapsed().as_secs_f32(), chrome.len() >> 20, chrome.permissions().mode() & 0o7777);
        assert!(chrome.len() > 100 << 20 && chrome.permissions().mode() & 0o111 != 0);
        assert!(dest.join("google-chrome").exists() && dest.join("product_logo_48.png").exists() && count > 100);
        fn walk(dir: &Path) -> usize {
            fs::read_dir(dir).map(|d| d.flatten().map(|e| if e.path().is_dir() && !e.path().is_symlink() { walk(&e.path()) } else { 1 }).sum()).unwrap_or(0)
        }
    }

    /// A header's arrays as rpm writes them: the files named from their
    /// folders, sizes of 64 bits before those of 32.
    #[test]
    fn a_headers_files() {
        let mut h = Header::default();
        let mut add = |tag: u32, kind: u32, count: usize, bytes: &[u8]| {
            h.index.push((tag, kind, h.data.len(), count));
            h.data.extend_from_slice(bytes);
        };
        add(1117, 8, 2, b"chrome\0icon.png\0");
        add(1118, 8, 2, b"/opt/google/chrome/\0/usr/share/icons/\0");
        add(1116, 4, 2, &[0, 0, 0, 0, 0, 0, 0, 1]);
        add(1030, 3, 2, &[0x81, 0xed, 0x81, 0xa4]);
        add(5008, 5, 2, &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
        add(1028, 4, 2, &[0, 0, 0, 7, 0, 0, 0, 7]);
        add(1096, 4, 2, &[0, 0, 0, 5, 0, 0, 0, 6]);
        let files = h.files().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!((files[0].name.as_str(), files[0].mode, files[0].size, files[0].links), ("./opt/google/chrome/chrome", 0o100755, 1 << 32, 1));
        assert_eq!((files[1].name.as_str(), files[1].mode, files[1].size), ("./usr/share/icons/icon.png", 0o100644, 9));
    }
}
