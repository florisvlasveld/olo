//! A receiver of a test's own, run by hand, for looking at what shows
//! around AirPlay and Chromecasts (Preferences ▸ AirPlay & Chromecast,
//! "Play On" in the apps' menus, Deskbar's tray, `olo-airplay`) without
//! a real one:
//! `jato dev run --release -p olo-airplay --example fake-receiver --
//! [SECONDS [NAME…]]`. It listens on the loopback only, shows nothing,
//! pairs with the code 1234 and "plays" each film for SECONDS (600 if
//! not said). Each NAME is a receiver ("Front Room" if none is given),
//! a Chromecast if it begins with `cast:` ("cast:Kitchen"), one with only
//! the AirPlay from before AirPlay 2 if with `older:`.
//!
//! It prints the line that points Olo's programs at it in place of the
//! network: `OLO_AIRPLAY_RECEIVERS=…`. With that, `OLO_AIRPLAY_DIR`
//! (where plays are said) and `XDG_STATE_HOME` (the pairings) set to
//! folders of the test's own for what is looked at, nothing of it
//! reaches the person's pairings or tray, and the network isn't asked.
//!
//! A screen shown on it (`olo-airplay show`) is kept, with
//! `OLO_AIRPLAY_KEEP=DIR`: once the sender stops, what came is written
//! there as it came, the pictures as an MP4 (NAME-N.mp4, each shown for
//! as long as its stamp says) and the sound as a WAV (NAME-N.wav), with a
//! line saying how many pictures, how far apart, and how much sound. (An
//! older receiver's is the stream it fetched, NAME-N.ts.)

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use olo_airplay::{cast, mirror::fake::Shown, older, pairing, play};

/// The parameter sets out of an `avcC` record.
fn sets(avcc: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let sps_len = u16::from_be_bytes([*avcc.get(6)?, *avcc.get(7)?]) as usize;
    let sps = avcc.get(8..8 + sps_len)?.to_vec();
    let at = 8 + sps_len + 1;
    let pps_len = u16::from_be_bytes([*avcc.get(at)?, *avcc.get(at + 1)?]) as usize;
    Some((sps, avcc.get(at + 2..at + 2 + pps_len)?.to_vec()))
}

/// Length-prefixed units as Annex B.
fn annex_b(units: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len() + 16);
    let mut at = 0;
    while at + 4 <= units.len() {
        let n = u32::from_be_bytes(units[at..at + 4].try_into().expect("four bytes")) as usize;
        let Some(unit) = units.get(at + 4..at + 4 + n) else { break };
        out.extend([0, 0, 0, 1]);
        out.extend(unit);
        at += 4 + n;
    }
    out
}

fn wav(samples: &[i16], rate: u32) -> Vec<u8> {
    let data = samples.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend(b"RIFF");
    out.extend((36 + data).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(rate.to_le_bytes());
    out.extend((rate * 4).to_le_bytes());
    out.extend(4u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data.to_le_bytes());
    for s in samples {
        out.extend(s.to_le_bytes());
    }
    out
}

/// What a finished showing sent, written into `dir`.
fn keep(dir: &std::path::Path, name: &str, n: usize, s: &Shown) -> Result<String, String> {
    let Some(((avcc, (w, h)), _)) = s.configurations.first().zip(s.pictures.first()) else { return Ok("nothing shown".into()) };
    let (sps, pps) = sets(avcc).ok_or("a configuration that isn't avcC")?;
    let path = dir.join(format!("{name}-{n}.mp4"));
    let mut mp4 = olo_video::Mp4::create(&path, *w as u32, *h as u32, 1000).map_err(|e| e.to_string())?;
    let ms = |stamp: u64| (stamp >> 32) as f64 * 1000.0 + (stamp & 0xffff_ffff) as f64 * 1000.0 / 4_294_967_296.0;
    let mut gaps = Vec::new();
    for (i, (key, stamp, _, units)) in s.pictures.iter().enumerate() {
        let next = s.pictures.get(i + 1).map_or(ms(*stamp) + 33.0, |p| ms(p.1));
        let shown = (next - ms(*stamp)).max(1.0);
        gaps.push(shown);
        let mut coded = Vec::new();
        if *key {
            for set in [&sps, &pps] {
                coded.extend([0, 0, 0, 1]);
                coded.extend(set);
            }
        }
        coded.extend(annex_b(units));
        mp4.add(&coded, *key, shown.round() as u32).map_err(|e| e.to_string())?;
    }
    mp4.finish().map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{name}-{n}.wav")), wav(&s.samples, 44_100)).map_err(|e| e.to_string())?;
    gaps.sort_by(f64::total_cmp);
    let keys = s.pictures.iter().filter(|p| p.0).count();
    // (A window that changed size is sent at its new one from there on.)
    let sizes: Vec<String> = s.configurations.iter().map(|(_, (w, h))| format!("{w}×{h}")).collect();
    Ok(format!(
        "{} pictures ({keys} key frames) of {}, {:.0} ms apart at the median, {} heartbeats, {:.1} s of sound, {} syncs; in {}",
        s.pictures.len(),
        sizes.join(", then "),
        gaps.get(gaps.len() / 2).copied().unwrap_or(0.0),
        s.heartbeats,
        s.samples.len() as f64 / 2.0 / 44_100.0,
        s.syncs.len(),
        path.display()
    ))
}

/// [`keep`], of what a Chromecast was shown: its pictures are whole as
/// they came, each on its stream's clock.
fn keep_cast(dir: &std::path::Path, name: &str, n: usize, s: &cast::fake::streams::Shown) -> Result<String, String> {
    use openh264::formats::YUVSource as _;
    let Some((_, _, first)) = s.pictures.first() else { return Ok("nothing shown".into()) };
    let mut decoder = openh264::decoder::Decoder::new().map_err(|e| e.to_string())?;
    let (w, h) = decoder.decode(first).map_err(|e| e.to_string())?.ok_or("its first picture isn't one")?.dimensions();
    let (w, h) = (w as u32, h as u32);
    let path = dir.join(format!("{name}-{n}.mp4"));
    let mut mp4 = olo_video::Mp4::create(&path, w, h, 90_000).map_err(|e| e.to_string())?;
    let mut gaps = Vec::new();
    for (i, (key, time, coded)) in s.pictures.iter().enumerate() {
        let shown = s.pictures.get(i + 1).map_or(3000, |p| p.1.wrapping_sub(*time)).max(1);
        gaps.push(shown / 90);
        mp4.add(coded, *key, shown).map_err(|e| e.to_string())?;
    }
    mp4.finish().map_err(|e| e.to_string())?;
    let mut decoder = opus_decoder::OpusDecoder::new(48_000, 2).map_err(|e| format!("{e:?}"))?;
    let (mut samples, mut out) = (Vec::new(), vec![0f32; 5760 * 2]);
    for (_, packet) in &s.sounds {
        let n = decoder.decode_float(packet, &mut out, false).map_err(|e| format!("{e:?}"))?;
        samples.extend(out[..n * 2].iter().map(|s| (s.clamp(-1.0, 1.0) * 32_767.0) as i16));
    }
    std::fs::write(dir.join(format!("{name}-{n}.wav")), wav(&samples, 48_000)).map_err(|e| e.to_string())?;
    gaps.sort_unstable();
    Ok(format!(
        "{} pictures ({} key frames) of {w}×{h}, {} ms apart at the median, {:.1} s of sound; {} packets, {} came twice; in {}",
        s.pictures.len(),
        s.pictures.iter().filter(|p| p.0).count(),
        gaps[gaps.len() / 2],
        samples.len() as f64 / 2.0 / 48_000.0,
        s.packets,
        s.twice,
        path.display()
    ))
}

/// A Chromecast called `name`: where it is, as Olo's programs are told.
fn chromecast(name: &str, seconds: u64, kept_in: Option<PathBuf>) -> String {
    let tv = Arc::new(Mutex::new(cast::fake::Tv { film: Duration::from_secs(seconds), ..Default::default() }));
    if let Some(dir) = kept_in {
        let (tv, name) = (tv.clone(), name.to_owned());
        std::thread::spawn(move || {
            let mut n = 0;
            loop {
                n += 1;
                // (Told to stop, once it was shown something.)
                while !tv.lock().unwrap().asked.iter().skip_while(|a| *a != "OFFER").any(|a| a == "STOP") {
                    std::thread::sleep(Duration::from_millis(500));
                }
                let mut tv = tv.lock().unwrap();
                tv.asked.clear();
                match keep_cast(&dir, &name, n, &std::mem::take(&mut *tv.shown.lock().unwrap())) {
                    Ok(said) => println!("{name}: {said}"),
                    Err(e) => println!("{name}: not kept: {e}"),
                }
            }
        });
    }
    format!("{name}=cast:{}", cast::fake::serve(tv))
}

/// A receiver with only the older AirPlay, called `name`: where it is,
/// as Olo's programs are told, with an old Apple TV's features.
fn from_before(name: &str, seconds: u64, kept_in: Option<PathBuf>) -> String {
    let tv = Arc::new(Mutex::new(older::fake::Tv::new("1234")));
    tv.lock().unwrap().film = seconds as f64;
    if let Some(dir) = kept_in {
        let (tv, name) = (tv.clone(), name.to_owned());
        std::thread::spawn(move || {
            let mut n = 0;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let mut tv = tv.lock().unwrap();
                if tv.playing || tv.list.is_empty() {
                    continue;
                }
                n += 1;
                let path = dir.join(format!("{name}-{n}.ts"));
                let (list, pieces) = (std::mem::take(&mut tv.list), std::mem::take(&mut tv.fetched));
                match std::fs::write(&path, pieces.iter().flat_map(|(_, bytes)| bytes).copied().collect::<Vec<u8>>()) {
                    Ok(()) => println!("{name}: {} pieces, its list {}; in {}", pieces.len(), if list.contains("#EXT-X-ENDLIST") { "ended" } else { "not ended" }, path.display()),
                    Err(e) => println!("{name}: not kept: {e}"),
                }
            }
        });
    }
    format!("{name}={} 0x5A7FFFF7,0xE", older::fake::serve(tv))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let seconds = args.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(600);
    let mut names: Vec<String> = args.collect();
    if names.is_empty() {
        names.push("Front Room".into());
    }
    let kept_in = std::env::var_os("OLO_AIRPLAY_KEEP").map(PathBuf::from);
    let receivers: Vec<String> = names
        .iter()
        .map(|name| {
            if let Some(name) = name.strip_prefix("cast:") {
                return chromecast(name, seconds, kept_in.clone());
            }
            if let Some(name) = name.strip_prefix("older:") {
                return from_before(name, seconds, kept_in.clone());
            }
            let tv = Arc::new(Mutex::new(play::fake::Tv::new(Arc::new(Mutex::new(pairing::fake::Receiver::new("1234"))))));
            tv.lock().unwrap().film = Duration::from_secs(seconds);
            if let Some(dir) = kept_in.clone() {
                let (tv, name) = (tv.clone(), name.clone());
                std::thread::spawn(move || {
                    let mut n = 0;
                    loop {
                        std::thread::sleep(Duration::from_millis(500));
                        let shown = tv.lock().unwrap().shown.clone();
                        let mut s = shown.lock().unwrap();
                        if !s.closed {
                            continue;
                        }
                        n += 1;
                        match keep(&dir, &name, n, &s) {
                            Ok(said) => println!("{name}: {said}"),
                            Err(e) => println!("{name}: not kept: {e}"),
                        }
                        *s = Shown::default();
                    }
                });
            }
            format!("{name}={}", play::fake::serve_many(tv))
        })
        .collect();
    println!("{}={}", olo_airplay::RECEIVERS_ENV, receivers.join(";"));
    loop {
        std::thread::park();
    }
}
