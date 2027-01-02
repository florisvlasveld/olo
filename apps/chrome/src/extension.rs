//! Olo Passwords in Chrome. The extension (`apps/chrome/extension`) is
//! packed here into a CRX3 signed with a key of this user's own, and
//! listed in the Chrome install's `extensions` folder, from which Chrome
//! installs it at its next start (and updates it when its version grows;
//! on Linux, without asking). Beside it goes the native messaging host's
//! manifest, which lets the extension start `olo-chrome` as its host
//! (`host.rs`). Nothing needs root; everything is redone at each start, so
//! a newly installed Chrome version and a moved `olo-chrome` are
//! picked up.
//!
//! The Chrome installed on the computer (Google's package) has its
//! install folder in root's hands: there the extension is packed in the
//! home folder all the same, and Olo Doctor copies it and lists it for
//! every Chrome on the computer, as root (`olo_system::chrome`). One Olo
//! Passwords to a Chrome: Olo's own copy lists its own only where none
//! other is listed so.

use std::{io::Write, path::Path};

use olo_theme::{Palette, Rgba};
use p256::{
    ecdsa::{Signature, SigningKey, signature::Signer},
    pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey},
};
use serde_json::json;
use sha2::{Digest, Sha256};

/// The native messaging host's name.
pub const HOST: &str = "com.olodesktop.passwords";
/// What the host was called before the rename (Tabula), which the
/// extension Chrome has asks for until it updates to this version's.
const OLD_HOST: &str = "org.tabula.passwords";

const FILES: &[(&str, &[u8])] = &[
    ("manifest.json", include_bytes!("../extension/manifest.json")),
    ("background.js", include_bytes!("../extension/background.js")),
    ("content.js", include_bytes!("../extension/content.js")),
    ("passkeys.js", include_bytes!("../extension/passkeys.js")),
    ("relay.js", include_bytes!("../extension/relay.js")),
    ("tree.js", include_bytes!("../extension/tree.js")),
    ("slack.js", include_bytes!("../extension/slack.js")),
    ("slack-page.js", include_bytes!("../extension/slack-page.js")),
    ("popup.html", include_bytes!("../extension/popup.html")),
    ("popup.css", include_bytes!("../extension/popup.css")),
    ("popup.js", include_bytes!("../extension/popup.js")),
    ("icon-16.png", include_bytes!("../extension/icon-16.png")),
    ("icon-32.png", include_bytes!("../extension/icon-32.png")),
    ("icon-48.png", include_bytes!("../extension/icon-48.png")),
    ("icon-128.png", include_bytes!("../extension/icon-128.png")),
];

/// The extension's version, from its manifest (raise it there whenever
/// the extension changes, or Chrome keeps the old one).
pub fn version() -> String {
    let manifest: serde_json::Value = serde_json::from_slice(FILES[0].1).expect("the extension's manifest is JSON");
    manifest["version"].as_str().expect("the manifest has a version").to_owned()
}

/// Chrome's id for a key: the first 16 bytes of the SHA-256 of its
/// SubjectPublicKeyInfo, in hex written with the letters a–p.
pub fn id_of(spki: &[u8]) -> String {
    Sha256::digest(spki)[..16].iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect()
}

/// This user's signing key (made once, kept beside Chrome, readable only
/// by them).
fn key(root: &Path) -> std::io::Result<SigningKey> {
    let file = root.join("extension-key.der");
    if let Ok(der) = std::fs::read(&file)
        && let Ok(key) = SigningKey::from_pkcs8_der(&der)
    {
        return Ok(key);
    }
    let key = loop {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        if let Ok(key) = SigningKey::from_slice(&bytes) {
            break key;
        }
    };
    let der = key.to_pkcs8_der().map_err(std::io::Error::other)?;
    std::fs::create_dir_all(root)?;
    let tmp = root.join("extension-key.der.tmp");
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(der.as_bytes())?;
    }
    std::fs::rename(&tmp, &file)?;
    Ok(key)
}

/// CSS custom properties for the popup from the look in use, light and
/// dark: packed into the extension as `palette.css`, and asked of the
/// host (`host.rs`) each time the popup opens, so a look chosen since
/// shows at once.
pub fn palette_css() -> String {
    let a = olo_kit_base::settings::current().map(|s| s.appearance).unwrap_or_default();
    let [light, dark] = [olo_theme::ThemeMode::Light, olo_theme::ThemeMode::Dark].map(|m| a.palette_of(&a.look, m));
    css_of(&light, &dark)
}

fn css_of(light: &Palette, dark: &Palette) -> String {
    fn vars(p: &Palette) -> String {
        let hex = |c: Rgba| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
        format!(
            "--panel: {}; --text: {}; --doc: {}; --border: {}; --shine: {}; --shadow: {}; --select: {}; --dim: {}; --fail: {};",
            hex(p.panel_background),
            hex(p.panel_text),
            hex(p.document_background),
            hex(p.control_border),
            hex(p.shine),
            hex(p.shadow),
            hex(p.list_selected_background),
            hex(olo_theme::mix(p.panel_text, p.panel_background, 0.45)),
            hex(p.failure),
        )
    }
    format!(":root {{ {} }}\n@media (prefers-color-scheme: dark) {{ :root {{ {} }} }}\n", vars(light), vars(dark))
}

/// The extension's files as a zip (stored, dated 1980, so the same files
/// make the same bytes).
fn zip() -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).last_modified_time(zip::DateTime::default());
    let palette = palette_css();
    let files = FILES.iter().map(|(n, b)| (*n, *b)).chain(std::iter::once(("palette.css", palette.as_bytes())));
    for (name, bytes) in files {
        w.start_file(name, opts).expect("zip entry");
        w.write_all(bytes).expect("zip write");
    }
    w.finish().expect("zip").into_inner()
}

fn varint(mut n: u64, out: &mut Vec<u8>) {
    while n >= 0x80 {
        out.push((n as u8) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// A protobuf length-delimited field.
fn field(number: u64, bytes: &[u8], out: &mut Vec<u8>) {
    varint(number << 3 | 2, out);
    varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// A CRX3: "Cr24", version 3, the header (a `CrxFileHeader` protobuf with
/// one `sha256_with_ecdsa` proof and the signed `crx_id`), then the zip.
/// The signature covers "CRX3 SignedData\0", the signed data's length
/// (little-endian u32), the signed data and the zip.
pub fn crx(key: &SigningKey, archive: &[u8]) -> Vec<u8> {
    let spki = key.verifying_key().to_public_key_der().expect("public key DER");
    let id = Sha256::digest(spki.as_bytes());
    let mut signed = Vec::new();
    field(1, &id[..16], &mut signed);
    let mut message = b"CRX3 SignedData\0".to_vec();
    message.extend_from_slice(&(signed.len() as u32).to_le_bytes());
    message.extend_from_slice(&signed);
    message.extend_from_slice(archive);
    let signature: Signature = key.sign(&message);
    let mut proof = Vec::new();
    field(1, spki.as_bytes(), &mut proof);
    field(2, signature.to_der().as_bytes(), &mut proof);
    let mut header = Vec::new();
    field(3, &proof, &mut header);
    field(10000, &signed, &mut header);
    let mut out = b"Cr24".to_vec();
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(archive);
    out
}

/// Write `bytes` to `path` unless it already holds them.
fn put(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|b| b == bytes) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("olo-tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// The packed extensions Olo has made, before and after the rename.
const CRX_NAMES: &[&str] = &["olo-passwords.crx", "tabula-passwords.crx"];

/// Offer the extension to the Chrome in `chrome_dir` (a version folder of
/// an install) and register `exe` as its host for the profiles in
/// `user_data`. `root` is where this home keeps Chrome: the extension's
/// key, the packed extension and the listing in `chrome_dir` belong to
/// the install's own (its folder's parent), one copy for every profile
/// and user data folder that Chrome runs. A Chrome from another home's
/// install (the person's, run by a test's or an agent screen's
/// olo-chrome with homes of their own) is left as it is: listing a copy
/// signed with this home's key there put a second Olo Passwords in every
/// profile of the person's. Its host is registered for the install's own
/// extension, and for the one `listed` for every Chrome on the computer
/// (`olo_system::chrome::listed`). Where that is another (another
/// account's, listed by Olo Doctor), this Chrome has it, so the install's
/// own isn't listed beside it. The extension's id.
pub fn set_up(root: &Path, chrome_dir: &Path, user_data: &Path, exe: &Path, listed: Option<&str>) -> std::io::Result<String> {
    let same = |a: &Path, b: &Path| a.canonicalize().ok().is_some_and(|a| b.canonicalize().ok().is_some_and(|b| a == b));
    let install = chrome_dir.parent().unwrap_or(root);
    let own = same(install, root);
    let key = if own {
        key(root)?
    } else {
        let der = std::fs::read(install.join("extension-key.der")).map_err(|e| std::io::Error::other(format!("the Chrome in {} isn't set up for Passwords yet ({e})", install.display())))?;
        SigningKey::from_pkcs8_der(&der).map_err(|e| std::io::Error::other(e.to_string()))?
    };
    let spki = key.verifying_key().to_public_key_der().map_err(std::io::Error::other)?;
    let id = id_of(spki.as_bytes());
    if own {
        let version = version();
        let crx_path = root.join("olo-passwords.crx");
        put(&crx_path, &crx(&key, &zip()))?;
        let listing = chrome_dir.join("extensions").join(format!("{id}.json"));
        if listed.is_some_and(|l| l != id) {
            match std::fs::remove_file(&listing) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        } else {
            let external = json!({ "external_crx": crx_path, "external_version": version });
            put(&listing, &serde_json::to_vec_pretty(&external)?)?;
        }
        sweep(root, &id);
    }
    register(user_data, exe, &id, listed)?;
    Ok(id)
}

/// Olo Passwords for the Chrome installed on the computer, whose install
/// folder is root's: packed and signed with this home's key in `root`
/// (where Olo's own copy's is), and said so for Olo Doctor to copy and
/// list as root (`olo_system::chrome::FOR_INSTALLED`); `exe` registered
/// as its host for the profiles in `user_data`, for this home's
/// extension and the one `listed` for every Chrome on the computer. This
/// home's extension's id.
pub fn set_up_installed(root: &Path, user_data: &Path, exe: &Path, listed: Option<&str>) -> std::io::Result<String> {
    let key = key(root)?;
    let spki = key.verifying_key().to_public_key_der().map_err(std::io::Error::other)?;
    let id = id_of(spki.as_bytes());
    // (The extension first: what's said of it is then there.)
    put(&root.join("olo-passwords.crx"), &crx(&key, &zip()))?;
    let packed = olo_system::chrome::Packed { id: id.clone(), version: version() };
    put(&root.join(olo_system::chrome::FOR_INSTALLED), &serde_json::to_vec_pretty(&packed)?)?;
    register(user_data, exe, &id, listed)?;
    Ok(id)
}

/// `exe` registered as Olo Passwords' host for the profiles in
/// `user_data`, under its name and its name from before the rename: for
/// the extension `id`, and the one `listed` for every Chrome on the
/// computer where that's another.
fn register(user_data: &Path, exe: &Path, id: &str, listed: Option<&str>) -> std::io::Result<()> {
    let origins: Vec<String> = std::iter::once(id).chain(listed.filter(|l| *l != id)).map(|i| format!("chrome-extension://{i}/")).collect();
    let manifest = json!({
        "name": HOST,
        "description": "Olo Passwords",
        "path": exe,
        "type": "stdio",
        "allowed_origins": origins,
    });
    put(&user_data.join("NativeMessagingHosts").join(format!("{HOST}.json")), &serde_json::to_vec_pretty(&manifest)?)?;
    let mut old = manifest;
    old["name"] = OLD_HOST.into();
    put(&user_data.join("NativeMessagingHosts").join(format!("{OLD_HOST}.json")), &serde_json::to_vec_pretty(&old)?)
}

/// Every listing of another copy of Olo Passwords in the install's
/// version folders (one signed with another key: a test's, a screen's,
/// from before this was mended) taken out: Chrome uninstalls a listed
/// extension that's no longer listed as it next starts.
fn sweep(root: &Path, id: &str) {
    let Ok(versions) = std::fs::read_dir(root) else { return };
    for v in versions.flatten() {
        if v.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        let Ok(listed) = std::fs::read_dir(v.path().join("extensions")) else { continue };
        for f in listed.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name == format!("{id}.json") || !name.ends_with(".json") {
                continue;
            }
            let ours = std::fs::read(f.path())
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .and_then(|j| j["external_crx"].as_str().map(|c| CRX_NAMES.iter().any(|n| c.ends_with(&format!("/{n}")))))
                .unwrap_or(false);
            if ours {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_crx() {
        assert_eq!(id_of(b"").len(), 32);
        assert!(id_of(b"x").chars().all(|c| ('a'..='p').contains(&c)));
        let key = SigningKey::from_slice(&[7u8; 32]).unwrap();
        let archive = zip();
        let a = crx(&key, &archive);
        assert_eq!(&a[..4], b"Cr24");
        assert_eq!(u32::from_le_bytes(a[4..8].try_into().unwrap()), 3);
        let header_len = u32::from_le_bytes(a[8..12].try_into().unwrap()) as usize;
        assert_eq!(&a[12 + header_len..], &archive[..]);
        // The same files and key make the same bytes (RFC 6979 signing).
        assert_eq!(a, crx(&key, &zip()));
        // The signature checks out against the header's key.
        let spki = key.verifying_key().to_public_key_der().unwrap();
        let mut signed = Vec::new();
        field(1, &Sha256::digest(spki.as_bytes())[..16], &mut signed);
        let mut message = b"CRX3 SignedData\0".to_vec();
        message.extend_from_slice(&(signed.len() as u32).to_le_bytes());
        message.extend_from_slice(&signed);
        message.extend_from_slice(&archive);
        let sig: Signature = key.sign(&message);
        use p256::ecdsa::signature::Verifier;
        assert!(key.verifying_key().verify(&message, &sig).is_ok());
        let header = &a[12..12 + header_len];
        assert!(header.windows(sig.to_der().as_bytes().len()).any(|w| w == sig.to_der().as_bytes()));
        // (The manifest's own, three numbers: not a number written here
        // too, which failed at every change of the extension.)
        let manifest: serde_json::Value = serde_json::from_str(include_str!("../extension/manifest.json")).unwrap();
        assert_eq!(Some(version().as_str()), manifest["version"].as_str());
        assert!(version().split('.').count() == 3 && version().split('.').all(|n| n.parse::<u32>().is_ok()), "{}", version());
    }

    #[test]
    fn set_up_writes_everything_once() {
        let scratch = crate::test_dir::new("ext-");
        let dir = scratch.path();
        let (root, data) = (dir.join("root"), dir.join("data"));
        let chrome = root.join("157.0.8103.38");
        std::fs::create_dir_all(&chrome).unwrap();
        let id = set_up(&root, &chrome, &data, Path::new("/usr/bin/olo-chrome"), None).unwrap();
        assert_eq!(id, set_up(&root, &chrome, &data, Path::new("/usr/bin/olo-chrome"), None).unwrap(), "the same key");
        let ext: serde_json::Value = serde_json::from_slice(&std::fs::read(chrome.join(format!("extensions/{id}.json"))).unwrap()).unwrap();
        assert_eq!(ext["external_version"], version());
        let host: serde_json::Value = serde_json::from_slice(&std::fs::read(data.join("NativeMessagingHosts/com.olodesktop.passwords.json")).unwrap()).unwrap();
        assert_eq!(host["allowed_origins"][0], format!("chrome-extension://{id}/"));
        // The extension from before the rename finds its host too.
        let old: serde_json::Value = serde_json::from_slice(&std::fs::read(data.join("NativeMessagingHosts/org.tabula.passwords.json")).unwrap()).unwrap();
        assert_eq!((old["name"].as_str(), &old["path"]), (Some("org.tabula.passwords"), &host["path"]));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(root.join("extension-key.der")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// One Olo Passwords for every profile of an install: another home's
    /// olo-chrome running this Chrome lists nothing of its own in it and
    /// registers its host for the install's extension; the install's own
    /// takes out other copies' listings, in every version folder.
    #[test]
    fn one_copy_for_every_profile() {
        let scratch = crate::test_dir::new("one-");
        let dir = scratch.path();
        let (root, old, new) = (dir.join("root"), dir.join("root/156.0.8078.79"), dir.join("root/157.0.8103.38"));
        std::fs::create_dir_all(old.join("extensions")).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::os::unix::fs::symlink("157.0.8103.38", root.join("current")).unwrap();
        // A test's copy, listed before this was mended; and someone else's
        // extension, which stays.
        std::fs::write(old.join("extensions/nmdffaeonmnhpmjbnokegkoaogipjcip.json"), br#"{"external_crx":"/var/tmp/x/data/olo/chrome/olo-passwords.crx","external_version":"1.7.0"}"#).unwrap();
        std::fs::write(old.join("extensions/aaaabbbbccccddddeeeeffffgggghhhh.json"), br#"{"external_crx":"/opt/other.crx","external_version":"2"}"#).unwrap();
        let id = set_up(&root, &root.join("current"), &dir.join("data"), Path::new("/usr/bin/olo-chrome"), None).unwrap();
        assert!(!old.join("extensions/nmdffaeonmnhpmjbnokegkoaogipjcip.json").exists());
        assert!(old.join("extensions/aaaabbbbccccddddeeeeffffgggghhhh.json").exists());
        assert!(new.join(format!("extensions/{id}.json")).exists());
        let listed = || std::fs::read_dir(new.join("extensions")).unwrap().count();
        assert_eq!(listed(), 1);

        // A sandbox's olo-chrome (a home of its own) running this Chrome.
        let sandbox = dir.join("sandbox/olo/chrome");
        let theirs = set_up(&sandbox, &new, &dir.join("sandbox-data"), Path::new("/usr/bin/olo-chrome"), None).unwrap();
        assert_eq!(theirs, id, "the install's extension");
        assert_eq!(listed(), 1, "nothing of its own listed");
        assert!(!sandbox.join("extension-key.der").exists() && !sandbox.join("olo-passwords.crx").exists());
        let host: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("sandbox-data/NativeMessagingHosts/com.olodesktop.passwords.json")).unwrap()).unwrap();
        assert_eq!(host["allowed_origins"][0], format!("chrome-extension://{id}/"));
        // An install no one has set up: nothing to register yet.
        let bare = dir.join("bare/158.0");
        std::fs::create_dir_all(&bare).unwrap();
        assert!(set_up(&sandbox, &bare, &dir.join("sandbox-data"), Path::new("/usr/bin/olo-chrome"), None).is_err());
    }

    /// The Chrome installed on the computer: the extension packed in the
    /// home folder and said so for Olo Doctor, and its host registered for
    /// it and for the one listed for every Chrome on the computer. Olo's
    /// own copy lists its own only where no other is listed so: two Olo
    /// Passwords in one Chrome otherwise.
    #[test]
    fn the_installed_chrome_and_the_one_listed_for_the_computer() {
        let scratch = crate::test_dir::new("installed-");
        let dir = scratch.path();
        let (root, data, exe) = (dir.join("root"), dir.join("data"), Path::new("/usr/bin/olo-chrome"));
        let host = || {
            let m: serde_json::Value = serde_json::from_slice(&std::fs::read(data.join("NativeMessagingHosts/com.olodesktop.passwords.json")).unwrap()).unwrap();
            m["allowed_origins"].as_array().unwrap().iter().map(|o| o.as_str().unwrap().to_owned()).collect::<Vec<_>>()
        };
        let origin = |id: &str| format!("chrome-extension://{id}/");
        let id = set_up_installed(&root, &data, exe, None).unwrap();
        let packed: olo_system::chrome::Packed = serde_json::from_slice(&std::fs::read(root.join(olo_system::chrome::FOR_INSTALLED)).unwrap()).unwrap();
        assert_eq!(packed, olo_system::chrome::Packed { id: id.clone(), version: version() });
        assert!(std::fs::read(root.join("olo-passwords.crx")).unwrap().starts_with(b"Cr24"));
        assert_eq!(host(), [origin(&id)]);
        // Another account's listed for the computer by Olo Doctor.
        let other = "aaaabbbbccccddddeeeeffffgggghhhh";
        assert_eq!(set_up_installed(&root, &data, exe, Some(other)).unwrap(), id);
        assert_eq!(host(), [origin(&id), origin(other)]);
        // Olo's own copy: its own listed beside this home's own...
        let chrome = root.join("157.0.8103.38");
        std::fs::create_dir_all(&chrome).unwrap();
        assert_eq!(set_up(&root, &chrome, &data, exe, Some(&id)).unwrap(), id);
        assert!(chrome.join(format!("extensions/{id}.json")).exists());
        assert_eq!(host(), [origin(&id)]);
        // ...and taken out where another is listed for the computer.
        set_up(&root, &chrome, &data, exe, Some(other)).unwrap();
        assert!(!chrome.join(format!("extensions/{id}.json")).exists());
        assert_eq!(host(), [origin(&id), origin(other)]);
    }
}
