//! Check ISO-BMFF sample tables before opening the seekable reader and
//! reorder the index only for a non-seekable fallback decoder.

/// One box of an ISO-BMFF (MP4/M4A) file: where it lies and how long its
/// header is.
#[derive(Clone, Copy)]
struct BoxRef {
    start: usize,
    end: usize,
    header: usize,
    kind: [u8; 4],
}

/// Read just the next box. A fragmented upload has a moof/mdat pair for
/// every fragment, so the top level must not need a list or a count limit.
fn box_at(data: &[u8], pos: usize, end: usize) -> Option<BoxRef> {
    let left = end.checked_sub(pos)?;
    if left < 8 {
        return None;
    }
    let kind = data.get(pos + 4..pos + 8)?.try_into().ok()?;
    let (size, header) = match word(data, pos)? {
        0 => (left, 8),
        1 => {
            let big = u64::from_be_bytes(data.get(pos + 8..pos + 16)?.try_into().ok()?);
            (usize::try_from(big).ok()?, 16)
        }
        n => (n, 8),
    };
    if size < header || size > left {
        return None;
    }
    Some(BoxRef {
        start: pos,
        end: pos + size,
        header,
        kind,
    })
}

/// Bounded sibling lists inside a track, fragment or metadata box.
fn parse_boxes(data: &[u8], mut pos: usize, end: usize) -> Option<Vec<BoxRef>> {
    let mut out = Vec::new();
    while pos < end {
        if out.len() >= 4096 {
            return None;
        }
        let b = box_at(data, pos, end)?;
        pos = b.end;
        out.push(b);
    }
    Some(out)
}

/// Boxes that lead from `moov` to the chunk offset tables.
const TABLE_PATH: [[u8; 4]; 4] = [*b"trak", *b"mdia", *b"minf", *b"stbl"];

#[derive(Debug, Default)]
pub(super) struct Index {
    // Symphonia uses the zero-based trak position; ffmpeg can select the
    // same track by its tkhd ID. Keep non-audio positions in the list.
    tracks: Vec<Option<AudioTrack>>,
    pub needs_fallback: bool,
}

#[derive(Debug)]
struct AudioTrack {
    id: u32,
    flags: u8,
}

impl Index {
    pub fn audio_track<'a>(
        &self,
        tracks: &'a [symphonia::core::formats::Track],
    ) -> Option<(&'a symphonia::core::formats::Track, u32)> {
        self.tracks
            .iter()
            .zip(tracks)
            .filter_map(|(audio, track)| Some((audio.as_ref()?, track)))
            .min_by_key(|(audio, track)| {
                let supported = symphonia::default::get_codecs()
                    .get_codec(track.codec_params.codec)
                    .is_some();
                // Prefer enabled tracks participating in the movie. Keep
                // file order for equal priorities or no enabled track.
                let priority = match audio.flags & 3 {
                    3 => 0,
                    1 => 1,
                    _ => 2,
                };
                (priority, !supported)
            })
            .map(|(audio, track)| (track, audio.id))
    }
}

/// Do not let a table reserve memory from an unchecked entry count before
/// any audio packets have gone through the sample budget.
pub(super) fn check_index(data: &[u8]) -> anyhow::Result<Index> {
    // Allow two tracks to share media data, but do not let the tables
    // repeatedly charge the same bytes to an unbounded number of packets.
    let mut limits = PacketLimits {
        bytes_left: data.len().saturating_mul(2),
        ..Default::default()
    };
    let mut movie_seen = false;
    let mut pos = 0;
    while pos < data.len() {
        let Some(b) = box_at(data, pos, data.len()) else {
            if pos == 0 {
                return Err(
                    anyhow::anyhow!(super::OtherFormat::default()).context("invalid MP4 container")
                );
            }
            return Err(super::Unsupported("invalid MP4 box".into()).into());
        };
        pos = b.end;
        let valid = match &b.kind {
            b"moov" => {
                // All readers and the edit list must refer to the same movie.
                if movie_seen {
                    return Err(super::Unsupported("multiple MP4 movie boxes".into()).into());
                }
                movie_seen = true;
                check_tables(data, b, &TABLE_PATH, &mut limits, Track::default())
                    .and_then(|_| check_tables(data, b, &[*b"mvex"], &mut limits, Track::default()))
            }
            b"moof" => {
                // The reader retains each fragment. Empty runs must not let
                // it accumulate fragments without advancing the media.
                limits.has_samples = false;
                check_tables(data, b, &[*b"traf"], &mut limits, Track::default())
                    .filter(|_| limits.has_samples)
            }
            _ => continue,
        };
        if valid.is_none() {
            return Err(super::Unsupported("invalid MP4 sample table".into()).into());
        }
    }
    if limits.trex_count != 0 && limits.trex_count != limits.index.tracks.len() {
        limits.index.needs_fallback = true;
    }
    Ok(limits.index)
}

fn word(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
}

#[derive(Clone, Copy, Default)]
struct Track {
    position: Option<usize>,
    video: bool,
    default_size: Option<usize>,
}

#[derive(Default)]
struct PacketLimits {
    tracks: std::collections::HashMap<usize, Track>,
    bytes_left: usize,
    trex_count: usize,
    index: Index,
    has_samples: bool,
}

impl PacketLimits {
    // A fragment default may be overridden by every run. Check its
    // plausibility now, but apply the native cap only when it is used.
    fn default_size(size: usize, file_len: usize) -> Option<usize> {
        (size <= file_len).then_some(size)
    }

    // Symphonia allocates even the video packets it later discards. Charge
    // explicit sizes here and inherited defaults only when a run uses them.
    fn check(&mut self, size: usize, count: usize, file_len: usize, track: Track) -> Option<()> {
        if size > file_len {
            return None;
        }
        self.bytes_left = self.bytes_left.checked_sub(size.checked_mul(count)?)?;
        let cap = if track.video { 8 << 20 } else { 1 << 20 };
        self.index.needs_fallback |= size > cap;
        Some(())
    }

    fn register(&mut self, body: &[u8]) -> Option<Track> {
        let track = Track {
            position: Some(self.index.tracks.len()),
            video: is_video(body),
            default_size: None,
        };
        // Fragments reference a track by tkhd ID, not by its position.
        let mut audio = None;
        if let Some(header) = child(body, b"tkhd", 0) {
            let id = word(header, if header.first() == Some(&1) { 20 } else { 12 })?;
            if self.tracks.insert(id, track).is_some() {
                return None;
            }
            if child(body, b"mdia", 0)
                .and_then(|mdia| child(mdia, b"hdlr", 0))
                .and_then(|handler| handler.get(8..12))
                == Some(b"soun")
            {
                audio = Some(AudioTrack {
                    id: id as u32,
                    flags: header[3],
                });
            }
        }
        self.index.tracks.push(audio);
        Some(track)
    }

    fn fragment(&mut self, body: &[u8], file_len: usize) -> Option<Track> {
        let Some(header) = child(body, b"tfhd", 0) else {
            return Some(Track::default());
        };
        if child(body, b"tfhd", 1).is_some() {
            return None;
        }
        let mut track = self
            .tracks
            .get(&word(header, 4)?)
            .copied()
            .unwrap_or_default();
        let flags = word(header, 0)?;
        if flags & 0x10 != 0 {
            // Skip base_data_offset (64 bits), description and duration.
            let at = 8 + 8 * (flags & 1) + 4 * (flags & 0x0a).count_ones() as usize;
            track.default_size = Some(Self::default_size(word(header, at)?, file_len)?);
        }
        Some(track)
    }
}

// A handler label alone must not grant an audio track the larger cap.
fn is_video(track: &[u8]) -> bool {
    let Some(mdia) = child(track, b"mdia", 0) else {
        return false;
    };
    if child(mdia, b"hdlr", 0).and_then(|h| h.get(8..12)) != Some(b"vide") {
        return false;
    }
    let Some(stsd) = child(mdia, b"minf", 0)
        .and_then(|m| child(m, b"stbl", 0))
        .and_then(|t| child(t, b"stsd", 0))
    else {
        return false;
    };
    word(stsd, 4) == Some(1)
        && box_at(stsd, 8, stsd.len()).is_some_and(|entry| {
            entry.end == stsd.len()
                && matches!(
                    &entry.kind,
                    b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"av01" | b"vp09" | b"mp4v"
                )
        })
}

fn check_run(body: &[u8], file_len: usize, limits: &mut PacketLimits, track: Track) -> Option<()> {
    let flags = word(body, 0)?;
    let count = word(body, 4)?;
    // data_offset and first_sample_flags precede the per-sample records.
    let start = 8 + 4 * (flags & 0x005).count_ones() as usize;
    let stride = 4 * (flags & 0xf00).count_ones() as usize;
    let entries = body.get(start..)?;
    if count > file_len || count.checked_mul(stride)? > entries.len() {
        return None;
    }
    limits.has_samples |= count > 0;
    if flags & 0x200 != 0 {
        let offset = if flags & 0x100 != 0 { 4 } else { 0 };
        for entry in entries.chunks_exact(stride).take(count) {
            limits.check(word(entry, offset)?, 1, file_len, track)?;
        }
    } else if count > 0 {
        let size = track.default_size.filter(|&s| s != 0)?;
        limits.check(size, count, file_len, track)?;
    }
    Some(())
}

fn check_tables(
    data: &[u8],
    parent: BoxRef,
    path: &[[u8; 4]],
    limits: &mut PacketLimits,
    track: Track,
) -> Option<()> {
    for b in parse_boxes(data, parent.start + parent.header, parent.end)? {
        let body = &data[b.start + b.header..b.end];
        if let Some((next, rest)) = path.split_first() {
            if b.kind == *next {
                let track = match &b.kind {
                    b"trak" => limits.register(body)?,
                    b"traf" => limits.fragment(body, data.len())?,
                    _ => track,
                };
                check_tables(data, b, rest, limits, track)?;
            }
            continue;
        }
        let (count, available) = match &b.kind {
            b"stsz" => {
                let size = word(body, 4)?;
                let count = word(body, 8)?;
                if let Some(available) = data.len().checked_div(size) {
                    limits.check(size, count, data.len(), track)?;
                    (count, available)
                } else {
                    let sizes = body.get(12..)?.get(..count.checked_mul(4)?)?;
                    for &entry in sizes.as_chunks::<4>().0 {
                        limits.check(u32::from_be_bytes(entry) as usize, 1, data.len(), track)?;
                    }
                    continue;
                }
            }
            b"trun" => {
                check_run(body, data.len(), limits, track)?;
                continue;
            }
            b"trex" => {
                let id = word(body, 4)?;
                let size = PacketLimits::default_size(word(body, 16)?, data.len())?;
                let track = limits.tracks.entry(id).or_default();
                // Symphonia 0.5 indexes metadata by trak order but reads
                // fragments by trex order. Never mix the two tracks.
                limits.index.needs_fallback |= track.position != Some(limits.trex_count);
                limits.trex_count += 1;
                if track.default_size.replace(size).is_some() {
                    return None;
                }
                continue;
            }
            b"stco" => (word(body, 4)?, (body.len() - 8) / 4),
            b"co64" | b"stts" | b"ctts" => (word(body, 4)?, (body.len() - 8) / 8),
            b"stsc" => (word(body, 4)?, (body.len() - 8) / 12),
            _ => continue,
        };
        if count > available {
            return None;
        }
    }
    Some(())
}

fn child<'a>(parent: &'a [u8], kind: &[u8; 4], index: usize) -> Option<&'a [u8]> {
    let mut pos = 0;
    let mut found = 0;
    while pos < parent.len() {
        let b = box_at(parent, pos, parent.len())?;
        pos = b.end;
        if &b.kind == kind {
            if found == index {
                return Some(&parent[b.start + b.header..b.end]);
            }
            found += 1;
        }
    }
    None
}

/// The selected track's playable interval (skip, length), in decoded frames.
/// Symphonia numbers tracks by their position in moov, starting at zero.
pub(super) fn playback(data: &[u8], track: u32, rate: u32) -> Option<(u64, u64)> {
    let moov = child(data, b"moov", 0)?;
    let trak = child(moov, b"trak", track as usize)?;
    let window = edit(moov, trak, rate).or_else(|| itunes(moov))?;
    // Do not decode an unbounded leading edit outside the caller's budget.
    (window.0 <= u64::from(rate) && window.1 > 0).then_some(window)
}

fn timescale(header: &[u8]) -> Option<u64> {
    match header.first()? {
        0 => Some(word(header, 12)? as u64),
        1 => Some(word(header, 20)? as u64),
        _ => None,
    }
}

fn edit(moov: &[u8], trak: &[u8], rate: u32) -> Option<(u64, u64)> {
    let list = child(child(trak, b"edts", 0)?, b"elst", 0)?;
    // A single, normal-speed edit describes the encoder priming and end
    // padding. Multiple edits would require splicing the timeline.
    if word(list, 4)? != 1 {
        return None;
    }
    let (duration, start, speed) = match list[0] {
        0 => (
            word(list, 8)? as u64,
            word(list, 12)? as u64,
            word(list, 16)?,
        ),
        1 => (
            u64::from_be_bytes(list.get(8..16)?.try_into().ok()?),
            u64::from_be_bytes(list.get(16..24)?.try_into().ok()?),
            word(list, 24)?,
        ),
        _ => return None,
    };
    if speed != 1 << 16 || duration == 0 {
        return None;
    }
    // media_time uses the track clock; segment_duration uses the movie clock.
    let movie = timescale(child(moov, b"mvhd", 0)?)?;
    let media = timescale(child(child(trak, b"mdia", 0)?, b"mdhd", 0)?)?;
    let frames = |ticks: u64, scale| ticks.checked_mul(u64::from(rate))?.checked_div(scale);
    Some((frames(start, media)?, frames(duration, movie)?))
}

fn itunes(moov: &[u8]) -> Option<(u64, u64)> {
    let meta = child(child(moov, b"udta", 0)?, b"meta", 0)?;
    let tags = child(meta.get(4..)?, b"ilst", 0)?;
    for tag in parse_boxes(tags, 0, tags.len())? {
        if &tag.kind != b"----" {
            continue;
        }
        let fields = &tags[tag.start + tag.header..tag.end];
        if child(fields, b"name", 0)?.get(4..)? != b"iTunSMPB" {
            continue;
        }
        // Reserved, priming, padding, original frame count, ... (hex).
        let text = std::str::from_utf8(child(fields, b"data", 0)?.get(8..)?).ok()?;
        let mut words = text.split_ascii_whitespace();
        let skip = u64::from_str_radix(words.nth(1)?, 16).ok()?;
        let len = u64::from_str_radix(words.nth(1)?, 16).ok()?;
        return Some((skip, len));
    }
    None
}

/// Applies `map` to every entry of the `stco`/`co64` tables below
/// `buf[start..end]`, which holds the children of the box at `depth`
/// of [`TABLE_PATH`]. `None` on malformed structure or a failing `map`.
fn patch_tables(
    buf: &mut [u8],
    start: usize,
    end: usize,
    depth: usize,
    map: &impl Fn(u64) -> Option<u64>,
) -> Option<()> {
    for b in parse_boxes(buf, start, end)? {
        let (s, e) = (b.start + b.header, b.end);
        if depth < TABLE_PATH.len() {
            if b.kind == TABLE_PATH[depth] {
                patch_tables(buf, s, e, depth + 1, map)?;
            }
            continue;
        }
        let width = match &b.kind {
            b"stco" => 4,
            b"co64" => 8,
            _ => continue,
        };
        // version and flags, entry count, then the entries
        if e - s < 8 {
            return None;
        }
        let count = u32::from_be_bytes(buf[s + 4..s + 8].try_into().ok()?) as usize;
        if (e - s - 8) / width < count {
            return None;
        }
        for i in 0..count {
            let at = s + 8 + i * width;
            if width == 4 {
                let old = u32::from_be_bytes(buf[at..at + 4].try_into().ok()?);
                let new = u32::try_from(map(old as u64)?).ok()?;
                buf[at..at + 4].copy_from_slice(&new.to_be_bytes());
            } else {
                let old = u64::from_be_bytes(buf[at..at + 8].try_into().ok()?);
                buf[at..at + 8].copy_from_slice(&map(old)?.to_be_bytes());
            }
        }
    }
    Some(())
}

/// Moves a trailing `moov` box in front of the media data.
///
/// The M4A files the iPhone writes have their index (`moov`) after the audio
/// (`mdat`). ffmpeg's mov demuxer must seek back to the index, which a pipe
/// cannot do, so it gives up with "partial file". The upload may not touch
/// disk, so the file is reordered in memory instead: `ftyp`, `moov`, then
/// the remaining boxes as they were. The media data moves back by the size
/// of `moov`, so every chunk offset in the index is corrected.
///
/// Anything that is not such a file, or that looks malformed, is returned
/// unchanged; the input is untrusted.
pub fn faststart(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    match try_faststart(bytes) {
        Some(v) => std::borrow::Cow::Owned(v),
        None => std::borrow::Cow::Borrowed(bytes),
    }
}

fn try_faststart(bytes: &[u8]) -> Option<Vec<u8>> {
    let ftyp = box_at(bytes, 0, bytes.len())?;
    if &ftyp.kind != b"ftyp" {
        return None;
    }
    let mut pos = ftyp.end;
    let mut media = false;
    let mut index = None;
    while pos < bytes.len() {
        let b = box_at(bytes, pos, bytes.len())?;
        pos = b.end;
        match &b.kind {
            b"mdat" => media = true,
            b"moov" if !media || index.is_some() => return None,
            b"moov" => index = Some(b),
            b"moof" => return None,
            _ => {}
        }
    }
    let moov = index?;
    let mut index = bytes[moov.start + moov.header..moov.end].to_vec();
    // the header is written again with an explicit size and its old width,
    // so the box keeps its length and whatever followed it stays in place
    let header = moov.header;
    let moov_len = header + index.len();
    let moved_from = ftyp.end as u64;
    let moved_to = moov.start as u64;
    // what lay between `ftyp` and the old `moov` now follows the new one
    let map = |off: u64| {
        if (moved_from..moved_to).contains(&off) {
            off.checked_add(moov_len as u64)
        } else if off >= moov.end as u64 {
            Some(off)
        } else {
            None
        }
    };
    let len = index.len();
    patch_tables(&mut index, 0, len, 0, &map)?;

    let mut out = Vec::with_capacity(bytes.len() + 8);
    out.extend_from_slice(&bytes[..ftyp.end]);
    if header == 8 {
        out.extend_from_slice(&(moov_len as u32).to_be_bytes());
        out.extend_from_slice(b"moov");
    } else {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(b"moov");
        out.extend_from_slice(&(moov_len as u64).to_be_bytes());
    }
    out.extend_from_slice(&index);
    out.extend_from_slice(&bytes[ftyp.end..moov.start]);
    out.extend_from_slice(&bytes[moov.end..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(payload);
        b
    }

    const CHUNKS: [&[u8]; 3] = [b"first-chunk", b"second", b"third-and-last-chunk"];

    /// ftyp, free, mdat, moov(trak > mdia > minf > stbl > stco|co64) with
    /// the offsets of `CHUNKS` inside mdat.
    fn moov_at_end(co64: bool) -> Vec<u8> {
        let mut file = mp4_box(b"ftyp", b"M4A \0\0\0\0M4A mp42isom");
        file.extend(mp4_box(b"free", &[0; 40]));
        let data = CHUNKS.concat();
        let mdat_payload = file.len() + 8;
        file.extend(mp4_box(b"mdat", &data));
        let mut table = vec![0, 0, 0, 0];
        table.extend((CHUNKS.len() as u32).to_be_bytes());
        let mut at = mdat_payload as u64;
        for c in CHUNKS {
            if co64 {
                table.extend(at.to_be_bytes());
            } else {
                table.extend((at as u32).to_be_bytes());
            }
            at += c.len() as u64;
        }
        let tables = mp4_box(if co64 { b"co64" } else { b"stco" }, &table);
        let stbl = mp4_box(b"stbl", &tables);
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &minf);
        let trak = mp4_box(b"trak", &mdia);
        let mut moov = mp4_box(b"mvhd", &[0; 100]);
        moov.extend(trak);
        file.extend(mp4_box(b"moov", &moov));
        file
    }

    #[test]
    fn sample_table_counts_must_fit_the_box_before_decoding() {
        for (kind, width) in [
            (b"stsz", 4),
            (b"stco", 4),
            (b"co64", 8),
            (b"stts", 8),
            (b"stsc", 12),
        ] {
            let mut body = vec![0; if kind == b"stsz" { 8 } else { 4 }];
            body.extend(1u32.to_be_bytes());
            body.extend(vec![0; width]);
            let file = |body: &[u8]| {
                let mut index = mp4_box(kind, body);
                for parent in TABLE_PATH.iter().rev() {
                    index = mp4_box(parent, &index);
                }
                mp4_box(b"moov", &index)
            };
            assert!(check_index(&file(&body)).is_ok());
            body.pop();
            let err = check_index(&file(&body)).unwrap_err();
            assert!(err.is::<crate::Unsupported>());
            assert!(!err.is::<crate::OtherFormat>());
        }
    }

    #[test]
    fn reject_oversized_packets_in_index_and_fragment_defaults() {
        let mut file = include_bytes!("../tests/data/tone-tail.m4a").to_vec();
        let stsz = file.windows(4).position(|w| w == b"stsz").unwrap();
        let second = stsz + 20;
        file[second..second + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(check_index(&file).unwrap_err().is::<crate::Unsupported>());

        for (outer, parent, kind, words) in [
            (
                b"moof",
                b"traf",
                b"trun",
                vec![0x305u32, 2, 0, 0, 1024, 8, 1024, 8],
            ),
            (b"moof", b"traf", b"tfhd", vec![0x1b, 1, 0, 0, 1, 1024, 8]),
            (b"moov", b"mvex", b"trex", vec![0, 1, 1, 1024, 8]),
        ] {
            let mut body: Vec<_> = words.into_iter().flat_map(u32::to_be_bytes).collect();
            let fragment = |body: &[u8]| {
                let mut boxes = mp4_box(kind, body);
                if kind == b"tfhd" {
                    boxes.extend(mp4_box(b"trun", &1u64.to_be_bytes()));
                }
                mp4_box(outer, &mp4_box(parent, &boxes))
            };
            check_index(&fragment(&body)).unwrap();
            let last = body.len() - 4;
            body[last..].copy_from_slice(&u32::MAX.to_be_bytes());
            assert!(
                check_index(&fragment(&body))
                    .unwrap_err()
                    .is::<crate::Unsupported>()
            );
        }
    }

    #[test]
    fn itunes_priming_and_original_length_without_an_edit() {
        let name = mp4_box(b"name", b"\0\0\0\0iTunSMPB");
        let data = mp4_box(
            b"data",
            b"\0\0\0\x01\0\0\0\0 00000000 00000840 00000100 000000000000BB80",
        );
        let tag = mp4_box(b"----", &[name, data].concat());
        let meta = mp4_box(b"meta", &[vec![0; 4], mp4_box(b"ilst", &tag)].concat());
        let moov = mp4_box(
            b"moov",
            &[mp4_box(b"trak", &[]), mp4_box(b"udta", &meta)].concat(),
        );
        assert_eq!(playback(&moov, 0, 48_000), Some((2112, 48_000)));
    }

    #[test]
    fn reject_ambiguous_tracks_and_reused_media_before_fallback() {
        let file = include_bytes!("../tests/data/frame-1080p.mp4");
        let mut duplicate = file.to_vec();
        let second = file.windows(4).rposition(|w| w == b"tkhd").unwrap() + 16;
        duplicate[second..second + 4].copy_from_slice(&1u32.to_be_bytes());
        assert!(
            check_index(&duplicate)
                .unwrap_err()
                .is::<crate::Unsupported>()
        );
        let mut reused = file.to_vec();
        let stsz = file.windows(4).rposition(|w| w == b"stsz").unwrap();
        for i in 0..3 {
            let off = stsz + 16 + i * 4;
            reused[off..off + 4].copy_from_slice(&(file.len() as u32).to_be_bytes());
        }
        assert!(check_index(&reused).unwrap_err().is::<crate::Unsupported>());
        let mut inherited = include_bytes!("../tests/data/fragmented.mp4").to_vec();
        let tfhd = inherited.windows(4).position(|w| w == b"tfhd").unwrap();
        let trun = inherited.windows(4).position(|w| w == b"trun").unwrap();
        inherited[tfhd + 16..tfhd + 20].copy_from_slice(&1000u32.to_be_bytes());
        inherited[trun + 8..trun + 12].copy_from_slice(&3u32.to_be_bytes());
        assert!(
            check_index(&inherited)
                .unwrap_err()
                .is::<crate::Unsupported>()
        );
    }

    #[test]
    fn empty_fragments_are_not_passed_to_the_reader() {
        let empty_run = mp4_box(b"trun", &[0; 8]);
        let empty = mp4_box(b"moof", &mp4_box(b"traf", &empty_run));
        assert!(check_index(&empty).unwrap_err().is::<crate::Unsupported>());
    }

    #[test]
    fn only_video_fragments_get_the_larger_packet_limit() {
        let mut bytes = include_bytes!("../tests/data/frame-1080p.mp4").to_vec();
        bytes.extend(mp4_box(b"free", &vec![0; 2 << 20]));
        // Both tracks use the same per-sample size; only the video track
        // (ID 1) can use it without falling back to another reader.
        for id in [1u32, 2] {
            let header = mp4_box(b"tfhd", &u64::from(id).to_be_bytes());
            let run: Vec<_> = [0x200u32, 1, 2 << 20]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect();
            let fragment = mp4_box(
                b"moof",
                &mp4_box(b"traf", &[header, mp4_box(b"trun", &run)].concat()),
            );
            let mut file = [bytes.as_slice(), &fragment].concat();
            let result = check_index(&file);
            if id == 1 {
                assert!(!result.unwrap().needs_fallback);
                let stsd = file.windows(4).position(|w| w == b"stsd").unwrap();
                assert_eq!(&file[stsd + 16..stsd + 20], b"avc1");
                file[stsd + 16..stsd + 20].copy_from_slice(b"mp4a");
                assert!(check_index(&file).unwrap().needs_fallback);
            } else {
                assert!(result.unwrap().needs_fallback);
            }
        }
    }

    #[test]
    fn a_zero_count_does_not_exempt_constant_stsz_from_the_packet_cap() {
        let mut bytes = include_bytes!("../tests/data/fragmented.mp4").to_vec();
        let stsz = bytes.windows(4).position(|w| w == b"stsz").unwrap();
        assert_eq!(word(&bytes, stsz + 12), Some(0));
        bytes.extend(mp4_box(b"free", &vec![0; 1 << 20]));
        bytes[stsz + 8..stsz + 12].copy_from_slice(&((1u32 << 20) + 1).to_be_bytes());
        assert!(check_index(&bytes).unwrap().needs_fallback);
    }

    #[test]
    fn two_movie_headers_cannot_disagree_on_the_default_audio() {
        let mut bytes = include_bytes!("../tests/data/default-second.mp4").to_vec();
        let mut movie = child(&bytes, b"moov", 0).unwrap().to_vec();
        // Keep all IDs distinct so duplicate-track checks cannot mask this error.
        let headers: Vec<_> = movie
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == b"tkhd").then_some(i))
            .collect();
        assert_eq!(headers.len(), 3);
        for (i, header) in headers.into_iter().enumerate() {
            movie[header + 16..header + 20].copy_from_slice(&(10 + i as u32).to_be_bytes());
        }
        bytes.extend(mp4_box(b"moov", &movie));
        let err = crate::decode(&bytes, None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::Unsupported>().unwrap().0,
            "multiple MP4 movie boxes"
        );
    }

    #[test]
    fn unused_fragment_defaults_never_force_a_fallback() {
        let seed = include_bytes!("../tests/data/fragmented.mp4");
        let expected = crate::decode(seed, None).unwrap();
        let mut bytes = seed.to_vec();
        let at = |kind: &[u8]| seed.windows(4).position(|k| k == kind).unwrap();
        // Make the first run explicit, so neither its tfhd nor the movie's
        // trex supplies a size. All later fragments have their own defaults.
        for kind in [b"moof", b"traf", b"trun"] {
            let pos = at(kind) - 4;
            let size = word(seed, pos).unwrap() as u32 + 4;
            bytes[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
        }
        let run = at(b"trun");
        bytes[run + 4..run + 8].copy_from_slice(&0x201u32.to_be_bytes());
        let offset = word(seed, run + 12).unwrap() as u32 + 4;
        bytes[run + 12..run + 16].copy_from_slice(&offset.to_be_bytes());
        let tfhd = at(b"tfhd") + 16;
        bytes.splice(run + 16..run + 16, seed[tfhd..tfhd + 4].iter().copied());
        let large = (1u32 << 20) + 1;
        bytes.extend(mp4_box(b"free", &vec![0; large as usize]));
        for pos in [at(b"trex") + 20, tfhd] {
            bytes[pos..pos + 4].copy_from_slice(&large.to_be_bytes());
            assert!(!check_index(&bytes).unwrap().needs_fallback);
            assert_eq!(crate::decode(&bytes, None).unwrap(), expected);
            bytes[pos..pos + 4].copy_from_slice(&u32::MAX.to_be_bytes());
            assert!(check_index(&bytes).unwrap_err().is::<crate::Unsupported>());
            bytes[pos..pos + 4].copy_from_slice(&large.to_be_bytes());
        }
    }

    #[test]
    fn thousands_of_fragments_decode_and_the_last_one_is_still_checked() {
        // Repeat one silent 1024-frame AAC fragment from a frag_every_frame
        // file. The data offset is relative to each moof (default-base-is-moof).
        let seed = include_bytes!("../tests/data/fragmented.mp4");
        let starts: Vec<_> = parse_boxes(seed, 0, seed.len())
            .unwrap()
            .into_iter()
            .filter(|b| &b.kind == b"moof")
            .map(|b| b.start)
            .collect();
        let mut bytes = seed[..starts[1]].to_vec();
        let mut fragment = seed[starts[1]..starts[2]].to_vec();
        let at = |kind: &[u8]| fragment.windows(4).position(|k| k == kind).unwrap();
        let sequence = at(b"mfhd") + 8;
        let timestamp = at(b"tfdt") + 8;
        let size = at(b"tfhd") + 16;
        for i in 1..2111u32 {
            fragment[sequence..sequence + 4].copy_from_slice(&(i + 1).to_be_bytes());
            fragment[timestamp..timestamp + 8]
                .copy_from_slice(&(u64::from(i) * 1024).to_be_bytes());
            bytes.extend_from_slice(&fragment);
        }
        let samples = crate::decode(&bytes, None).unwrap();
        assert_eq!(samples.len(), 720_554);
        let last = bytes.len() - fragment.len() + size;
        bytes[last..last + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        let err = check_index(&bytes).unwrap_err();
        assert!(err.is::<crate::Unsupported>() && !err.is::<crate::OtherFormat>());
    }

    fn kinds(bytes: &[u8]) -> Vec<[u8; 4]> {
        parse_boxes(bytes, 0, bytes.len())
            .unwrap()
            .iter()
            .map(|b| b.kind)
            .collect()
    }

    /// The chunk offsets in the table of the file's single track.
    fn chunk_offsets(bytes: &[u8]) -> Vec<u64> {
        let mut at = (0, bytes.len());
        for kind in [b"moov", b"trak", b"mdia", b"minf", b"stbl"] {
            let b = parse_boxes(bytes, at.0, at.1)
                .unwrap()
                .into_iter()
                .find(|b| &b.kind == kind)
                .unwrap();
            at = (b.start + b.header, b.end);
        }
        let t = parse_boxes(bytes, at.0, at.1).unwrap()[0];
        let body = &bytes[t.start + t.header + 8..t.end];
        let w = if &t.kind == b"co64" { 8 } else { 4 };
        body.chunks(w)
            .map(|c| c.iter().fold(0u64, |a, x| a << 8 | *x as u64))
            .collect()
    }

    #[test]
    fn faststart_moves_moov_and_patches_chunk_offsets() {
        for co64 in [false, true] {
            let src = moov_at_end(co64);
            assert_eq!(kinds(&src), [*b"ftyp", *b"free", *b"mdat", *b"moov"]);
            let out = faststart(&src);
            assert!(matches!(out, std::borrow::Cow::Owned(_)));
            assert_eq!(kinds(&out), [*b"ftyp", *b"moov", *b"free", *b"mdat"]);
            assert_eq!(out.len(), src.len());
            let offs = chunk_offsets(&out);
            assert_eq!(offs.len(), CHUNKS.len());
            for (o, c) in offs.iter().zip(CHUNKS) {
                assert_eq!(&out[*o as usize..*o as usize + c.len()], c, "co64={co64}");
            }
        }
    }

    /// A `moov` with a 64-bit header and media data after it: the data in
    /// front of `moov` moves, the data behind it stays where it was.
    #[test]
    fn faststart_keeps_data_after_a_wide_moov_in_place() {
        let mut file = mp4_box(b"ftyp", b"M4A \0\0\0\0M4A mp42isom");
        let head = file.len() as u64 + 8;
        file.extend(mp4_box(b"mdat", CHUNKS[0]));
        // the tail chunk's offset depends on the moov length, fixed below
        let mut table = vec![0, 0, 0, 0, 0, 0, 0, 2];
        table.extend((head as u32).to_be_bytes());
        table.extend(0u32.to_be_bytes());
        let stbl = mp4_box(b"stbl", &mp4_box(b"stco", &table));
        let trak = mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"minf", &stbl)));
        let mut moov = 1u32.to_be_bytes().to_vec();
        moov.extend_from_slice(b"moov");
        moov.extend(((trak.len() + 16) as u64).to_be_bytes());
        moov.extend(trak);
        let tail = (file.len() + moov.len() + 8) as u32;
        let slot = moov.len() - 4;
        moov[slot..].copy_from_slice(&tail.to_be_bytes());
        file.extend(moov);
        file.extend(mp4_box(b"mdat", CHUNKS[2]));

        let out = faststart(&file);
        assert!(matches!(out, std::borrow::Cow::Owned(_)));
        assert_eq!(kinds(&out), [*b"ftyp", *b"moov", *b"mdat", *b"mdat"]);
        assert_eq!(out.len(), file.len());
        let offs = chunk_offsets(&out);
        for (o, c) in offs.iter().zip([CHUNKS[0], CHUNKS[2]]) {
            assert_eq!(&out[*o as usize..*o as usize + c.len()], c);
        }
    }

    #[test]
    fn faststart_leaves_other_input_alone() {
        let src = moov_at_end(false);
        let fast = faststart(&src).into_owned();
        // index already first
        assert!(matches!(faststart(&fast), std::borrow::Cow::Borrowed(_)));
        // truncated, in every position
        for cut in [1, 7, 12, 40, src.len() - 1] {
            let t = &src[..cut];
            assert!(
                matches!(faststart(t), std::borrow::Cow::Borrowed(_)),
                "cut {cut}"
            );
        }
        // box smaller than its own header, box longer than the file
        let mut bad = src.clone();
        bad[0..4].copy_from_slice(&4u32.to_be_bytes());
        assert!(matches!(faststart(&bad), std::borrow::Cow::Borrowed(_)));
        let mut bad = src.clone();
        let moov_start = parse_boxes(&src, 0, src.len()).unwrap()[3].start;
        bad[moov_start..moov_start + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(faststart(&bad), std::borrow::Cow::Borrowed(_)));
        // not ISO-BMFF at all, and nothing
        assert!(matches!(
            faststart(b"RIFF....WAVE"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(faststart(b""), std::borrow::Cow::Borrowed(_)));
        // a chunk offset that points into the index itself
        let mut bad = src.clone();
        let moov_start = parse_boxes(&src, 0, src.len()).unwrap()[3].start;
        let pos = bad.windows(4).position(|w| w == b"stco").unwrap() + 4 + 8;
        bad[pos..pos + 4].copy_from_slice(&(moov_start as u32 + 10).to_be_bytes());
        assert!(matches!(faststart(&bad), std::borrow::Cow::Borrowed(_)));
    }
}
