//! A recording trimmed, without encoding it again (`olo-screenshot
//! --trim`, the Viewer's Trim…): its pictures copied from the key frame at
//! or before the start to the one showing at the end, an edit list
//! starting playback exactly at the start; its sound (AAC) copied from a
//! frame before the start (the decoder's overlap) with its own edit list.
//! As fast as copying the file; nothing lost. For Olo's recordings and
//! any H.264, HEVC or AV1 MP4 without reordered frames (B-frames:
//! refused): the samples and the video's sample entries (more than one
//! where a recording's encoder failed and another went on) are copied as
//! they are.

use std::{
    fs::File,
    io::BufReader,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{Mp4, aac};

/// What was made.
#[derive(Debug, Clone, PartialEq)]
pub struct Trimmed {
    /// Visible video after clipping to the available samples, excluding preroll.
    pub seconds: f64,
    pub frames: usize,
    pub sound: bool,
}

/// `src` from `start` to `end` seconds, into `dst`.
pub fn trim(src: &Path, dst: &Path, start: f64, end: f64) -> Result<Trimmed, String> {
    trim_with(src, start, end, &AtomicBool::new(false), |w, h, scale, entry| Mp4::copying(dst, w, h, scale, entry)).map(|(made, _)| made)
}

/// Like [`trim`], writing to an empty file the caller has open for writing.
/// Returns the same file, complete and synced. On failure or cancellation
/// the caller discards the draft.
pub fn trim_into(src: &Path, out: File, start: f64, end: f64, cancel: &AtomicBool) -> Result<(Trimmed, File), String> {
    trim_with(src, start, end, cancel, |w, h, scale, entry| {
        let codec = entry.get(4..8).and_then(crate::Codec::of_entry).unwrap_or_default();
        let mut mp4 = Mp4::create_in(out, w, h, scale, codec)?;
        mp4.next_entry(entry)?;
        Ok(mp4)
    })
}

/// One stretch of a track. Playback starts at `start` seconds in the
/// movie, at tick `offset` in the media. Empty edits delay playback.
struct Playback {
    start: f64,
    end: f64,
    offset: u64,
    scale: u32,
}

impl Playback {
    fn of(track: &mp4::Mp4Track, movie_scale: u32, end: f64) -> Result<Self, &'static str> {
        const UNSUPPORTED: &str = "Trim needs one continuous edit at normal speed on each track";
        if movie_scale == 0 || track.timescale() == 0 {
            return Err("a movie or track clock is missing");
        }
        let mut play = Self { start: 0.0, end, offset: 0, scale: track.timescale() };
        if let Some(edits) = &track.trak.edts {
            let list = edits.elst.as_ref().ok_or(UNSUPPORTED)?;
            let (media, gaps) = list.entries.split_last().ok_or(UNSUPPORTED)?;
            // The reader gives us the unsigned bits of a signed media
            // time. Only -1 means an empty edit.
            let (empty, max) = match list.version {
                0 => (u64::from(u32::MAX), i32::MAX as u64),
                1 => (u64::MAX, i64::MAX as u64),
                _ => return Err(UNSUPPORTED),
            };
            if media.media_time > max || gaps.iter().any(|e| e.media_time != empty) || list.entries.iter().any(|e| e.media_rate != 1 || e.media_rate_fraction != 0) {
                return Err(UNSUPPORTED);
            }
            let before = gaps.iter().try_fold(0u64, |sum, e| sum.checked_add(e.segment_duration)).ok_or("edit duration overflow")?;
            let until = before.checked_add(media.segment_duration).ok_or("edit duration overflow")?;
            play.start = before as f64 / f64::from(movie_scale);
            play.end = end.min(until as f64 / f64::from(movie_scale));
            play.offset = media.media_time;
        }
        // Check the requested end even if the edit or sample EOF clips it.
        play.ticks(end)?;
        Ok(play)
    }

    fn ticks(&self, seconds: f64) -> Result<u64, &'static str> {
        const OUT_OF_RANGE: &str = "the trim range doesn't fit the track's clock";
        let ticks = ((seconds - self.start).max(0.0) * f64::from(self.scale)).round();
        if ticks >= u64::MAX as f64 {
            return Err(OUT_OF_RANGE);
        }
        (ticks as u64).checked_add(self.offset).ok_or(OUT_OF_RANGE)
    }

    fn seconds(&self, tick: u64) -> f64 {
        self.start + (tick - self.offset) as f64 / f64::from(self.scale)
    }
}

/// Zero-based AAC packets intersecting [from, to), plus one packet of
/// decoder overlap when there is sound to play. Skip whole runs without
/// reading the packets before the cut.
fn audio_packets(track: &mp4::Mp4Track, from: u64, to: u64) -> Result<Option<std::ops::Range<u32>>, String> {
    let durations = track.sample_durations().map_err(|e| e.to_string())?;
    if from >= to {
        return Ok(None);
    }
    let mut left = track.sample_count();
    let (mut first, mut end, mut ticks) = (0, 0, 0u64);
    for row in durations {
        if row.sample_delta == 0 || row.sample_count > left {
            return Err("invalid audio packet times".into());
        }
        left -= row.sample_count;
        let (n, d) = (u64::from(row.sample_count), u64::from(row.sample_delta));
        first += (from.saturating_sub(ticks) / d).min(n) as u32;
        end += to.saturating_sub(ticks).div_ceil(d).min(n) as u32;
        ticks += n * d;
    }
    if left != 0 {
        return Err("missing audio packet times".into());
    }
    Ok((first < end).then(|| first.saturating_sub(1)..end))
}

/// Wait for a usable key frame before creating or truncating a destination.
fn trim_with(src: &Path, start: f64, end: f64, cancel: &AtomicBool, create: impl FnOnce(u32, u32, u32, Vec<u8>) -> std::io::Result<Mp4>) -> Result<(Trimmed, File), String> {
    let check = || if cancel.load(Ordering::Relaxed) { Err("cancelled") } else { Ok(()) };
    check()?;
    if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
        return Err("the end must come after the start".into());
    }
    let Movie { reader: mut r, track: vt, entries, marked } = Movie::open(src)?;
    let movie_scale = r.moov.mvhd.timescale;
    let video = &r.tracks()[&vt];
    let play = Playback::of(video, movie_scale, end)?;
    let from_ticks = play.ticks(start)?;
    let to_ticks = play.ticks(play.end)?;
    if from_ticks >= to_ticks {
        return Err("nothing between the start and the end".into());
    }
    let entry_of = |i: u32| &entries[entries.partition_point(|(from, _)| *from <= i) - 1].1;
    let (vscale, vcount) = (video.timescale(), video.sample_count());
    let mut visible_end = 0;
    let mut samples = Vec::new();
    for i in 1..=vcount {
        check()?;
        let Some(s) = r.read_sample(vt, i).map_err(|e| e.to_string())? else { break };
        if s.rendering_offset != 0 {
            return Err("this video's frames are reordered (B-frames): it can't be trimmed without encoding it again".into());
        }
        let ends = s.start_time.checked_add(u64::from(s.duration)).ok_or("video sample time overflow")?;
        if ends <= from_ticks {
            if s.is_sync {
                samples.clear();
                samples.push((i, s));
            } else if !samples.is_empty() {
                samples.push((i, s));
            }
            continue;
        }
        if s.start_time >= to_ticks {
            break;
        }
        visible_end = ends.min(to_ticks);
        samples.push((i, s));
    }
    // (Before the start: only from its last key frame.)
    let first_key = samples.iter().position(|(_, s)| s.is_sync).ok_or("no key frame before the start")?;
    samples.drain(..first_key);
    let Some((first_i, first)) = samples.first() else { return Err("nothing between the start and the end".into()) };
    // A key frame retained for decoding can be all that's left at EOF.
    let visible_start = from_ticks.max(first.start_time);
    if visible_end <= visible_start {
        return Err("nothing between the start and the end".into());
    }
    if visible_end - first.start_time > u64::from(u32::MAX) {
        return Err("the trimmed video is too long for this MP4".into());
    }
    let lead = (visible_start - first.start_time) as u32;
    let shown = (visible_end - visible_start) as u32;
    let seconds = f64::from(shown) / f64::from(vscale);
    let mut entry_now = entry_of(*first_i);
    let (w, h) = dimensions(entry_now);
    // Keep the audio clock's precision. Convert a video sample time back
    // to playback time only when a missing key frame or EOF cut the range.
    let mut audio_samples = Vec::new();
    let sound = tracks(&r).find(|t| t.track_type().ok() == Some(mp4::TrackType::Audio) && t.media_type().ok() == Some(mp4::MediaType::AAC));
    let audio = if let Some(t) = sound {
        let at = t.track_id();
        let from = if visible_start > from_ticks { play.seconds(visible_start) } else { start.max(play.start) };
        let to = if visible_end < to_ticks { play.seconds(visible_end) } else { play.end };
        let sound = Playback::of(t, movie_scale, end)?;
        let m0 = sound.ticks(from)?;
        let m1 = sound.ticks(to.min(sound.end))?;
        if let Some(packets) = audio_packets(t, m0, m1)? {
            if sound.start > from {
                return Err("Trim can't keep a gap before the sound starts".into());
            }
            // The reader exposes the configuration of the first AAC entry only.
            visit_entries(t, |_, index| (index == 1).then_some(())).ok_or("unsupported AAC sample description")?;
            let aot = t.audio_profile().map(|p| p as u8).unwrap_or(2);
            let freq = t.sample_freq_index().map(|f| f as u8).unwrap_or(3);
            let chans = t.channel_config().map(|c| c as u8).unwrap_or(2);
            let config = vec![(aot << 3) | (freq >> 1), ((freq & 1) << 7) | (chans << 3)];
            let bitrate = t.bitrate();
            let mut delay = 0;
            let mut media_ticks = 0u32;
            for i in packets {
                check()?;
                let s = r.read_sample(at, i + 1).map_err(|e| e.to_string())?.ok_or("missing audio packet")?;
                if audio_samples.is_empty() {
                    delay = u32::try_from(m0 - s.start_time).map_err(|_| "the audio lead is too long for this MP4")?;
                }
                let ticks = (m1 - s.start_time).min(u64::from(s.duration)) as u32;
                // The copy's audio media header holds 32 bits, including overlap.
                media_ticks = media_ticks.checked_add(ticks).ok_or("the trimmed sound is too long for this MP4")?;
                audio_samples.push((s.bytes, ticks));
            }
            let track = aac::Track { config, channels: u32::from(chans), delay };
            Some((track, sound.scale, bitrate))
        } else {
            None
        }
    } else {
        None
    };
    check()?;
    let mut mp4 = create(w, h, vscale, entry_now.clone()).map_err(|e| e.to_string())?;
    if marked {
        mp4.mark_olo();
    }
    if let Some((track, rate, bitrate)) = audio {
        mp4.with_sound(&track, rate, bitrate);
    }
    let has_sound = !audio_samples.is_empty();
    // Written: the pictures as they were, each shown its time, the last
    // cut at the end; the sound between them.
    let n = samples.len();
    let mut sound = audio_samples.into_iter();
    let per = sound.len().div_ceil(n.max(1)).max(1);
    for (k, (i, s)) in samples.iter().enumerate() {
        check()?;
        let shown_till = (s.start_time + u64::from(s.duration)).min(to_ticks);
        let duration = shown_till.saturating_sub(s.start_time).max(1) as u32;
        // (Another encoder's stream from here: its entry too.)
        if entry_of(*i) != entry_now {
            entry_now = entry_of(*i);
            mp4.next_entry(entry_now.clone()).map_err(|e| e.to_string())?;
        }
        mp4.add_sample(&s.bytes, k == 0 || s.is_sync, duration).map_err(|e| e.to_string())?;
        for (au, ticks) in sound.by_ref().take(per) {
            check()?;
            mp4.add_sound_for(&au, ticks).map_err(|e| e.to_string())?;
        }
    }
    for (au, ticks) in sound {
        check()?;
        mp4.add_sound_for(&au, ticks).map_err(|e| e.to_string())?;
    }
    check()?;
    mp4.start_at(lead);
    let file = mp4.finish_with_audio_limit(shown).map_err(|e| e.to_string())?;
    check()?;
    Ok((Trimmed { seconds, frames: n, sound: has_sound }, file))
}

/// The video track's first sample entry (the whole box: `avc1`, `hvc1`,
/// `av01`, …), read from the file's boxes.
#[cfg(test)]
pub(crate) fn video_entry(path: &Path) -> Option<Vec<u8>> {
    video_entries(path)?.into_iter().next().map(|(_, e)| e)
}

pub(crate) type Reader = mp4::Mp4Reader<BufReader<File>>;

/// Keep the sample tables, the raw codec entries and the recording mark
/// together even if someone replaces the file at its name.
pub(crate) struct Movie {
    pub(crate) reader: Reader,
    pub(crate) track: u32,
    pub(crate) entries: Vec<(u32, Vec<u8>)>,
    marked: bool,
}

impl Movie {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        use std::io::Seek as _;
        let mut file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        let moov = read_moov(&mut file, size).ok_or("no movie header")?;
        file.rewind().map_err(|e| e.to_string())?;
        let reader = mp4::Mp4Reader::read_header(BufReader::new(file), size).map_err(|e| format!("not a video Olo can read: {e}"))?;
        if reader.tracks().len() != reader.moov.traks.len() {
            return Err("duplicate track ID".into());
        }
        let video = tracks(&reader).find(|t| t.track_type().ok() == Some(mp4::TrackType::Video)).ok_or("no video in it")?;
        let track = video.track_id();
        let entries = entries_for(&moov, video).ok_or("missing or unsupported video sample description (H.264, HEVC or AV1)")?;
        Ok(Self { reader, track, entries, marked: marked(&moov) })
    }
}

pub(crate) fn marked(moov: &[u8]) -> bool {
    find(moov, b"udta").and_then(|u| find(u, crate::OLO_MARK)).is_some()
}

/// The reader indexes tracks by ID. Choose them in the order in the file.
fn tracks(reader: &Reader) -> impl Iterator<Item = &mp4::Mp4Track> {
    reader.moov.traks.iter().map(|t| &reader.tracks()[&t.tkhd.track_id])
}

/// Width and height in a visual sample entry, including codecs the MP4 reader skips.
pub(crate) fn dimensions(entry: &[u8]) -> (u32, u32) {
    (u32::from(u16::from_be_bytes([entry[32], entry[33]])), u32::from(u16::from_be_bytes([entry[34], entry[35]])))
}

#[cfg(test)]
pub(crate) fn video_entries(path: &Path) -> Option<Vec<(u32, Vec<u8>)>> {
    Some(Movie::open(path).ok()?.entries)
}

/// The MP4 reader knows only the first sample description. Look up the
/// whole table by track ID and use the reader's chunk-to-sample mapping.
fn entries_for(moov: &[u8], track: &mp4::Mp4Track) -> Option<Vec<(u32, Vec<u8>)>> {
    let u32_at = |b: &[u8], at: usize| b.get(at..at + 4).and_then(|x| x.try_into().ok()).map(u32::from_be_bytes);
    let mut at = 0;
    while let Some((kind, body, next)) = child(moov, at) {
        at = next;
        if kind != *b"trak" {
            continue;
        }
        let tkhd = find(body, b"tkhd")?;
        let id = u32_at(tkhd, if *tkhd.first()? == 1 { 20 } else { 12 })?;
        if id != track.track_id() {
            continue;
        }
        let mdia = find(body, b"mdia")?;
        let stbl = find(mdia, b"minf").and_then(|m| find(m, b"stbl"))?;
        let stsd = find(stbl, b"stsd")?;
        let mut entries = Vec::new();
        let mut rest = stsd.get(8..)?;
        for _ in 0..u32_at(stsd, 4)? {
            let size = u32_at(rest, 0)? as usize;
            if size < 8 {
                return None;
            }
            let (entry, next) = rest.split_at_checked(size)?;
            entries.push(entry);
            rest = next;
        }
        let mut out: Vec<(u32, Vec<u8>)> = Vec::new();
        visit_entries(track, |from, index| {
            let entry = *entries.get(index.checked_sub(1)? as usize)?;
            // The fixed fields of a visual sample entry take 86 bytes with its header.
            let boxes = entry.get(86..)?;
            let (config, minimum) = match crate::Codec::of_entry(&entry[4..8])? {
                crate::Codec::H264 => (b"avcC", 7),
                crate::Codec::Hevc => (b"hvcC", 23),
                crate::Codec::Av1 => (b"av1C", 4),
            };
            if find(boxes, config)?.len() < minimum || matches!(dimensions(entry), (0, _) | (_, 0)) {
                return None;
            }
            if out.last().is_none_or(|(_, last)| last != entry) {
                out.push((from, entry.to_vec()));
            }
            Some(())
        })?;
        return (!out.is_empty()).then_some(out);
    }
    None
}

/// Each run's first sample and description index, both counted from one.
/// Check the chunks before the reader uses their sizes to locate a sample.
fn visit_entries(track: &mp4::Mp4Track, mut visit: impl FnMut(u32, u32) -> Option<()>) -> Option<()> {
    if track.trafs.is_empty() {
        let table = &track.trak.mdia.minf.stbl;
        let chunks = table.stco.as_ref().map(|c| c.entries.len()).or_else(|| table.co64.as_ref().map(|c| c.entries.len()))?;
        if table.stsc.entries.first()?.first_chunk != 1 {
            return None;
        }
        let mut previous = 0;
        for run in &table.stsc.entries {
            if run.samples_per_chunk == 0 || run.first_chunk <= previous || run.first_chunk as usize > chunks {
                return None;
            }
            previous = run.first_chunk;
            visit(run.first_sample, run.sample_description_index)?;
        }
    } else {
        let mut first = 1u32;
        for fragment in &track.trafs {
            let count = fragment.trun.as_ref()?.sample_count;
            if count > 0 {
                visit(first, fragment.tfhd.sample_description_index.unwrap_or(track.default_sample_description_index))?;
                first = first.checked_add(count)?;
            }
        }
    }
    Some(())
}

/// An MP4's `moov` box, read on its own (seeking past the pictures).
pub(crate) fn moov(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    read_moov(&mut f, len)
}

fn read_moov(f: &mut File, len: u64) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut at = 0u64;
    while len - at >= 8 {
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let (mut size, mut head) = (u64::from(u32::from_be_bytes(h[0..4].try_into().ok()?)), 8u64);
        if size == 1 {
            f.read_exact(&mut h[8..16]).ok()?;
            size = u64::from_be_bytes(h[8..16].try_into().ok()?);
            head = 16;
        } else if size == 0 {
            size = len - at;
        }
        if size < head || size > len - at {
            return None;
        }
        if &h[4..8] == b"moov" {
            let mut body = vec![0u8; usize::try_from(size - head).ok()?];
            f.read_exact(&mut body).ok()?;
            return Some(body);
        }
        at += size;
    }
    None
}

/// The first video and first AAC track's media starts, keyed by 1 and 2.
/// Read the edit from the same track as its handler and sample description.
pub(crate) fn edit_starts(path: &Path) -> Option<std::collections::HashMap<u8, u32>> {
    let moov = moov(path)?;
    let moov = moov.as_slice();
    let mut out = std::collections::HashMap::new();
    let mut seen = [false; 3];
    let mut at = 0;
    while let Some((kind, body, next)) = child(moov, at) {
        at = next;
        if kind != *b"trak" {
            continue;
        }
        let mdia = find(body, b"mdia")?;
        let handler = match find(mdia, b"hdlr")?.get(8..12)? {
            b"vide" => 1,
            b"soun" => {
                // Like the MP4 reader, check the first stsd entry for AAC.
                let stsd = find(mdia, b"minf").and_then(|m| find(m, b"stbl")).and_then(|s| find(s, b"stsd"));
                if stsd.and_then(|s| s.get(12..16)) != Some(b"mp4a") {
                    continue;
                }
                2
            }
            _ => continue,
        };
        // A later track's edit must not set the lead of an unedited first track.
        if std::mem::replace(&mut seen[usize::from(handler)], true) {
            continue;
        }
        if let Some(elst) = find(body, b"edts").and_then(|e| find(e, b"elst")) {
            // The segment duration and signed media time both widen in version 1.
            let start = match elst.first() {
                Some(0) if elst.len() >= 16 => i64::from(i32::from_be_bytes(elst[12..16].try_into().ok()?)),
                Some(1) if elst.len() >= 24 => i64::from_be_bytes(elst[16..24].try_into().ok()?),
                _ => continue,
            };
            if let Ok(start) = u32::try_from(start) {
                out.insert(handler, start);
            }
        }
    }
    Some(out)
}

/// The first box `kind` among `data`'s children: its body.
pub(crate) fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let mut at = 0;
    while let Some((k, body, next)) = child(data, at) {
        if k == *kind {
            return Some(body);
        }
        at = next;
    }
    None
}

/// The box at `at` in `data`: its kind, body and where the next starts.
fn child(data: &[u8], at: usize) -> Option<([u8; 4], &[u8], usize)> {
    let head = data.get(at..at + 8)?;
    let mut size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let kind = [head[4], head[5], head[6], head[7]];
    let mut body_at = at + 8;
    if size == 1 {
        let large = data.get(at + 8..at + 16)?;
        size = u64::from_be_bytes(large.try_into().ok()?) as usize;
        body_at = at + 16;
    } else if size == 0 {
        size = data.len() - at;
    }
    let end = at.checked_add(size)?.min(data.len());
    Some((kind, data.get(body_at..end)?, end))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{H264, Order};

    /// Four seconds, a picture a second and a key frame every two seconds.
    fn recording(src: &Path, sound: bool) {
        recording_with_audio(src, if sound { 190 } else { 0 }, 1024);
    }

    fn recording_with_audio(src: &Path, packets: u32, delay: u32) {
        let (w, h) = (64u32, 48u32);
        let mut enc = H264::new(w, h, 1).unwrap();
        let mut mp4 = Mp4::create(src, w, h, 1000).unwrap();
        for i in 0..4u8 {
            let px: Vec<u8> = (0..w * h).flat_map(|_| [i * 60, i * 60, i * 60, 255]).collect();
            let (bits, key) = enc.encode(&px, w as usize * 4, Order::Bgra).unwrap();
            mp4.add(&bits, key, 1000).unwrap();
        }
        if packets != 0 {
            // Mark each AAC packet with its index so we can check which ones Trim copied.
            mp4.with_sound(&aac::Track { config: vec![0x11, 0x90], channels: 2, delay }, 48_000, 128_000);
            for i in 0..packets {
                mp4.add_sound(&i.to_be_bytes()).unwrap();
            }
        }
        mp4.finish().unwrap();
    }

    #[test]
    fn a_recording_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("r.mp4"), dir.path().join("t.mp4"));
        recording(&src, false);
        let t = trim(&src, &dst, 1.5, 3.2).unwrap();
        assert!(t.frames >= 3, "{t:?}");
        let f = std::fs::File::open(&dst).unwrap();
        let size = f.metadata().unwrap().len();
        let r = mp4::Mp4Reader::read_header(std::io::BufReader::new(f), size).unwrap();
        let v = r.tracks().values().next().unwrap();
        // The copy starts at a key frame at or before 1.5 s, and plays
        // from 1.5 s by its edit list: 1.7 s long.
        let starts = edit_starts(&dst).unwrap();
        assert!(starts.get(&1).is_some_and(|&s| s == 500 || s == 1500), "{starts:?}");
        assert!((1650..=1750).contains(&r.duration().as_millis()), "{:?}", r.duration());
        assert!(v.sample_count() >= 3);
    }

    #[test]
    fn trim_into_keeps_writing_the_open_file_when_its_name_changes() {
        use std::os::fd::AsRawFd as _;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        recording(&path("input"), false);
        let expected = trim(&path("input"), &path("expected"), 1.5, 3.2).unwrap();
        let out = File::create_new(path("draft")).unwrap();
        let fd = out.as_raw_fd();
        std::fs::rename(path("draft"), path("moved")).unwrap();
        std::fs::write(path("draft"), b"other file").unwrap();
        let (made, file) = trim_into(&path("input"), out, 1.5, 3.2, &AtomicBool::new(false)).unwrap();
        assert_eq!(file.as_raw_fd(), fd);
        assert_eq!(made, expected);
        assert_eq!(std::fs::read(path("moved")).unwrap(), std::fs::read(path("expected")).unwrap());
        assert_eq!(std::fs::read(path("draft")).unwrap(), b"other file");
    }

    #[test]
    fn trim_regression_recut_keeps_the_same_pictures_and_audio_as_a_direct_cut() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        recording(&path("src"), true);
        trim(&path("src"), &path("first"), 1.5, 3.2).unwrap();
        assert!(edit_starts(&path("first")).unwrap()[&1] > 0);
        for start in [0.0, 0.75] {
            let direct = trim(&path("src"), &path("direct"), 1.5 + start, 2.75).unwrap();
            let out = File::create(path("recut")).unwrap();
            let (recut, _) = trim_into(&path("first"), out, start, 1.25, &AtomicBool::new(false)).unwrap();
            assert_eq!(edit_starts(&path("recut")), edit_starts(&path("direct")));
            assert_eq!(recut, direct);
            assert!(std::fs::read(path("recut")).unwrap() == std::fs::read(path("direct")).unwrap());
        }
    }

    #[test]
    fn trim_regression_reports_the_visible_length_at_eof() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        recording(&path("src"), false);
        assert_eq!(trim(&path("src"), &path("last"), 3.0, 8.0).unwrap().seconds, 1.0);
        trim(&path("src"), &path("first"), 1.5, 3.2).unwrap();
        assert_eq!(trim(&path("first"), &path("last"), 1.0, 8.0).unwrap().seconds, 0.7);
    }

    /// Both writers must make the same copy or leave both destinations alone.
    fn cut(src: &Path, start: f64, end: f64) -> Result<(Trimmed, PathBuf), String> {
        let dst = src.with_extension("copy");
        let draft = src.with_extension("draft");
        std::fs::write(&dst, b"earlier copy").unwrap();
        let saved = trim(src, &dst, start, end);
        let open = trim_into(src, File::create(&draft).unwrap(), start, end, &AtomicBool::new(false)).map(|(made, _)| made);
        assert_eq!(saved, open, "{start}..{end}");
        if saved.is_err() {
            assert!(std::fs::read(&dst).unwrap() == b"earlier copy", "{start}..{end}");
            assert_eq!(draft.metadata().unwrap().len(), 0, "{start}..{end}");
        } else {
            assert!(std::fs::read(&dst).unwrap() == std::fs::read(&draft).unwrap());
        }
        saved.map(|made| (made, dst))
    }

    fn rejected_ranges(sound: bool, ranges: &[(f64, f64)]) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording(&src, sound);
        for &(start, end) in ranges {
            assert!(cut(&src, start, end).is_err(), "{start}..{end}");
        }
    }

    fn still(src: &Path, width: u32, scale: u32, duration: u32, marked: bool) {
        let mut enc = H264::new(width, 48, 1).unwrap();
        let mut mp4 = Mp4::create(src, width, 48, scale).unwrap();
        let stride = width as usize * 4;
        let (bits, key) = enc.encode(&vec![160; stride * 48], stride, Order::Bgra).unwrap();
        mp4.add(&bits, key, duration).unwrap();
        if marked {
            mp4.mark_olo();
        }
        mp4.finish().unwrap();
    }

    fn movie(src: &Path) -> mp4::Mp4Reader<BufReader<File>> {
        mp4::read_mp4(File::open(src).unwrap()).unwrap()
    }

    fn before_moov(src: &Path) -> Vec<u8> {
        let mut bytes = std::fs::read(src).unwrap();
        bytes.truncate(bytes.len() - moov(src).unwrap().len() - 8);
        bytes
    }

    fn replace_index(src: &Path, mut bytes: Vec<u8>, index: &mp4::MoovBox) {
        use mp4::WriteBox as _;
        index.write_box(&mut bytes).unwrap();
        std::fs::write(src, bytes).unwrap();
    }

    #[test]
    fn mp4_regression_missing_packet_time_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        for id in [1, 2] {
            recording(&src, true);
            let mut index = movie(&src).moov;
            index.traks[id - 1].mdia.minf.stbl.stts.entries.clear();
            replace_index(&src, before_moov(&src), &index);
            assert!(movie(&src).read_sample(id as u32, 1).is_err());
            assert!(cut(&src, 0.0, 1.0).is_err());
        }
    }

    /// Fragments have their own sample tables. Leave the codec
    /// descriptions in the initial movie and clear its sample tables.
    fn fragment_init(src: &Path, mut index: mp4::MoovBox, trex: &[u8]) -> Vec<u8> {
        use crate::bx;
        use mp4::WriteBox as _;
        for track in &mut index.traks {
            track.edts = None;
            let table = &mut track.mdia.minf.stbl;
            table.stts.entries.clear();
            table.stss = None;
            table.stsc.entries.clear();
            table.stsz.sample_count = 0;
            table.stsz.sample_sizes.clear();
            table.co64.as_mut().unwrap().entries.clear();
        }
        let mut init = Vec::new();
        index.write_box(&mut init).unwrap();
        let mut bytes = before_moov(src);
        bytes.extend(bx(b"moov", &[&init[8..], &bx(b"mvex", trex)].concat()));
        bytes
    }

    /// Give the track fragments both the absolute and moof-relative address
    /// of the first byte of media.
    fn fragment(bytes: &mut Vec<u8>, seq: u32, data: &[u8], trafs: impl Fn(u64, i32) -> Vec<u8>) {
        use crate::{bx, full};
        let moof = |at, delta| bx(b"moof", &[full(b"mfhd", 0, &seq.to_be_bytes()), trafs(at, delta)].concat());
        let delta = moof(bytes.len() as u64, 0).len() + 8;
        bytes.extend(moof((bytes.len() + delta) as u64, delta as i32));
        bytes.extend(bx(b"mdat", data));
    }

    #[test]
    fn mp4_regression_fragment_crosses_the_32_bit_clock() {
        use crate::{bx, full};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        still(&src, 64, 1_000_000, 1_000_000, false);
        // One fragment of 4296 one-byte samples, each a second long.
        let trex = full(b"trex", 0, &[1u32, 1, 1_000_000, 1, 0].map(u32::to_be_bytes).concat());
        let mut bytes = fragment_init(&src, movie(&src).moov, &trex);
        let sizes = [4296u32.to_be_bytes().to_vec(), 1u32.to_be_bytes().repeat(4296)].concat();
        fragment(&mut bytes, 1, &[1; 4296], |offset, _| {
            let tfhd = full(b"tfhd", 1, &[1u32.to_be_bytes().as_slice(), &offset.to_be_bytes()].concat());
            bx(b"traf", &[tfhd, full(b"trun", 0x200, &sizes)].concat())
        });
        std::fs::write(&src, bytes).unwrap();
        let mut r = movie(&src);
        assert_eq!(r.read_sample(1, 4295).unwrap().unwrap().start_time, 4_294_000_000);
        assert_eq!(r.read_sample(1, 4296).unwrap().unwrap().start_time, 4_295_000_000);
    }

    fn av_init(src: &Path, video_last: bool, defaults: [u32; 2]) -> (Vec<u8>, Vec<u8>) {
        recording_with_audio(src, 47, 0);
        let mut r = movie(src);
        let picture = r.read_sample(1, 1).unwrap().unwrap().bytes;
        let mut index = r.moov;
        index.mvhd.duration = 1000;
        for (track, rate) in index.traks.iter_mut().zip([90_000, 48_000]) {
            track.tkhd.duration = 1000;
            track.mdia.mdhd.timescale = rate;
            track.mdia.mdhd.duration = u64::from(rate);
        }
        let trex = |id: u32| crate::full(b"trex", 0, &[id, 1, defaults[id as usize - 1], 0, 0].map(u32::to_be_bytes).concat());
        let order = if video_last { [2, 1] } else { [1, 2] };
        (fragment_init(src, index, &order.map(trex).concat()), picture.to_vec())
    }

    /// Each fragment holds one packet at an explicit file offset. The two tracks
    /// use different clocks and can supply their durations at any of three levels.
    fn fragmented_av(src: &Path, video_last: bool, defaults: [u32; 2], durations: Option<[u32; 2]>, sample: Option<[u32; 2]>) {
        use crate::{bx, full};
        let (mut bytes, picture) = av_init(src, video_last, defaults);
        let mut seq = 0u32;
        let mut packet = |id: u32, content: &[u8]| {
            seq += 1;
            fragment(&mut bytes, seq, content, |offset, _| {
                let mut header = [id.to_be_bytes().as_slice(), &offset.to_be_bytes()].concat();
                let mut run = 1u32.to_be_bytes().to_vec();
                let (mut flags, mut fields) = (1, 0x200);
                if let Some(d) = durations {
                    flags |= 8;
                    header.extend(d[id as usize - 1].to_be_bytes());
                }
                if let Some(d) = sample {
                    fields |= 0x100;
                    run.extend(d[id as usize - 1].to_be_bytes());
                }
                run.extend((content.len() as u32).to_be_bytes());
                bx(b"traf", &[full(b"tfhd", flags, &header), full(b"trun", fields, &run)].concat())
            });
        };
        for _ in 0..30 {
            packet(1, &picture);
        }
        for i in 0..47u32 {
            packet(2, &i.to_be_bytes());
        }
        std::fs::write(src, bytes).unwrap();
    }

    fn run(delta: i32, sizes: &[u32]) -> Vec<u8> {
        let mut body = (sizes.len() as u32).to_be_bytes().to_vec();
        body.extend(delta.to_be_bytes());
        for size in sizes {
            body.extend(size.to_be_bytes());
        }
        crate::full(b"trun", 0x201, &body)
    }

    #[test]
    fn mp4_fix2_fragment_packet_addresses() {
        use crate::{bx, full};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let (init, picture) = av_init(&src, true, [0, 0]);
        for delta in [Some(0i32), Some(-12), Some(7), None] {
            let mut bytes = init.clone();
            // Include different sizes so a fixed stride cannot pass.
            let packets: Vec<_> = (0..47u32).map(|i| i.to_be_bytes().repeat(if delta == Some(0) { 1 } else { 1 + i as usize % 3 })).collect();
            let sizes: Vec<_> = packets.iter().map(|p| p.len() as u32).collect();
            let data = [picture.clone(), packets.concat()].concat();
            fragment(&mut bytes, 1, &data, |at, relative| {
                // The first traf implicitly starts at the moof. A later one
                // needs an explicit base or default-base-is-moof.
                let header = full(b"tfhd", 8, &[1u32, 90_000].map(u32::to_be_bytes).concat());
                let video = bx(b"traf", &[header, run(relative, &[picture.len() as u32])].concat());
                let (header, offset) = if let Some(d) = delta {
                    let base = (at + picture.len() as u64).checked_add_signed(-i64::from(d)).unwrap();
                    (full(b"tfhd", 9, &[2u32.to_be_bytes().as_slice(), &base.to_be_bytes(), &1024u32.to_be_bytes()].concat()), d)
                } else {
                    (full(b"tfhd", 0x020008, &[2u32, 1024].map(u32::to_be_bytes).concat()), relative + picture.len() as i32)
                };
                let audio = bx(b"traf", &[header, run(offset, &sizes)].concat());
                [video, audio].concat()
            });
            std::fs::write(&src, bytes).unwrap();
            let (_, dst) = cut(&src, 0., 1.).unwrap();
            let mut copy = movie(&dst);
            assert_eq!(copy.sample_count(2).unwrap(), 47);
            for (i, packet) in packets.iter().enumerate() {
                let sample = copy.read_sample(2, i as u32 + 1).unwrap().unwrap();
                assert_eq!(sample.bytes[..], packet[..], "packet {i}, delta {delta:?}");
            }
            assert_eq!(copy.read_sample(1, 1).unwrap().unwrap().bytes[..], picture);
        }
    }

    #[test]
    fn mp4_fix2_refuses_invalid_fragment_layouts_before_writing() {
        use crate::{bx, full};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let (init, picture) = av_init(&src, true, [90_000, 1024]);
        let size = picture.len() as u32;
        let header = |base: u64| full(b"tfhd", 1, &[1u32.to_be_bytes().as_slice(), &base.to_be_bytes()].concat());
        for case in ["second run", "implicit base", "missing sizes", "empty sample", "file header", "past mdat", "underflow", "overflow"] {
            let mut bytes = init.clone();
            fragment(&mut bytes, 1, &picture, |at, _| {
                let video = bx(b"traf", &[header(at), run(0, &[size])].concat());
                let fields = match case {
                    "second run" => vec![header(at), run(0, &[1]), run(1, &[size - 1])],
                    "implicit base" => return [video, bx(b"traf", &[full(b"tfhd", 0, &2u32.to_be_bytes()), run(0, &[4])].concat())].concat(),
                    "missing sizes" => vec![header(at), full(b"trun", 0, &1u32.to_be_bytes())],
                    "empty sample" => vec![header(at), run(0, &[0])],
                    "file header" => vec![header(0), run(0, &[size])],
                    "past mdat" => vec![header(at), run(0, &[size, 1])],
                    "underflow" => vec![header(0), run(-1, &[size])],
                    "overflow" => vec![header(u64::MAX), run(1, &[size])],
                    _ => unreachable!(),
                };
                bx(b"traf", &fields.concat())
            });
            bytes.extend(bx(b"free", &[0; 8]));
            std::fs::write(&src, bytes).unwrap();
            assert!(cut(&src, 0., 1.).is_err(), "{case}");
        }
    }

    #[test]
    fn mp4_fix2_refuses_to_drop_the_initial_samples() {
        use crate::{bx, full};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        still(&src, 64, 1000, 1000, false);
        let mut bytes = before_moov(&src);
        let mut init = moov(&src).unwrap();
        let trex = full(b"trex", 0, &[1u32, 1, 1000, 0, 0].map(u32::to_be_bytes).concat());
        init.extend(bx(b"mvex", &trex));
        bytes.extend(bx(b"moov", &init));
        let picture = movie(&src).read_sample(1, 1).unwrap().unwrap().bytes;
        fragment(&mut bytes, 1, &picture, |at, _| {
            let header = full(b"tfhd", 1, &[1u32.to_be_bytes().as_slice(), &at.to_be_bytes()].concat());
            bx(b"traf", &[header, run(0, &[picture.len() as u32])].concat())
        });
        std::fs::write(&src, bytes).unwrap();
        assert!(cut(&src, 0., 2.).is_err());
    }

    /// Three H.264 pictures, I,P,P. The two P frames need the first picture.
    fn three_pictures(src: &Path) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut enc = H264::new(64, 48, 30).unwrap();
        let mut mux = Mp4::create(src, 64, 48, 1000).unwrap();
        let mut px = vec![128u8; 64 * 48 * 4];
        for i in 0..3 {
            px[i * 256..i * 256 + 16].fill(3);
            let (packet, key) = enc.encode(&px, 256, Order::Bgra).unwrap();
            assert_eq!(key, i == 0);
            mux.add(&packet, key, 1000).unwrap();
        }
        mux.finish().unwrap();
        let mut r = movie(src);
        let pictures = (1..=3).map(|i| r.read_sample(1, i).unwrap().unwrap().bytes.to_vec()).collect();
        // The track default says non-sync. Each test overrides it for the I frame.
        let trex = crate::full(b"trex", 0, &[1u32, 1, 0, 0, 0x0001_0000].map(u32::to_be_bytes).concat());
        (fragment_init(src, r.moov, &trex), pictures)
    }

    #[test]
    fn mp4_fix2_keeps_the_key_frame_from_fragment_flags() {
        use crate::{bx, full};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let (init, pictures) = three_pictures(&src);
        for source in ["sample", "first", "tfhd", "trex"] {
            let mut bytes = init.clone();
            for (i, picture) in pictures.iter().enumerate() {
                fragment(&mut bytes, i as u32 + 1, picture, |at, _| {
                    // Test non-sync and depends-on-others independently.
                    let flags = [0x0200_0000u32, 0x0001_0000, 0x0100_0000][i];
                    let mut h = [1u32.to_be_bytes().as_slice(), &at.to_be_bytes(), &1000u32.to_be_bytes()].concat();
                    let mut fields = 9;
                    if source != "trex" {
                        fields |= 32;
                        let default = if source == "tfhd" {
                            flags
                        } else if i == 0 {
                            0x0001_0000
                        } else {
                            0
                        };
                        h.extend(default.to_be_bytes());
                    }
                    let size = picture.len() as u32;
                    let (kind, values) = match source {
                        "sample" => (0x600, vec![1, size, flags]),
                        "first" => (0x204, vec![1, flags, size]),
                        "trex" if i == 0 => (0x204, vec![1, flags, size]),
                        _ => (0x200, vec![1, size]),
                    };
                    let trun = full(b"trun", kind, &values.into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>());
                    bx(b"traf", &[full(b"tfhd", fields, &h), trun].concat())
                });
            }
            std::fs::write(&src, bytes).unwrap();
            let (made, dst) = cut(&src, 2., 3.).unwrap();
            assert_eq!(made.frames, 3, "{source}");
            assert_eq!(edit_starts(&dst).unwrap()[&1], 2000);
            let mut copy = movie(&dst);
            for (i, picture) in pictures.iter().enumerate() {
                let sample = copy.read_sample(1, i as u32 + 1).unwrap().unwrap();
                assert_eq!(sample.is_sync, i == 0, "{source}");
                assert_eq!(sample.bytes[..], picture[..]);
            }
        }
    }

    #[test]
    fn mp4_fix2_fragment_composition_offsets_reach_the_reordering_check() {
        use crate::{bx, full};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let (init, pictures) = three_pictures(&src);
        for offset in [12i32, -12] {
            let mut bytes = init.clone();
            fragment(&mut bytes, 1, &pictures.concat(), |at, _| {
                let header = full(b"tfhd", 9, &[1u32.to_be_bytes().as_slice(), &at.to_be_bytes(), &1000u32.to_be_bytes()].concat());
                // first_sample_flags overrides trex for the first packet only.
                let mut body = [3u32, 0x0200_0000].map(u32::to_be_bytes).concat();
                for (i, picture) in pictures.iter().enumerate() {
                    body.extend((picture.len() as u32).to_be_bytes());
                    body.extend(if i == 2 { offset } else { 0 }.to_be_bytes());
                }
                let version = u32::from(offset < 0);
                bx(b"traf", &[header, full(b"trun", (version << 24) | 0xa04, &body)].concat())
            });
            std::fs::write(&src, bytes).unwrap();
            let mut r = movie(&src);
            assert!(cut(&src, 0., 3.).unwrap_err().contains("reordered"));
            assert!(r.read_sample(1, 1).unwrap().unwrap().is_sync);
            assert!(!r.read_sample(1, 2).unwrap().unwrap().is_sync);
            assert_eq!(r.read_sample(1, 3).unwrap().unwrap().rendering_offset, offset);
        }
    }

    #[test]
    fn mp4_fix1_fragment_times_follow_the_track_then_the_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let times = [3000, 1024];
        for (video_last, defaults, fragment, sample) in
            [(true, times, None, None), (false, times, None, None), (true, [0, 0], Some(times), None), (false, [0, 0], None, Some(times)), (true, [12, 34], Some([56, 78]), Some(times))]
        {
            fragmented_av(&src, video_last, defaults, fragment, sample);
            let (made, dst) = cut(&src, 0.0, 1.0).unwrap();
            assert_eq!((made.seconds, made.frames), (1.0, 30));
            let mut copy = movie(&dst);
            assert_eq!(copy.sample_count(2).unwrap(), 47);
            let last = copy.read_sample(2, 47).unwrap().unwrap();
            assert_eq!((last.start_time, last.duration), (47_104, 896));
            assert_eq!(last.bytes[..], 46u32.to_be_bytes());
            let (_, dst) = cut(&src, 0.5, 1.0).unwrap();
            assert_eq!(edit_starts(&dst).unwrap()[&2], 24_000 - 22 * 1024);
            assert_eq!(movie(&dst).read_sample(2, 1).unwrap().unwrap().bytes[..], 22u32.to_be_bytes());
        }
    }

    #[test]
    fn mp4_fix1_refuses_missing_fragment_timing_and_descriptions() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fragmented_av(&src, true, [3000, 0], None, None);
        assert!(cut(&src, 0.0, 1.0).is_err());
        fragmented_av(&src, false, [3000, 1024], None, Some([0, 1024]));
        assert!(cut(&src, 0.0, 1.0).is_err());
        // The first trex belongs to AAC. It names an entry that doesn't exist.
        fragmented_av(&src, true, [3000, 1024], None, None);
        let mut bytes = std::fs::read(&src).unwrap();
        let at = bytes.windows(4).position(|w| w == b"trex").unwrap() + 12;
        bytes[at..at + 4].copy_from_slice(&2u32.to_be_bytes());
        std::fs::write(&src, bytes).unwrap();
        assert!(cut(&src, 0.0, 1.0).is_err());
    }

    #[test]
    fn mp4_fix1_audio_edit_belongs_to_the_first_aac_track() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording_with_audio(&src, 100, 48_000);
        let mut index = movie(&src).moov;
        let mut other = index.traks[1].clone();
        other.tkhd.track_id = 3;
        other.edts = None;
        index.mvhd.next_track_id = 4;
        index.traks.insert(1, other);
        replace_index(&src, before_moov(&src), &index);
        let mut bytes = std::fs::read(&src).unwrap();
        let at = bytes.windows(4).position(|w| w == b"mp4a").unwrap();
        bytes[at..at + 4].copy_from_slice(b"ac-3");
        std::fs::write(&src, bytes).unwrap();
        assert_eq!(edit_starts(&src).unwrap().get(&2), Some(&48_000));
        let (_, dst) = cut(&src, 0.0, 1.0).unwrap();
        assert_eq!(movie(&dst).read_sample(2, 1).unwrap().unwrap().bytes[..], 45u32.to_be_bytes());
        assert_eq!(edit_starts(&dst).unwrap()[&2], 48_000 - 45 * 1024);
    }

    #[test]
    fn mp4_fix1_coarse_movie_clock_keeps_the_last_partial_aac_packet_on_recut() {
        coarse_movie_clock(0.999, 47_952, 47_952);
    }

    #[test]
    fn mp4_fix2_partial_aac_cannot_extend_the_movie_past_the_last_picture() {
        coarse_movie_clock(1.001, 48_048, 48_000);
    }

    fn coarse_movie_clock(end: f64, media: u64, again: u64) {
        let dir = tempfile::tempdir().unwrap();
        let (src, recut) = (dir.path().join("src"), dir.path().join("recut"));
        for hz in [1, 25] {
            recording_with_audio(&src, 47, 0);
            let mut index = movie(&src).moov;
            let video = &mut index.traks[0].mdia;
            video.mdhd.timescale = hz;
            video.mdhd.duration = u64::from(4 * hz);
            video.minf.stbl.stts.entries[0].sample_delta = hz;
            replace_index(&src, before_moov(&src), &index);
            let (made, dst) = cut(&src, 0.0, end).unwrap();
            assert!(made.sound);
            assert_eq!(made.seconds, 1.);
            let mut index = movie(&dst).moov;
            assert_eq!(index.mvhd.duration, u64::from(hz));
            let audio = index.traks.remove(1);
            assert_eq!(audio.mdia.mdhd.duration, media);
            assert_eq!(audio.mdia.minf.stbl.stts.entries.iter().map(|e| u64::from(e.sample_count) * u64::from(e.sample_delta)).sum::<u64>(), media);
            assert_eq!(audio.tkhd.duration, u64::from(hz));
            assert_eq!(audio.edts.unwrap().elst.unwrap().entries[0].segment_duration, u64::from(hz));
            std::fs::rename(dst, &recut).unwrap();
            let (made, dst) = cut(&recut, 0.0, 2.0).unwrap();
            assert!(made.sound);
            assert_eq!(made.seconds, 1.);
            let index = movie(&dst).moov;
            assert_eq!(index.mvhd.duration, u64::from(hz));
            assert_eq!(index.traks[1].mdia.mdhd.duration, again);
        }
    }

    #[test]
    fn mp4_regression_long_preroll_can_be_trimmed_again() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        still(&src, 64, 1_000_000, 2_201_000_000, false);
        for (lead, version) in [(i32::MAX as u32, 0), (2_200_000_000, 1)] {
            let (_, dst) = cut(&src, f64::from(lead) / 1e6, 2201.0).unwrap();
            let index = movie(&dst).moov;
            let list = index.traks[0].edts.as_ref().unwrap().elst.as_ref().unwrap();
            assert_eq!(list.version, version);
            assert_eq!(list.entries[0].media_time, u64::from(lead));
            assert_eq!(edit_starts(&dst).unwrap()[&1], lead);
            assert_eq!(trim(&dst, &dir.path().join("recut"), 0.0, 0.5).unwrap().seconds, 0.5);
        }
    }

    #[test]
    fn mp4_regression_short_aac_packet_ends_at_its_own_time() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording_with_audio(&src, 2, 0);
        let mut index = movie(&src).moov;
        let a = &mut index.traks[1];
        a.edts = None;
        a.tkhd.duration = 24;
        a.mdia.mdhd.duration = 1152;
        let rows = &mut a.mdia.minf.stbl.stts.entries;
        rows[0].sample_count = 1;
        rows.push(rows[0].clone());
        rows[1].sample_delta = 128;
        replace_index(&src, before_moov(&src), &index);
        // 1024 + 128 ticks at 48 kHz. The last packet ends at 24 ms.
        let (made, dst) = cut(&src, 0.0, 0.25).unwrap();
        assert!(made.sound);
        let mut r = movie(&dst);
        assert_eq!(r.read_sample(2, 2).unwrap().unwrap().duration, 128);
        assert_eq!(r.moov.traks[1].mdia.mdhd.duration, 1152);
        assert_eq!(r.moov.traks[1].tkhd.duration, 24);
        assert!(cut(&src, 0.023, 0.25).unwrap().0.sound);
        assert!(!cut(&src, 0.024, 0.25).unwrap().0.sound);
        assert!(!cut(&src, 0.025, 0.25).unwrap().0.sound);
        edits(&src, 0, 1000, &[], &[(22, 0, 1)]);
        let (_, dst) = cut(&src, 0.0, 0.25).unwrap();
        assert_eq!(movie(&dst).moov.traks[1].tkhd.duration, 22);
        assert!(!cut(&src, 0.022, 0.25).unwrap().0.sound);
    }

    #[test]
    fn mp4_regression_packets_and_entries_come_from_the_first_video_in_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let (src, other) = (dir.path().join("src"), dir.path().join("other"));
        still(&src, 64, 1000, 1000, false);
        still(&other, 96, 2000, 2000, false);
        let first = movie(&src).read_sample(1, 1).unwrap().unwrap().bytes;
        let second = movie(&other).read_sample(1, 1).unwrap().unwrap().bytes;
        assert_ne!(first, second);
        let mut index = movie(&src).moov;
        index.traks[0].tkhd.track_id = 2;
        index.mvhd.next_track_id = 3;
        // Only the second video has an edit. Its lead must stay with it.
        edits(&other, 0, 1000, &[(750, 500, 1)], &[]);
        let mut track = movie(&other).moov.traks.remove(0);
        let mut bytes = before_moov(&src);
        track.mdia.minf.stbl.co64.as_mut().unwrap().entries[0] = bytes.len() as u64 + 8;
        bytes.extend(crate::bx(b"mdat", &second));
        index.traks.push(track);
        replace_index(&src, bytes, &index);
        assert_eq!(movie(&src).read_sample(1, 1).unwrap().unwrap().bytes, second);
        for _ in 0..8 {
            let v = crate::read::Video::open(&src).unwrap();
            assert_eq!((v.timescale(), v.width), (1000, 64));
            let (_, dst) = cut(&src, 0.0, 0.5).unwrap();
            let mut r = movie(&dst);
            assert_eq!((r.tracks()[&1].timescale(), r.tracks()[&1].width()), (1000, 64));
            assert_eq!(r.read_sample(1, 1).unwrap().unwrap().bytes, first);
        }
        assert_eq!(edit_starts(&src).unwrap().get(&1).copied().unwrap_or(0), 0);
    }

    #[test]
    fn mp4_regression_dimensions_follow_the_first_retained_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (src, first, second) = (dir.path().join("src"), dir.path().join("first"), dir.path().join("second"));
        still(&first, 64, 1000, 1000, false);
        still(&second, 96, 1000, 1000, false);
        let mut mp4 = Mp4::copying(&src, 64, 48, 1000, video_entry(&first).unwrap()).unwrap();
        let packet = |path: &Path| movie(path).read_sample(1, 1).unwrap().unwrap().bytes;
        mp4.add_sample(&packet(&first), true, 1000).unwrap();
        mp4.next_entry(video_entry(&second).unwrap()).unwrap();
        mp4.add_sample(&packet(&second), true, 1000).unwrap();
        mp4.add_sample(&packet(&second), true, 1000).unwrap();
        mp4.finish().unwrap();
        let (_, dst) = cut(&src, 2.0, 2.75).unwrap();
        assert_eq!(packet(&dst), packet(&second));
        let out = movie(&dst).moov.traks.remove(0);
        assert_eq!(out.tkhd.width.value(), 96);
        assert_eq!(out.mdia.minf.stbl.stsd.avc1.unwrap().width, 96);
        // The later entry needs both a supported codec and its configuration.
        let original = std::fs::read(&src).unwrap();
        for kind in [b"avc1", b"avcC"] {
            let mut bytes = original.clone();
            let start = bytes.windows(4).rposition(|w| w == kind).unwrap();
            bytes[start..start + 4].copy_from_slice(b"free");
            std::fs::write(&src, bytes).unwrap();
            assert!(cut(&src, 2.0, 2.75).is_err());
        }
    }

    #[test]
    fn mp4_regression_description_indices_are_one_based() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        for i in [0, 1] {
            recording(&src, true);
            let mut index = movie(&src).moov;
            index.traks[i].mdia.minf.stbl.stsc.entries[0].sample_description_index = 0;
            replace_index(&src, before_moov(&src), &index);
            assert!(cut(&src, 0.0, 1.0).is_err());
            if i == 0 {
                assert!(crate::read::Video::open(&src).is_err());
            }
        }
    }

    #[test]
    fn mp4_regression_renaming_over_the_source_keeps_its_mark_and_pictures() {
        let dir = tempfile::tempdir().unwrap();
        let (src, other, dst) = (dir.path().join("src"), dir.path().join("other"), dir.path().join("dst"));
        still(&src, 64, 1000, 1000, true);
        still(&other, 96, 1000, 1000, false);
        let video = crate::read::Video::open(&src).unwrap();
        let cancel = AtomicBool::new(false);
        trim_with(&src, 0.0, 1.0, &cancel, |w, h, scale, entry| {
            std::fs::rename(&other, &src).unwrap();
            Mp4::copying(&dst, w, h, scale, entry)
        })
        .unwrap();
        assert_eq!(movie(&dst).tracks()[&1].width(), 64);
        assert!(crate::made_by_olo(&dst));
        std::fs::remove_file(src).unwrap();
        let mut pictures = 0;
        video
            .each_picture(&cancel, &mut |_, _, _| {
                pictures += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(pictures, 1);
    }

    /// Replace the recording's final moov box. Each edit gives the duration
    /// on the movie clock, the start on its track's clock and the rate.
    fn edits(src: &Path, version: u8, movie_scale: u32, video: &[(u64, i64, u16)], audio: &[(u64, i64, u16)]) {
        let mut index = movie(src).moov;
        index.mvhd.timescale = movie_scale;
        for (track, rows) in index.traks.iter_mut().zip([video, audio]) {
            if rows.is_empty() {
                track.edts = None;
                continue;
            }
            track.tkhd.duration = rows.iter().map(|e| e.0).sum();
            let list = track.edts.get_or_insert_default().elst.get_or_insert_default();
            list.version = version;
            list.entries.resize_with(rows.len(), Default::default);
            for (e, &(duration, start, rate)) in list.entries.iter_mut().zip(rows) {
                e.segment_duration = duration;
                e.media_time = start as u64;
                e.media_rate = rate;
            }
        }
        index.mvhd.duration = index.traks.iter().map(|t| t.tkhd.duration).max().unwrap();
        replace_index(src, before_moov(src), &index);
    }

    #[test]
    fn trim_regression_edit_skips_empty_movie_time_before_video() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording(&src, false);
        for (version, scale, rows) in [(0, 1000, &[(500, -1, 1), (4000, 0, 1)][..]), (1, 60_000, &[(12_000, -1, 1), (18_000, -1, 1), (240_000, 0, 1)][..])] {
            edits(&src, version, scale, rows, &[]);
            assert!(cut(&src, 0.1, 0.5).is_err());
            let (made, dst) = cut(&src, 1.0, 2.0).unwrap();
            assert_eq!(made.seconds, 1.0);
            assert_eq!(edit_starts(&dst).unwrap()[&1], 500);
            assert_eq!(mp4::read_mp4(File::open(dst).unwrap()).unwrap().tracks()[&1].trak.mdia.mdhd.duration, 1500);
            assert_eq!(cut(&src, 0.0, 1.0).unwrap().0.seconds, 0.5);
        }
    }

    #[test]
    fn trim_regression_edit_clips_video_and_audio_before_hidden_samples() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording(&src, true);
        for version in [0, 1] {
            edits(&src, version, 1000, &[(2000, 1000, 1)], &[(4000, 1024, 1)]);
            let (made, dst) = cut(&src, 1.0, 3.0).unwrap();
            assert_eq!(made.seconds, 1.0);
            let mut copy = mp4::read_mp4(File::open(dst).unwrap()).unwrap();
            let mut original = mp4::read_mp4(File::open(&src).unwrap()).unwrap();
            let last = copy.read_sample(1, copy.sample_count(1).unwrap()).unwrap().unwrap();
            assert_eq!(last.bytes, original.read_sample(1, 3).unwrap().unwrap().bytes);
            let last = copy.read_sample(2, copy.sample_count(2).unwrap()).unwrap().unwrap();
            assert_eq!(last.bytes[..], 94u32.to_be_bytes());
        }
    }

    #[test]
    fn trim_regression_edit_uses_the_audio_tracks_own_window() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording(&src, true);
        for version in [0, 1] {
            edits(&src, version, 1000, &[(4000, 0, 1)], &[(500, -1, 1), (1000, 1024, 1)]);
            let (made, dst) = cut(&src, 1.0, 2.0).unwrap();
            assert!(made.sound);
            let mut copy = mp4::read_mp4(File::open(dst).unwrap()).unwrap();
            // Audible time 0.5..1.0 s in the audio edit, plus its priming and one packet of overlap.
            assert_eq!(copy.read_sample(2, 1).unwrap().unwrap().bytes[..], 23u32.to_be_bytes());
            assert_eq!(copy.read_sample(2, copy.sample_count(2).unwrap()).unwrap().unwrap().bytes[..], 47u32.to_be_bytes());
            assert!(!cut(&src, 0.0, 0.5).unwrap().0.sound);
            assert!(!cut(&src, 1.5, 2.0).unwrap().0.sound);
        }
    }

    #[test]
    fn trim_regression_edit_never_moves_delayed_sound_earlier() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording(&src, true);
        let audio = [(500, -1, 1), (3500, 1024, 1)];
        edits(&src, 0, 1000, &[(4000, 0, 1)], &audio);
        assert!(cut(&src, 0.0, 1.0).is_err());
        // If both tracks start late, the same half second comes off both.
        edits(&src, 0, 1000, &[(500, -1, 1), (3500, 0, 1)], &audio);
        let (made, dst) = cut(&src, 0.0, 1.0).unwrap();
        assert_eq!(made.seconds, 0.5);
        let mut copy = mp4::read_mp4(File::open(dst).unwrap()).unwrap();
        assert_eq!(copy.read_sample(2, 1).unwrap().unwrap().bytes[..], 0u32.to_be_bytes());
        assert_eq!(copy.read_sample(2, copy.sample_count(2).unwrap()).unwrap().unwrap().bytes[..], 24u32.to_be_bytes());
    }

    #[test]
    fn trim_regression_edit_refuses_a_cut_entirely_past_the_movie() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording(&src, false);
        edits(&src, 0, 1000, &[(2000, 1000, 1)], &[]);
        assert!(cut(&src, 2.1, 2.8).is_err());
    }

    #[test]
    fn trim_regression_edit_refuses_unsupported_lists_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording(&src, true);
        for rows in [&[(1000, 0, 1), (1000, 2000, 1)][..], &[(2000, 0, 2)], &[(2000, -1, 1)], &[(2000, -2, 1)]] {
            edits(&src, 0, 1000, rows, &[]);
            assert!(cut(&src, 0.0, 1.0).is_err());
            edits(&src, 1, 1000, &[(4000, 0, 1)], rows);
            assert!(cut(&src, 0.0, 1.0).is_err());
        }
    }

    #[test]
    fn trim_regression_edit_omits_audio_when_only_decoder_overlap_remains() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        recording_with_audio(&src, 48, 0);
        edits(&src, 0, 1000, &[], &[]);
        assert!(cut(&src, 1.023, 2.0).unwrap().0.sound);
        let (made, dst) = cut(&src, 1.024, 2.0).unwrap();
        assert!(!made.sound);
        assert_eq!(mp4::read_mp4(File::open(dst).unwrap()).unwrap().tracks().len(), 1);
    }

    #[test]
    fn trim_regression_preroll_alone_is_not_a_clip() {
        rejected_ranges(false, &[(5.0, 6.0), (4.0, 5.0), (3.0001, 3.0002)]);
    }

    #[test]
    fn trim_regression_checks_bounds_before_writing_or_adding_audio_delay() {
        let ranges = [(0.0, f64::INFINITY), (0.0, f64::MAX), (f64::NAN, 1.0), (0.0, f64::NAN), (f64::NEG_INFINITY, 1.0)];
        rejected_ranges(true, &ranges);
        rejected_ranges(false, &ranges);
        // Fits a 1000 Hz video clock but overflows the 48 kHz audio clock.
        rejected_ranges(true, &[(0.0, 1e16)]);
    }

    #[test]
    fn refuses_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("saved.mp4");
        std::fs::write(&dst, b"earlier copy").unwrap();
        assert!(trim(&dir.path().join("missing"), &dst, 3.0, 1.0).is_err());
        assert_eq!(std::fs::read(dst).unwrap(), b"earlier copy");
    }
}
