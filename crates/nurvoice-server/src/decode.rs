//! Adapt the shared decoder to the upload API. Unsupported formats and
//! packet sizes can use the optional ffmpeg process over restricted pipes.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

pub use nurvoice_decode::{MAX_SAMPLES, MAX_SECONDS, RATE};
use nurvoice_proto::api::{ApiError, ErrorCode};

fn unsupported(msg: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::UnsupportedMedia, msg).with_param("file")
}

fn too_long() -> ApiError {
    ApiError::new(
        ErrorCode::PayloadTooLarge,
        "audio exceeds the allowed duration",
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
    let max = max.min(MAX_SAMPLES);
    match nurvoice_decode::decode_with_limit(bytes, None, max) {
        Ok(samples) => Ok(samples),
        Err(e) if e.is::<nurvoice_decode::TooLong>() => Err(too_long()),
        Err(e) => match (ffmpeg, e.downcast_ref::<nurvoice_decode::OtherFormat>()) {
            (Some(program), Some(fallback)) => {
                with_ffmpeg(program, bytes, max, fallback.mp4_track_id)
            }
            _ => Err(unsupported(e.to_string())),
        },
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

fn with_ffmpeg(
    program: &Path,
    bytes: &[u8],
    max: usize,
    mp4_track_id: Option<u32>,
) -> Result<Vec<f32>, ApiError> {
    let args = ffmpeg_args();
    let (output, options) = args.split_last().expect("output pipe");
    let mut command = Command::new(program);
    command.args(options);
    if let Some(id) = mp4_track_id {
        command.arg("-map").arg(format!("0:i:{id}"));
    }
    let mut child = command
        .arg(output)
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
    let input = nurvoice_decode::faststart(bytes).into_owned();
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
            for ch in 0..channels {
                w.write_sample(if ch == 0 { v } else { 0 }).unwrap();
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
        // The second channel is silent, so the mix is half the first channel.
        assert!((0.120..0.125).contains(&peak), "peak {peak}");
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
        let raw: Vec<u8> = (0..10_000u32)
            .flat_map(|i| (i as f32).to_le_bytes())
            .collect();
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

        {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("silence.opus");
            nurvoice_base::opusfile::write(&p, &vec![0.0; 32_000]).unwrap();
            let bytes = std::fs::read(&p).unwrap();
            let e = to_16k_mono_within(&bytes, None, 16_000).unwrap_err();
            assert_eq!(e.code, ErrorCode::PayloadTooLarge);
        }
    }

    #[test]
    fn built_in_formats_decode_without_ffmpeg_and_stop_at_the_upload_budget() {
        let missing = Path::new("no-such-ffmpeg");
        for (bytes, expected) in [
            (
                &include_bytes!("../../nurvoice-decode/tests/data/tone-1s.m4a")[..],
                16_000,
            ),
            (
                include_bytes!("../../nurvoice-decode/tests/data/tone-tail.m4a"),
                16_000,
            ),
            (
                include_bytes!("../../nurvoice-decode/tests/data/tone-5ms.m4a"),
                80,
            ),
            (
                include_bytes!("../../nurvoice-decode/tests/data/tone-1s.aac"),
                16_384,
            ),
            (
                include_bytes!("../../nurvoice-decode/tests/data/tone-1s.mp3"),
                16_000,
            ),
            (
                include_bytes!("../../nurvoice-decode/tests/data/tone-1s.flac"),
                16_000,
            ),
            (
                include_bytes!("../../nurvoice-decode/tests/data/two-opus.ogg"),
                16_000,
            ),
            (
                include_bytes!("../../nurvoice-decode/tests/data/opus-vorbis.ogg"),
                16_000,
            ),
        ] {
            let samples = to_16k_mono(bytes, None).unwrap();
            assert_eq!(samples.len(), expected);
            assert!(samples.iter().any(|s| s.abs() > 0.05));
            assert_eq!(
                to_16k_mono_within(bytes, Some(missing), expected).unwrap(),
                samples
            );
            let e = to_16k_mono_within(bytes, Some(missing), expected - 1).unwrap_err();
            assert_eq!(e.code, ErrorCode::PayloadTooLarge);
            assert_eq!(e.param.as_deref(), Some("file"));
        }
        let e = to_16k_mono(&wav_bytes(100, 1, 100), Some(missing)).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedMedia);
    }

    #[test]
    fn over_six_hours_is_refused_before_allocating_the_wav_payload() {
        let mut wav = wav_bytes(RATE, 1, 1);
        let data = wav.windows(4).position(|b| b == b"data").unwrap();
        let bytes = (6 * 3600 * RATE + 1) * 2;
        wav[data + 4..data + 8].copy_from_slice(&bytes.to_le_bytes());
        let e = to_16k_mono(&wav, Some(Path::new("no-such-ffmpeg"))).unwrap_err();
        assert_eq!(e.code, ErrorCode::PayloadTooLarge);
        assert_eq!(e.param.as_deref(), Some("file"));
    }

    const VIDEO: &[u8] = include_bytes!("../../nurvoice-decode/tests/data/frame-1080p.mp4");
    const TWO_TRACKS: &[u8] = include_bytes!("../../nurvoice-decode/tests/data/default-second.mp4");

    // Each fixture has one H.264 keyframe and one second of AAC per track.
    // Grow the video sample with a filler-data NAL rather than checking in
    // megabytes of noise. The first audio packet precedes the video.
    fn large_keyframe(seed: &[u8], size: u32) -> Vec<u8> {
        let mut bytes = seed.to_vec();
        let at = |kind: &[u8], n| {
            bytes
                .windows(4)
                .enumerate()
                .filter(|(_, b)| *b == kind)
                .nth(n)
                .unwrap()
                .0
        };
        let stsz = at(b"stsz", 0) + 8;
        let video = at(b"stco", 0) + 12;
        let mdat = at(b"mdat", 0) - 4;
        let word = |pos: usize| u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
        let extra = size - word(stsz);
        let end = word(video) + word(stsz);
        let payload = word(mdat) + extra;
        bytes[stsz..stsz + 4].copy_from_slice(&size.to_be_bytes());
        // Shift every audio chunk that follows the keyframe.
        for (i, _) in seed[..mdat]
            .windows(4)
            .enumerate()
            .filter(|(_, b)| *b == b"stco")
        {
            let count = u32::from_be_bytes(seed[i + 8..i + 12].try_into().unwrap()) as usize;
            for offset in bytes[i + 12..i + 12 + count * 4].as_chunks_mut::<4>().0 {
                let old = u32::from_be_bytes(*offset);
                if old >= end {
                    *offset = (old + extra).to_be_bytes();
                }
            }
        }
        bytes[mdat..mdat + 4].copy_from_slice(&payload.to_be_bytes());
        let mut nal = vec![0xff; extra as usize];
        nal[..4].copy_from_slice(&(extra - 4).to_be_bytes());
        nal[4] = 12;
        *nal.last_mut().unwrap() = 0x80;
        bytes.splice(end as usize..end as usize, nal);
        bytes
    }

    fn assert_tone(samples: &[f32]) {
        // Measure the magnitude at 440 Hz, independent of phase.
        let mut re = 0.0;
        let mut im = 0.0;
        for (i, &s) in samples.iter().enumerate() {
            let phase = std::f64::consts::TAU * 440.0 * i as f64 / f64::from(RATE);
            re += f64::from(s) * phase.cos();
            im += f64::from(s) * phase.sin();
        }
        assert!(re.hypot(im) * 2.0 / samples.len() as f64 > 0.08);
    }

    #[test]
    fn reordered_fragments_use_the_checked_audio_track_or_fail() {
        let ordered = include_bytes!("../../nurvoice-decode/tests/data/ordered.mp4");
        let reordered = include_bytes!("../../nurvoice-decode/tests/data/reordered.mp4");
        assert_tone(&to_16k_mono(ordered, None).unwrap());
        assert!(
            matches!(to_16k_mono(reordered, None), Err(e) if e.code == ErrorCode::UnsupportedMedia)
        );
        let err = nurvoice_decode::decode(reordered, None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<nurvoice_decode::OtherFormat>()
                .unwrap()
                .mp4_track_id,
            Some(2)
        );
        if let Some(ff) = ffmpeg() {
            assert_tone(&to_16k_mono(reordered, Some(&ff)).unwrap());
        }
    }

    #[test]
    fn unsupported_ac3_uses_the_same_fallback_for_both_keyframe_sizes() {
        let seed = include_bytes!("../../nurvoice-decode/tests/data/default-ac3.mp4");
        let ff = ffmpeg();
        for size in [3_200_000, 9 << 20] {
            let bytes = large_keyframe(seed, size);
            let err = nurvoice_decode::decode(&bytes, None).unwrap_err();
            assert_eq!(
                err.downcast_ref::<nurvoice_decode::OtherFormat>()
                    .and_then(|f| f.mp4_track_id),
                Some(2),
                "{err}"
            );
            if let Some(ff) = &ff {
                assert_tone(&to_16k_mono(&bytes, Some(ff)).unwrap());
            }
        }
    }

    #[test]
    fn default_audio_is_the_tone_not_the_first_silent_track() {
        let samples = to_16k_mono_within(TWO_TRACKS, None, 16_000).unwrap();
        assert_eq!(samples.len(), 16_000);
        assert_tone(&samples);
        // If neither audio track is enabled, file order breaks the tie.
        let mut unmarked = TWO_TRACKS.to_vec();
        let tkhd = unmarked.windows(4).rposition(|w| w == b"tkhd").unwrap();
        unmarked[tkhd + 7] = 2;
        let silent = to_16k_mono(&unmarked, None).unwrap();
        assert_eq!(silent.len(), 16_000);
        assert!(silent.iter().all(|s| s.abs() < 0.001));

        let large = large_keyframe(TWO_TRACKS, 9 << 20);
        let err = nurvoice_decode::decode(&large, None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<nurvoice_decode::OtherFormat>()
                .unwrap()
                .mp4_track_id,
            Some(3)
        );
        if let Some(ff) = ffmpeg() {
            assert_tone(&to_16k_mono(&large, Some(&ff)).unwrap());
        }
    }

    #[test]
    fn check_the_selected_audio_rate_not_the_first_rate() {
        let mut bytes = TWO_TRACKS.to_vec();
        let silent = bytes.windows(4).position(|w| w == b"mp4a").unwrap();
        let tone = bytes.windows(4).rposition(|w| w == b"mp4a").unwrap();
        // SampleEntry v0 stores its rate as a 16.16 fixed-point value.
        for entry in [silent, tone] {
            let rate = entry + 28;
            assert_eq!(&bytes[rate..rate + 2], &48_000u16.to_be_bytes());
            bytes[rate..rate + 2].copy_from_slice(&7_350u16.to_be_bytes());
            if entry == silent {
                assert_eq!(to_16k_mono(&bytes, None).unwrap().len(), 16_000);
                bytes[rate..rate + 2].copy_from_slice(&48_000u16.to_be_bytes());
            } else {
                let err = to_16k_mono(&bytes, Some(Path::new("no-such-ffmpeg"))).unwrap_err();
                assert_eq!(err.code, ErrorCode::UnsupportedMedia);
                assert!(err.message.contains("7350"));
            }
        }
    }

    #[test]
    fn an_out_of_range_audio_rate_cannot_escape_through_a_large_keyframe() {
        let video = include_bytes!("../../nurvoice-decode/tests/data/rate-7350.mp4");
        for size in [3_200_000, 9 << 20] {
            let bytes = large_keyframe(video, size);
            let err = to_16k_mono(&bytes, Some(Path::new("no-such-ffmpeg"))).unwrap_err();
            assert_eq!(err.code, ErrorCode::UnsupportedMedia);
            assert!(err.message.contains("7350"), "{}", err.message);
        }
    }

    #[test]
    fn a_short_budget_does_not_report_the_six_hour_ceiling() {
        let err = to_16k_mono_within(TWO_TRACKS, None, 8_000).unwrap_err();
        assert_eq!(err.code, ErrorCode::PayloadTooLarge);
        assert_eq!(err.message, "audio exceeds the allowed duration");
    }

    #[test]
    fn a_large_video_keyframe_does_not_count_against_the_audio_budget() {
        let bytes = large_keyframe(VIDEO, 3_200_000);
        let samples = to_16k_mono_within(&bytes, None, 16_000).unwrap();
        assert_eq!(samples.len(), 16_000);
        assert!(samples.iter().any(|s| s.abs() > 0.05));
        let err =
            to_16k_mono_within(&bytes, Some(Path::new("no-such-ffmpeg")), 15_999).unwrap_err();
        assert_eq!(err.code, ErrorCode::PayloadTooLarge);
    }

    #[test]
    fn fallback_for_large_packets_still_checks_later_tables_and_the_sample_budget() {
        let mut bytes = large_keyframe(VIDEO, 9 << 20);
        let err = nurvoice_decode::decode(&bytes, None).unwrap_err();
        assert!(err.is::<nurvoice_decode::OtherFormat>());
        if let Some(ff) = ffmpeg() {
            let samples = to_16k_mono(&bytes, Some(&ff)).unwrap();
            assert!(samples.len().abs_diff(16_000) < 350);
            let err = to_16k_mono_within(&bytes, Some(&ff), 8_000).unwrap_err();
            assert_eq!(err.code, ErrorCode::PayloadTooLarge);
        }
        // Corruption in the subsequent AAC table must override the fallback.
        let audio = bytes
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == b"stsz")
            .nth(1)
            .unwrap()
            .0;
        bytes[audio + 16..audio + 20].copy_from_slice(&u32::MAX.to_be_bytes());
        let err = to_16k_mono(&bytes, Some(Path::new("no-such-ffmpeg"))).unwrap_err();
        assert_eq!(err.code, ErrorCode::UnsupportedMedia);
    }

    #[test]
    fn malformed_index_is_not_retried_with_ffmpeg() {
        let mut bytes = include_bytes!("../../nurvoice-decode/tests/data/tone-tail.m4a").to_vec();
        let count = bytes.windows(4).position(|b| b == b"stco").unwrap() + 8;
        bytes[count..count + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        let e = to_16k_mono(&bytes, Some(Path::new("no-such-ffmpeg"))).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedMedia);
        assert_eq!(e.param.as_deref(), Some("file"));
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
        let hls =
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nfile://{s}\n#EXT-X-ENDLIST\n");
        let concat = format!("ffconcat version 1.0\nfile '{s}'\n");
        for upload in [hls, concat] {
            let e = to_16k_mono(upload.as_bytes(), Some(&ff)).unwrap_err();
            assert_eq!(e.code, ErrorCode::UnsupportedMedia, "{upload}");
        }
    }

    #[test]
    fn webm_uses_the_optional_fallback() {
        let Some(ff) = ffmpeg() else {
            eprintln!("no ffmpeg here, skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("a.wav");
        std::fs::write(&wav, wav_bytes(16_000, 1, 16_000)).unwrap();
        let out = dir.path().join("a.webm");
        let ok = Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&wav)
            .arg(&out)
            .status()
            .unwrap()
            .success();
        if !ok {
            eprintln!("this ffmpeg cannot write webm, skipped");
            return;
        }
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(
            to_16k_mono(&bytes, None).unwrap_err().code,
            ErrorCode::UnsupportedMedia
        );
        let s = to_16k_mono(&bytes, Some(&ff)).unwrap();
        assert!(s.len().abs_diff(16_000) < 2_000, "{} samples", s.len());
        let e = to_16k_mono_within(&bytes, Some(&ff), 8_000).unwrap_err();
        assert_eq!(e.code, ErrorCode::PayloadTooLarge);
    }

    #[test]
    fn both_decoders_read_a_large_m4a_whose_index_comes_last() {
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
        let mdat = bytes.windows(4).position(|k| k == b"mdat").unwrap();
        let moov = bytes.windows(4).position(|k| k == b"moov").unwrap();
        if moov < mdat {
            eprintln!("this ffmpeg writes the index first, skipped");
            return;
        }
        let s = to_16k_mono(&bytes, None).unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(s.len(), 48_000);
        let s =
            with_ffmpeg(&ff, &bytes, MAX_SAMPLES, None).unwrap_or_else(|e| panic!("{}", e.message));
        // The pipe decoder can retain the final partial AAC frame.
        assert!(s.len().abs_diff(48_000) < 400, "{} samples", s.len());
    }

    #[test]
    fn opus_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.opus");
        let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        nurvoice_base::opusfile::write(&p, &tone).unwrap();
        let s = to_16k_mono(&std::fs::read(&p).unwrap(), None).unwrap();
        assert_eq!(s.len(), 16_000);
    }
}
