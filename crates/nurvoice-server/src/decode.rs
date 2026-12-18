//! Uploaded audio to 16 kHz mono f32, what the nurvoice-asr child takes.
//!
//! WAV is read here, Ogg/Opus with libopus (feature `opus`); everything
//! else (m4a, mp3, webm, video) goes through `ffmpeg` when one is
//! configured. Without it such an upload fails with `unsupported_media`.
//! ffmpeg only reads stdin and only through audio demuxers
//! ([`FFMPEG_FORMATS`]), so an upload cannot make it open other files.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use nurvoice_base::dsp::FrontEnd;
use nurvoice_proto::api::{ApiError, ErrorCode};

pub const RATE: u32 = 16_000;

/// Longest audio taken from one upload, as in the daemon. A few megabytes
/// of compressed silence decode to hours: the decoders stop at this many
/// samples instead of filling memory.
pub const MAX_SECONDS: u64 = 6 * 3600;
pub const MAX_SAMPLES: usize = (MAX_SECONDS * RATE as u64) as usize;

/// Lowest and highest input sample rate taken.
const RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;

fn unsupported(msg: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::UnsupportedMedia, msg).with_param("file")
}

fn too_long() -> ApiError {
    ApiError::new(
        ErrorCode::PayloadTooLarge,
        format!("audio longer than {} hours", MAX_SECONDS / 3600),
    )
    .with_param("file")
}

/// Decodes `bytes`; `ffmpeg` is the program for formats read nowhere else.
pub fn to_16k_mono(bytes: &[u8], ffmpeg: Option<&Path>) -> Result<Vec<f32>, ApiError> {
    to_16k_mono_within(bytes, ffmpeg, MAX_SAMPLES)
}

/// [`to_16k_mono`] with at most `max` output samples; audio beyond them
/// is `payload_too_large`, found out without decoding the rest.
pub fn to_16k_mono_within(
    bytes: &[u8],
    ffmpeg: Option<&Path>,
    max: usize,
) -> Result<Vec<f32>, ApiError> {
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return wav(bytes, max);
    }
    #[cfg(feature = "opus")]
    if bytes.starts_with(b"OggS") && bytes.windows(8).take(256).any(|w| w == b"OpusHead") {
        match opus(bytes, max) {
            Err(e) if e.code == ErrorCode::PayloadTooLarge => return Err(e),
            Ok(s) => return Ok(s),
            Err(e) if ffmpeg.is_none() => return Err(e),
            Err(e) => log::info!(
                "libopus could not read the upload ({}), trying ffmpeg",
                e.message
            ),
        }
    }
    match ffmpeg {
        Some(p) => with_ffmpeg(p, bytes, max),
        None => Err(unsupported(
            "this server reads WAV and Ogg/Opus only (no ffmpeg configured)",
        )),
    }
}

fn resample(interleaved: &[f32], rate: u32, channels: u16) -> Result<Vec<f32>, ApiError> {
    let mut fe = FrontEnd::new(rate, channels, RATE).map_err(|e| unsupported(e.to_string()))?;
    let frames = interleaved.len() / channels.max(1) as usize;
    let want = (frames as u64 * RATE as u64 / rate.max(1) as u64) as usize;
    let mut out = Vec::with_capacity(want + RATE as usize / 50);
    fe.push(interleaved, &mut out);
    // the resampler holds back up to one block: push silence through it
    let pad = vec![0.0f32; (rate as usize / 50 + 1) * channels as usize];
    fe.push(&pad, &mut out);
    out.truncate(want);
    Ok(out)
}

fn wav(bytes: &[u8], max: usize) -> Result<Vec<f32>, ApiError> {
    let r = hound::WavReader::new(std::io::Cursor::new(bytes))
        .map_err(|e| unsupported(format!("WAV: {e}")))?;
    let spec = r.spec();
    if !RATES.contains(&spec.sample_rate) {
        return Err(unsupported(format!(
            "WAV at {} Hz (allowed {}..={})",
            spec.sample_rate,
            RATES.start(),
            RATES.end()
        )));
    }
    // the header's length, which hound also stops at
    let out = u64::from(r.duration()) * u64::from(RATE) / u64::from(spec.sample_rate);
    if out > max as u64 {
        return Err(too_long());
    }
    let bad = |e: hound::Error| unsupported(format!("WAV: {e}"));
    let samples: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => r
            .into_samples::<f32>()
            .collect::<Result<_, _>>()
            .map_err(bad)?,
        (hound::SampleFormat::Int, bits @ 1..=32) => {
            let scale = 1.0 / (1u64 << (bits - 1)) as f32;
            r.into_samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<Result<_, _>>()
                .map_err(bad)?
        }
        (f, b) => return Err(unsupported(format!("WAV with {b}-bit {f:?} samples"))),
    };
    resample(&samples, spec.sample_rate, spec.channels)
}

#[cfg(feature = "opus")]
fn opus(bytes: &[u8], max: usize) -> Result<Vec<f32>, ApiError> {
    // straight from memory: the upload never touches the disk
    let bad = |e: anyhow::Error| unsupported(format!("Ogg/Opus: {e:#}"));
    let mut stream =
        nurvoice_base::opusfile::Stream::from_reader(std::io::Cursor::new(bytes)).map_err(bad)?;
    let mut out = Vec::new();
    let mut buf = vec![0f32; 5760];
    loop {
        let n = stream.fill(&mut buf).map_err(bad)?;
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > max {
            return Err(too_long());
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// Demuxers ffmpeg may pick for an upload (audio containers only).
/// Playlist and script formats such as `hls` or `concat` would make it open
/// further URLs or files named inside the upload.
pub const FFMPEG_FORMATS: &str = "ogg,wav,mp3,mov,matroska,flac,aac,caf";

/// The arguments for one upload: input only from stdin, through the listed
/// demuxers; 16 kHz mono f32 to stdout.
pub fn ffmpeg_args() -> [&'static str; 18] {
    [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-protocol_whitelist",
        "pipe",
        "-format_whitelist",
        FFMPEG_FORMATS,
        "-i",
        "pipe:0",
        "-vn",
        "-ac",
        "1",
        "-ar",
        "16000",
        "-f",
        "f32le",
        "pipe:1",
    ]
}

/// One box of an ISO-BMFF (MP4/M4A) file: where it lies and how long its
/// header is.
#[derive(Clone, Copy)]
struct BoxRef {
    start: usize,
    end: usize,
    header: usize,
    kind: [u8; 4],
}

/// The boxes lying back to back in `data[pos..end]`. Handles the 64-bit
/// size (`size == 1`) and "to the end" (`size == 0`) forms. `None` unless
/// the boxes fill the range exactly.
fn parse_boxes(data: &[u8], mut pos: usize, end: usize) -> Option<Vec<BoxRef>> {
    let mut out = Vec::new();
    while pos < end {
        let left = end - pos;
        if left < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?);
        let kind: [u8; 4] = data.get(pos + 4..pos + 8)?.try_into().ok()?;
        let (size, header) = match size32 {
            0 => (left, 8),
            1 => {
                if left < 16 {
                    return None;
                }
                let big = u64::from_be_bytes(data.get(pos + 8..pos + 16)?.try_into().ok()?);
                (usize::try_from(big).ok()?, 16)
            }
            n => (n as usize, 8),
        };
        if size < header || size > left {
            return None;
        }
        out.push(BoxRef {
            start: pos,
            end: pos + size,
            header,
            kind,
        });
        pos += size;
    }
    Some(out)
}

/// Boxes that lead from `moov` to the chunk offset tables.
const TABLE_PATH: [[u8; 4]; 4] = [*b"trak", *b"mdia", *b"minf", *b"stbl"];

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
fn faststart(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    match try_faststart(bytes) {
        Some(v) => std::borrow::Cow::Owned(v),
        None => std::borrow::Cow::Borrowed(bytes),
    }
}

fn try_faststart(bytes: &[u8]) -> Option<Vec<u8>> {
    // cheap checks before listing the boxes of a large upload
    if bytes.get(4..8) != Some(b"ftyp".as_slice()) {
        return None;
    }
    let boxes = parse_boxes(bytes, 0, bytes.len())?;
    // an audio file has a handful of top-level boxes
    if boxes.len() > 64 {
        return None;
    }
    let ftyp = *boxes.first().filter(|b| &b.kind == b"ftyp")?;
    let mut moovs = boxes.iter().enumerate().filter(|(_, b)| &b.kind == b"moov");
    let (moov_at, moov) = moovs.next().map(|(i, b)| (i, *b))?;
    if moovs.next().is_some() {
        return None;
    }
    // already index first, or no media data in front of it
    if !boxes[..moov_at].iter().any(|b| &b.kind == b"mdat") {
        return None;
    }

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

fn with_ffmpeg(program: &Path, bytes: &[u8], max: usize) -> Result<Vec<f32>, ApiError> {
    let mut child = Command::new(program)
        .args(ffmpeg_args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            ApiError::new(
                ErrorCode::Internal,
                format!("cannot start {}: {e}", program.display()),
            )
        })?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let input = faststart(bytes).into_owned();
    // ffmpeg reads and writes at the same time: feed it from another thread
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let read = read_samples(&mut child.stdout.take().expect("piped"), max);
    if read.is_err() {
        // stops ffmpeg and with it the feeder, which then sees a closed pipe
        let _ = child.kill();
    }
    let _ = feeder.join();
    let samples = match read {
        Ok(s) => s,
        Err(e) => {
            let _ = child.wait();
            let _ = errs.join();
            return Err(e);
        }
    };
    let status = child
        .wait()
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("ffmpeg: {e}")))?;
    let errs = errs.join().unwrap_or_default();
    if !status.success() {
        let first = errs.lines().next().unwrap_or("no details");
        return Err(unsupported(format!(
            "ffmpeg could not read the upload: {first}"
        )));
    }
    Ok(samples)
}

/// f32le samples from `r` until its end; more than `max` is an error,
/// found out without reading the rest.
fn read_samples(r: &mut impl Read, max: usize) -> Result<Vec<f32>, ApiError> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    // a sample split between two reads waits here for its other bytes
    let mut carry = Vec::with_capacity(4);
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(ApiError::new(ErrorCode::Internal, format!("ffmpeg: {e}"))),
        };
        let mut data = &buf[..n];
        if !carry.is_empty() {
            let take = (4 - carry.len()).min(data.len());
            carry.extend_from_slice(&data[..take]);
            data = &data[take..];
            if carry.len() == 4 {
                out.push(f32::from_le_bytes([carry[0], carry[1], carry[2], carry[3]]));
                carry.clear();
            }
        }
        let (whole, rest) = data.as_chunks::<4>();
        carry.extend_from_slice(rest);
        out.extend(whole.iter().map(|c| f32::from_le_bytes(*c)));
        if out.len() > max {
            return Err(too_long());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_bytes(rate: u32, channels: u16, frames: usize) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
        for i in 0..frames {
            let v =
                ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 8000.0) as i16;
            for _ in 0..channels {
                w.write_sample(v).unwrap();
            }
        }
        w.finalize().unwrap();
        out.into_inner()
    }

    #[test]
    fn wav_any_rate_to_16k_mono() {
        let s = to_16k_mono(&wav_bytes(48_000, 2, 48_000), None).unwrap();
        assert_eq!(s.len(), 16_000);
        let peak = s.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((0.2..0.3).contains(&peak), "peak {peak}");
        let s = to_16k_mono(&wav_bytes(16_000, 1, 8_000), None).unwrap();
        assert_eq!(s.len(), 8_000);
    }

    #[test]
    fn every_decoder_stops_at_the_sample_budget() {
        let e = to_16k_mono_within(&wav_bytes(16_000, 1, 16_000), None, 8_000).unwrap_err();
        assert_eq!(e.code, ErrorCode::PayloadTooLarge);
        assert!(to_16k_mono_within(&wav_bytes(16_000, 1, 16_000), None, 16_000).is_ok());
        // a rate that would blow the output up is refused before anything
        let e = to_16k_mono(&wav_bytes(100, 1, 1_000), None).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedMedia);

        // ffmpeg's output is read in pieces and cut off
        let raw: Vec<u8> = (0..10_000u32).flat_map(|i| (i as f32).to_le_bytes()).collect();
        let mut trickle = std::io::Cursor::new(raw.clone());
        let s = read_samples(&mut trickle, 10_000).unwrap();
        assert_eq!(s.len(), 10_000);
        assert_eq!(s[9_999], 9_999.0);
        struct Odd(std::io::Cursor<Vec<u8>>);
        impl Read for Odd {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(7);
                self.0.read(&mut buf[..n])
            }
        }
        let s = read_samples(&mut Odd(std::io::Cursor::new(raw.clone())), 10_000).unwrap();
        assert_eq!(s[1234], 1234.0, "samples split between reads");
        let mut endless = std::io::repeat(0);
        let e = read_samples(&mut endless, 50_000).unwrap_err();
        assert_eq!(e.code, ErrorCode::PayloadTooLarge);

        #[cfg(feature = "opus")]
        {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("silence.opus");
            nurvoice_base::opusfile::write(&p, &vec![0.0; 32_000]).unwrap();
            let bytes = std::fs::read(&p).unwrap();
            let e = to_16k_mono_within(&bytes, None, 16_000).unwrap_err();
            assert_eq!(e.code, ErrorCode::PayloadTooLarge);
        }
        if let Some(ff) = ffmpeg() {
            let flac = ffmpeg_encode(&ff, &wav_bytes(16_000, 1, 32_000), "flac");
            if let Some(flac) = flac {
                let e = to_16k_mono_within(&flac, Some(&ff), 16_000).unwrap_err();
                assert_eq!(e.code, ErrorCode::PayloadTooLarge);
            }
        }
    }

    fn ffmpeg_encode(ff: &Path, wav: &[u8], ext: &str) -> Option<Vec<u8>> {
        let dir = tempfile::tempdir().unwrap();
        let (src, out) = (dir.path().join("a.wav"), dir.path().join(format!("a.{ext}")));
        std::fs::write(&src, wav).unwrap();
        Command::new(ff)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&src)
            .arg(&out)
            .status()
            .ok()
            .filter(|s| s.success())
            .and_then(|_| std::fs::read(&out).ok())
    }

    #[test]
    fn unknown_without_ffmpeg_is_unsupported() {
        let e = to_16k_mono(b"\x00\x00\x00\x20ftypM4A ", None).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedMedia);
    }

    /// The ffmpeg on this machine, if there is one (the tests below skip
    /// without it).
    fn ffmpeg() -> Option<std::path::PathBuf> {
        let p = std::path::PathBuf::from("ffmpeg");
        Command::new(&p)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .filter(|s| s.success())
            .map(|_| p)
    }

    #[test]
    fn ffmpeg_reads_from_stdin_through_audio_demuxers_only() {
        let a = ffmpeg_args();
        let pos = |flag: &str| a.iter().position(|x| *x == flag).unwrap();
        assert_eq!(a[pos("-protocol_whitelist") + 1], "pipe");
        assert_eq!(a[pos("-i") + 1], "pipe:0");
        // input options count only before -i
        assert!(pos("-protocol_whitelist") < pos("-i"));
        assert!(pos("-format_whitelist") < pos("-i"));
        let formats: Vec<&str> = a[pos("-format_whitelist") + 1].split(',').collect();
        for bad in ["hls", "concat", "applehttp", "image2", "tee", "lavfi"] {
            assert!(!formats.contains(&bad), "{bad} allowed");
        }
    }

    #[test]
    fn ffmpeg_refuses_playlists_and_concat_scripts() {
        let Some(ff) = ffmpeg() else {
            eprintln!("no ffmpeg here, skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret.wav");
        std::fs::write(&secret, wav_bytes(16_000, 1, 16_000)).unwrap();
        let s = secret.display();
        let hls = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nfile://{s}\n#EXT-X-ENDLIST\n"
        );
        let concat = format!("ffconcat version 1.0\nfile '{s}'\n");
        for upload in [hls, concat] {
            let e = to_16k_mono(upload.as_bytes(), Some(&ff)).unwrap_err();
            assert_eq!(e.code, ErrorCode::UnsupportedMedia, "{upload}");
        }
    }

    #[test]
    fn ffmpeg_still_reads_audio_containers() {
        let Some(ff) = ffmpeg() else {
            eprintln!("no ffmpeg here, skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        std::fs::write(&wav, wav_bytes(16_000, 1, 16_000)).unwrap();
        for ext in ["flac", "m4a", "mp3", "webm"] {
            let out = dir.path().join(format!("a.{ext}"));
            let ok = Command::new(&ff)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(&wav)
                .arg(&out)
                .status()
                .unwrap()
                .success();
            if !ok {
                eprintln!("this ffmpeg cannot write {ext}, skipped");
                continue;
            }
            let s = to_16k_mono(&std::fs::read(&out).unwrap(), Some(&ff))
                .unwrap_or_else(|e| panic!("{ext}: {}", e.message));
            assert!(s.len().abs_diff(16_000) < 2_000, "{ext}: {} samples", s.len());
        }
    }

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

    #[test]
    fn ffmpeg_reads_an_m4a_whose_index_comes_last() {
        let Some(ff) = ffmpeg() else {
            eprintln!("no ffmpeg here, skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.m4a");
        let ok = Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:duration=3")
            // noise makes the audio too big for ffmpeg's probe buffer: only
            // then does the missing seek on a pipe matter
            .args(["-f", "lavfi", "-i", "anoisesrc=d=3:a=0.5"])
            .args([
                "-filter_complex",
                "amix",
                "-ac",
                "2",
                "-c:a",
                "aac",
                "-b:a",
                "512k",
            ])
            .arg(&out)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("this ffmpeg cannot write aac m4a, skipped");
            return;
        }
        let bytes = std::fs::read(&out).unwrap();
        let k = kinds(&bytes);
        let (mdat, moov) = (
            k.iter().position(|k| k == b"mdat").unwrap(),
            k.iter().position(|k| k == b"moov").unwrap(),
        );
        if moov < mdat {
            eprintln!("this ffmpeg writes the index first, skipped");
            return;
        }
        let s = to_16k_mono(&bytes, Some(&ff)).unwrap_or_else(|e| panic!("{}", e.message));
        assert!(s.len().abs_diff(48_000) < 3_000, "{} samples", s.len());
    }

    #[cfg(feature = "opus")]
    #[test]
    fn opus_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.opus");
        let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        nurvoice_base::opusfile::write(&p, &tone).unwrap();
        let s = to_16k_mono(&std::fs::read(&p).unwrap(), None).unwrap();
        assert!(s.len().abs_diff(16_000) < 1_000, "{} samples", s.len());
    }
}
