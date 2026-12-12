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
    let mut f = tempfile::Builder::new()
        .prefix("nurvoice-upload-")
        .suffix(".opus")
        .tempfile()
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("temporary file: {e}")))?;
    f.write_all(bytes)
        .and_then(|_| f.flush())
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("temporary file: {e}")))?;
    let bad = |e: anyhow::Error| unsupported(format!("Ogg/Opus: {e:#}"));
    let mut stream = nurvoice_base::opusfile::Stream::open(f.path()).map_err(bad)?;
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
    let input = bytes.to_vec();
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
