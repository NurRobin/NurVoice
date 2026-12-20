//! Audio that arrives over the node API or by sync, turned into what the
//! worker takes: 16 kHz mono f32. Formats: WAV (any channels), Ogg Opus,
//! raw 16-bit PCM (`audio/L16`, the phone's live microphone stream), AAC in
//! MP4/M4A (what the iPhone records, voice memos), raw AAC (ADTS), MP3 and FLAC.
//! AAC, MP3 and FLAC are decoded in Rust (symphonia), no ffmpeg.
//! Ogg selects the first supported Opus track in the first link only.
//!
//! Every input is bounded before memory is taken for it: sample rates
//! between [`MIN_RATE`] and [`MAX_RATE`], at most [`MAX_SECONDS`] of audio.

mod mp4;
pub use mp4::faststart;

use std::io::{BufRead, BufReader, Cursor, Read, Seek};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
pub use nurvoice_base::audio::RATE;
use nurvoice_base::dsp::FrontEnd;
use nurvoice_base::opusfile;

/// Lowest sample rate taken (telephone quality).
pub const MIN_RATE: u32 = 8_000;
/// Highest sample rate taken.
pub const MAX_RATE: u32 = 192_000;
/// Longest audio taken from one upload or file.
pub const MAX_SECONDS: u64 = 6 * 3600;
pub const MAX_SAMPLES: usize = (MAX_SECONDS * RATE as u64) as usize;
/// Local file jobs keep PCM for retries, the ASR child and optional archiving.
/// Twenty minutes at 16 kHz mono uses at most 77 MB per copy.
const FILE_SAMPLES: usize = 20 * 60 * RATE as usize;
const FILE_BYTES: u64 = 64 << 20;

/// What `decode` can say no to.
#[derive(Debug)]
pub struct Unsupported(pub String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}

/// The decoded audio exceeds the caller's budget, even if the input is small.
#[derive(Debug)]
pub struct TooLong(usize);

impl std::fmt::Display for TooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audio longer than {} seconds", self.0 as f64 / f64::from(RATE))
    }
}

impl std::error::Error for TooLong {}

/// The built-in reader cannot handle this container, codec or packet size.
/// Rate and sample budget violations must never reach another decoder.
#[derive(Debug, Default)]
pub struct OtherFormat {
    /// Keep a fallback reader on the same MP4 track whose rate we checked.
    pub mp4_track_id: Option<u32>,
}

impl std::fmt::Display for OtherFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unrecognized audio format")
    }
}

impl std::error::Error for OtherFormat {}

/// The formats this module reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Wav,
    OggOpus,
    /// Little-endian 16-bit mono at this rate.
    Pcm16 { rate: u32 },
    /// AAC in an MP4/M4A container.
    Mp4,
    /// AAC with ADTS headers, no container.
    Aac,
    Mp3,
    Flac,
}

impl Format {
    /// The format a media type names: `Ok(None)` for one this module does
    /// not read (or a generic one like `application/octet-stream`).
    pub fn of_content_type(ct: &str) -> Result<Option<Format>> {
        let mut parts = ct.split(';').map(str::trim);
        let kind = parts.next().unwrap_or_default().to_ascii_lowercase();
        Ok(Some(match kind.as_str() {
            "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => Format::Wav,
            "audio/ogg" | "audio/opus" => Format::OggOpus,
            "audio/l16" | "audio/pcm" | "audio/x-pcm" => {
                let rate = parts
                    .filter_map(|p| p.split_once('='))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("rate"))
                    .map(|(_, v)| v.trim().parse::<u32>().map_err(|_| anyhow!("audio/L16: bad rate {v:?}")))
                    .transpose()?
                    .unwrap_or(RATE);
                check_rate(rate)?;
                Format::Pcm16 { rate }
            }
            "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "audio/aacp" | "video/mp4" => Format::Mp4,
            "audio/aac" | "audio/x-aac" => Format::Aac,
            "audio/flac" | "audio/x-flac" => Format::Flac,
            "audio/mpeg" | "audio/mp3" | "audio/x-mp3" | "audio/mpeg3" => Format::Mp3,
            _ => return Ok(None),
        }))
    }

    /// The format the first bytes tell; None for raw PCM and anything else.
    pub fn sniff(bytes: &[u8]) -> Option<Format> {
        if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
            Some(Format::Wav)
        } else if bytes.starts_with(b"OggS") {
            Some(Format::OggOpus)
        } else if bytes.get(4..8) == Some(b"ftyp") {
            Some(Format::Mp4)
        } else if bytes.starts_with(b"fLaC") {
            Some(Format::Flac)
        } else if bytes.starts_with(b"ID3") {
            Some(Format::Mp3)
        } else if let [0xFF, b, ..] = bytes {
            // MPEG frame sync: layer 00 is AAC (ADTS), the others MPEG audio
            match (b & 0xE0 == 0xE0, b & 0x06) {
                (true, 0) => Some(Format::Aac),
                (true, _) => Some(Format::Mp3),
                _ => None,
            }
        } else {
            None
        }
    }
}

fn check_rate(rate: u32) -> Result<()> {
    if (MIN_RATE..=MAX_RATE).contains(&rate) {
        Ok(())
    } else {
        Err(Unsupported(format!("sample rate {rate} Hz (allowed {MIN_RATE}..={MAX_RATE})")).into())
    }
}

fn check_limit(frames: u64, rate: u32, max: usize) -> Result<()> {
    // Match the whole samples returned by Resampler::finish().
    if frames * u64::from(RATE) / u64::from(rate) > max as u64 {
        return Err(TooLong(max).into());
    }
    Ok(())
}

/// Any supported upload: containers are told by their first bytes, raw
/// PCM and what the bytes do not tell by `content_type`.
pub fn decode(bytes: &[u8], content_type: Option<&str>) -> Result<Vec<f32>> {
    decode_with_limit(bytes, content_type, MAX_SAMPLES)
}

/// Decode at most `max` output samples, stopping as soon as the budget is
/// exceeded. The caller can tighten but not lift the six-hour limit.
pub fn decode_with_limit(bytes: &[u8], content_type: Option<&str>, max: usize) -> Result<Vec<f32>> {
    let named = match content_type {
        Some(ct) => Format::of_content_type(ct)?,
        None => None,
    };
    match Format::sniff(bytes).or(named) {
        Some(f) => decode_within(bytes, f, max.min(MAX_SAMPLES)),
        None => Err(anyhow!(OtherFormat::default()).context(Unsupported(format!(
            "unsupported audio ({}); send WAV, Ogg Opus, M4A/AAC, MP3 or FLAC",
            content_type.unwrap_or("no content type")
        )))),
    }
}

/// An upload whose media type must name one of the formats; the bytes must
/// then be that format. For the paths where the caller's word is all there
/// is to go by (the dictation).
pub fn decode_declared(bytes: &[u8], content_type: Option<&str>) -> Result<Vec<f32>> {
    let ct = content_type.unwrap_or_default();
    let Some(f) = Format::of_content_type(ct)? else {
        return Err(Unsupported(format!(
            "unsupported media type {:?}; send audio/wav, audio/ogg, audio/mp4, audio/mpeg, audio/aac, audio/flac or audio/L16",
            ct
        ))
        .into());
    };
    if let Some(found) = Format::sniff(bytes)
        && !matches!(f, Format::Pcm16 { .. })
        && found != f
    {
        bail!("the body is {found:?}, not the declared {ct}");
    }
    decode_as(bytes, f)
}

/// Bytes of a known format.
pub fn decode_as(bytes: &[u8], f: Format) -> Result<Vec<f32>> {
    decode_within(bytes, f, MAX_SAMPLES)
}

fn decode_within(bytes: &[u8], f: Format, max: usize) -> Result<Vec<f32>> {
    match f {
        Format::Wav => wav(bytes, max),
        Format::OggOpus => ogg_opus(Cursor::new(bytes), max),
        Format::Pcm16 { rate } => {
            check_rate(rate)?;
            check_limit(bytes.len() as u64 / 2, rate, max)?;
            let mut out = Resampler::new(rate)?;
            for block in bytes.chunks(8192) {
                out.push(&pcm16(block));
            }
            Ok(out.finish())
        }
        Format::Mp4 => compressed_within(bytes, "m4a", max),
        Format::Aac => compressed_within(bytes, "aac", max),
        Format::Mp3 => compressed_within(bytes, "mp3", max),
        Format::Flac => compressed_within(bytes, "flac", max),
    }
}

/// A file named by a local IPC client. Bound the compressed input as well
/// as the decoded duration, even if the file grows while it is being read.
pub fn decode_file(path: &Path) -> Result<Vec<f32>> {
    if !path.is_absolute() || !path.metadata()?.is_file() {
        bail!("expected an absolute path to a regular audio file");
    }
    let mut file = BufReader::new(std::fs::File::open(path)?);
    if file.get_ref().metadata()?.len() > FILE_BYTES {
        bail!("audio file exceeds 64 MiB");
    }
    let format = Format::sniff(file.fill_buf()?).ok_or_else(|| Unsupported("unsupported audio; expected WAV, Ogg Opus, M4A/AAC, MP3 or FLAC".into()))?;
    let samples = if format == Format::OggOpus {
        ogg_opus(file, FILE_SAMPLES)?
    } else {
        let mut bytes = Vec::new();
        file.take(FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > FILE_BYTES {
            bail!("audio file exceeds 64 MiB");
        }
        decode_within(&bytes, format, FILE_SAMPLES)?
    };
    if samples.is_empty() {
        bail!("empty audio");
    }
    Ok(samples)
}

/// A track file of the archive: the archive's own Ogg Opus, or what a
/// device sent by sync (an M4A from the iPhone, for one).
pub fn read_file(path: &Path) -> Result<Vec<f32>> {
    let mut head = [0u8; 4];
    let n = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .with_context(|| format!("{}", path.display()))?;
    if head[..n] == *b"OggS" {
        return opusfile::read(path);
    }
    let bytes = std::fs::read(path).with_context(|| format!("{}", path.display()))?;
    decode(&bytes, None).with_context(|| format!("{}", path.display()))
}

/// Little-endian signed 16-bit samples, mono.
pub fn pcm16(bytes: &[u8]) -> Vec<f32> {
    bytes.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c) as f32 / 32768.0).collect()
}

fn wav(bytes: &[u8], max: usize) -> Result<Vec<f32>> {
    let mut r = hound::WavReader::new(Cursor::new(bytes))?;
    let spec = r.spec();
    check_rate(spec.sample_rate)?;
    if !(1..=32).contains(&spec.bits_per_sample) {
        bail!("WAV with {} bits per sample", spec.bits_per_sample);
    }
    let frames = u64::from(r.duration());
    check_limit(frames, spec.sample_rate, max)?;
    if u64::from(r.len()) * u64::from(spec.bits_per_sample.div_ceil(8)) > bytes.len() as u64 {
        bail!("WAV header claims more samples than the body holds");
    }
    match spec.sample_format {
        hound::SampleFormat::Float => wav_mono(r.samples::<f32>(), spec, frames),
        hound::SampleFormat::Int => {
            let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
            wav_mono(r.samples::<i32>().map(|s| s.map(|v| v as f32 / scale)), spec, frames)
        }
    }
}

/// Downmix in blocks so high-rate multichannel uploads never need a second
/// full-length buffer at the input rate.
fn wav_mono(mut samples: impl Iterator<Item = hound::Result<f32>>, spec: hound::WavSpec, frames: u64) -> Result<Vec<f32>> {
    let mut out = Resampler::new(spec.sample_rate)?;
    let mut mono = Vec::with_capacity(4096);
    for _ in 0..frames {
        let mut sum = 0.0;
        for _ in 0..spec.channels {
            sum += samples.next().context("missing WAV sample")??;
        }
        mono.push(sum / f32::from(spec.channels));
        if mono.len() == mono.capacity() {
            out.push(&mono);
            mono.clear();
        }
    }
    out.push(&mono);
    Ok(out.finish())
}

fn ogg_opus(reader: impl Read + Seek, max: usize) -> Result<Vec<f32>> {
    let mut stream = opusfile::Stream::from_reader(reader)
        .map_err(|e| anyhow!(OtherFormat::default()).context(format!("Ogg Opus: {e:#}")))?;
    let mut out = Vec::new();
    let mut buf = vec![0f32; 5760];
    loop {
        let n = stream.fill(&mut buf).map_err(|e| anyhow!("Ogg Opus: {e:#}"))?;
        if n == 0 {
            return Ok(out);
        }
        check_limit((out.len() + n) as u64, RATE, max)?;
        out.extend_from_slice(&buf[..n]);
    }
}

/// The rate of a decoded packet: every packet must have the stream's rate.
fn packet_rate(stream: &mut Option<u32>, packet: u32) -> Result<u32> {
    match *stream {
        Some(r) if r != packet => {
            Err(Unsupported(format!("sample rate changes within the stream ({r} to {packet} Hz)")).into())
        }
        Some(r) => Ok(r),
        None => {
            check_rate(packet)?;
            *stream = Some(packet);
            Ok(packet)
        }
    }
}

/// AAC, MP3 and FLAC through symphonia, with at most `max` samples at [`RATE`]. Each packet
/// is resampled as it comes, so what is held is bounded by the output, not
/// by a rate the stream declares.
fn compressed_within(bytes: &[u8], ext: &str, max: usize) -> Result<Vec<f32>> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
    use symphonia::core::errors::Error;
    use symphonia::core::formats::{FormatOptions, FormatReader};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::{Hint, Probe};
    use symphonia::default::formats::{AdtsReader, FlacReader, IsoMp4Reader, MpaReader};

    let open = || MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let unrecognized = |e: Error| anyhow!(OtherFormat::default()).context(format!("{ext}: {e}"));
    let index = (ext == "m4a").then(|| mp4::check_index(bytes)).transpose()?;
    let mut format: Box<dyn FormatReader> = if let Some(index) = &index {
        // Opening a seekable reader reads the headers, not the packets.
        // Do not call next_packet until both the rate and packet limits pass.
        let reader = IsoMp4Reader::try_new(open(), &FormatOptions::default()).map_err(|e| {
            if index.needs_fallback {
                anyhow!(Unsupported(format!("cannot verify MP4 audio rate: {e}")))
            } else {
                unrecognized(e)
            }
        })?;
        Box::new(reader)
    } else {
        // Never let probing select the MP4 reader after skipping a prefix:
        // only the checked container above may reach it.
        let mut probe = Probe::default();
        probe.register_all::<AdtsReader>();
        probe.register_all::<FlacReader>();
        probe.register_all::<MpaReader>();
        probe.register_all::<symphonia_metadata::id3v2::Id3v2Reader>();
        let mut hint = Hint::new();
        hint.with_extension(ext);
        probe.format(&hint, open(), &FormatOptions::default(), &MetadataOptions::default())
            .map_err(unrecognized)?.format
    };
    let (track, mp4_track_id) = if let Some(index) = &index {
        let (track, id) = index.audio_track(format.tracks())
            .ok_or_else(|| Unsupported("MP4: no audio track".into()))?;
        (track, Some(id))
    } else {
        let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| anyhow!(OtherFormat::default()).context(format!("{ext}: no audio track")))?;
        (track, None)
    };
    let id = track.id;
    let mut rate = track.codec_params.sample_rate;
    if let Some(r) = rate {
        check_rate(r)?;
    }
    let fallback = OtherFormat { mp4_track_id };
    if index.is_some_and(|i| i.needs_fallback) {
        // Unsupported codecs may have no rate until the fallback opens them.
        if rate.is_none() && symphonia::default::get_codecs().get_codec(track.codec_params.codec).is_some() {
            return Err(Unsupported("cannot verify MP4 audio rate".into()).into());
        }
        return Err(anyhow!(fallback).context("MP4 layout requires a fallback decoder"));
    }
    // With gapless mode off, Xing reports the untrimmed frame count. Only
    // use it with a LAME delay, never with a bitrate-based duration estimate.
    let params = &track.codec_params;
    let (mut skip, mut remaining) = if ext == "m4a" {
        rate.and_then(|hz| mp4::playback(bytes, id, hz)).unwrap_or((0, u64::MAX))
    } else if let Some(delay) = params.delay {
        let delay = u64::from(delay);
        let padding = u64::from(params.padding.unwrap_or(0));
        (delay, params.n_frames.and_then(|n| n.checked_sub(delay + padding)).unwrap_or(u64::MAX))
    } else {
        (0, u64::MAX)
    };
    let mut dec = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| anyhow!(fallback).context(Unsupported(format!("{ext}: {e}"))))?;
    let mut out: Option<Resampler> = None;
    let mut mono: Vec<f32> = Vec::new();
    let mut buf: Option<SampleBuffer<f32>> = None;
    while remaining > 0 {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(Error::ResetRequired) => break,
            Err(e) => return Err(anyhow!("{ext}: {e}")),
        };
        if packet.track_id() != id {
            continue;
        }
        let decoded = match dec.decode(&packet) {
            Ok(d) => d,
            // a damaged frame: the next one may be fine
            Err(Error::DecodeError(e)) => {
                log::debug!("{ext}: skipping a frame: {e}");
                continue;
            }
            Err(e) => return Err(anyhow!("{ext}: {e}")),
        };
        let spec = *decoded.spec();
        let packet_rate = packet_rate(&mut rate, spec.rate)?;
        let ch = spec.channels.count().max(1);
        let b = buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if (b.capacity() as u64) < decoded.capacity() as u64 * ch as u64 {
            *b = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        b.copy_interleaved_ref(decoded);
        // Decode the priming packets to warm up the codec, but count and
        // resample only the frames that will actually reach transcription.
        let frames = b.samples().len() / ch;
        let start = skip.min(frames as u64) as usize;
        skip -= start as u64;
        let take = remaining.min((frames - start) as u64) as usize;
        remaining -= take as u64;
        mono.clear();
        mono.extend(b.samples()[start * ch..(start + take) * ch].chunks_exact(ch).map(|c| c.iter().sum::<f32>() / ch as f32));
        let r = match &mut out {
            Some(r) => r,
            None => out.insert(Resampler::new(packet_rate)?),
        };
        check_limit(r.taken + mono.len() as u64, packet_rate, max)?;
        r.push(&mono);
    }
    out.map(Resampler::finish).ok_or_else(|| anyhow!("{ext}: no audio"))
}

/// Keep the FFT filter state across packets. Budget against real input
/// frames, including those still buffered by the filter.
struct Resampler {
    front: FrontEnd,
    from: u32,
    taken: u64,
    out: Vec<f32>,
}

impl Resampler {
    fn new(from: u32) -> Result<Self> {
        Ok(Self { front: FrontEnd::new(from, 1, RATE)?, from, taken: 0, out: Vec::new() })
    }

    fn push(&mut self, mono: &[f32]) {
        self.taken += mono.len() as u64;
        self.front.push(mono, &mut self.out);
    }

    fn finish(mut self) -> Vec<f32> {
        let want = (self.taken * u64::from(RATE) / u64::from(self.from)) as usize;
        // Flush the partial block and filter delay. The FFT block size
        // depends on the rate ratio, not just the requested 10 ms.
        let mut tail = Vec::new();
        while self.out.len() < want {
            self.front.push(&[0.0f32; 2048], &mut tail);
            let take = tail.len().min(want - self.out.len());
            self.out.extend_from_slice(&tail[..take]);
            tail.clear();
        }
        self.out
    }
}

/// 16-bit PCM WAV at 16 kHz mono (tests and tools).
pub fn wav_bytes(samples: &[f32]) -> Result<Vec<u8>> {
    let spec = hound::WavSpec { channels: 1, sample_rate: RATE, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut out = Cursor::new(Vec::new());
    {
        let mut w = hound::WavWriter::new(&mut out, spec)?;
        for s in samples {
            w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)?;
        }
        w.finalize()?;
    }
    let v = out.into_inner();
    if v.len() < 44 {
        bail!("WAV writer wrote nothing");
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const M4A: &[u8] = include_bytes!("../tests/data/tone-1s.m4a");
    const MP3: &[u8] = include_bytes!("../tests/data/tone-1s.mp3");

    fn one_second(s: &[f32]) {
        assert_eq!(s.len(), 16_000);
        let peak = s.iter().fold(0f32, |m, x| m.max(x.abs()));
        assert!(peak > 0.05, "a tone, not silence (peak {peak})");
    }

    #[test]
    fn wav_pcm_and_rates() {
        let tone: Vec<f32> = (0..1600).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect();
        let w = wav_bytes(&tone).unwrap();
        let back = decode(&w, None).unwrap();
        assert_eq!(back.len(), 1600);
        assert!((back[100] - tone[100]).abs() < 1e-3);
        let pcm: Vec<u8> = tone.iter().flat_map(|s| ((s * 32767.0) as i16).to_le_bytes()).collect();
        assert_eq!(decode(&pcm, Some("audio/L16; rate=48000")).unwrap().len(), 1600 / 3);
        assert_eq!(decode(&pcm, Some("audio/l16")).unwrap().len(), 1600);
        let e = decode(b"\x00\x01\x02\x03", Some("application/octet-stream")).unwrap_err();
        assert!(e.is::<Unsupported>());
    }

    #[test]
    fn m4a_and_mp3_from_the_phone() {
        one_second(&decode(M4A, Some("audio/mp4")).unwrap());
        one_second(&decode(M4A, None).unwrap());
        one_second(&decode(MP3, Some("audio/mpeg")).unwrap());
        one_second(&decode(MP3, None).unwrap());
        one_second(&decode_declared(M4A, Some("audio/x-m4a")).unwrap());
    }

    #[test]
    fn seek_back_from_a_trailing_iphone_index_without_a_pipe() {
        let bytes = include_bytes!("../tests/data/tone-tail.m4a");
        let mdat = bytes.windows(4).position(|b| b == b"mdat").unwrap();
        let moov = bytes.windows(4).position(|b| b == b"moov").unwrap();
        assert!(mdat < moov);
        // Put the index beyond a probe buffer without adding a large fixture
        // or changing any chunk offsets in the preceding media data.
        let mut padded = bytes[..moov - 4].to_vec();
        let size = 256 * 1024u32;
        padded.extend(size.to_be_bytes());
        padded.extend(b"free");
        padded.resize(moov - 4 + size as usize, 0);
        padded.extend(&bytes[moov - 4..]);
        one_second(&decode(&padded, None).unwrap());
    }

    #[test]
    fn flac_and_adts_by_signature_and_media_type() {
        let flac = include_bytes!("../tests/data/tone-1s.flac");
        one_second(&decode(flac, None).unwrap());
        one_second(&decode_declared(flac, Some("audio/flac")).unwrap());
        // ADTS contains all 48 AAC frames but no gapless metadata.
        let adts = include_bytes!("../tests/data/tone-1s.aac");
        assert_eq!(decode(adts, None).unwrap().len(), 16_384);
        assert_eq!(decode_declared(adts, Some("audio/aac")).unwrap().len(), 16_384);
    }

    #[test]
    fn only_audible_frames_count_toward_the_budget() {
        let short = include_bytes!("../tests/data/tone-5ms.m4a");
        for (bytes, expected) in [(M4A, 16_000), (MP3, 16_000), (&short[..], 80)] {
            assert_eq!(decode_with_limit(bytes, None, expected).unwrap().len(), expected);
            let err = decode_with_limit(bytes, None, expected - 1).unwrap_err();
            assert!(err.is::<TooLong>());
        }
    }

    #[test]
    fn a_declared_type_must_be_one_of_the_formats_and_match_the_body() {
        let w = wav_bytes(&[0.1; 160]).unwrap();
        assert!(decode_declared(&w, Some("audio/wav")).is_ok());
        for ct in [None, Some(""), Some("text/plain"), Some("application/octet-stream"), Some("multipart/form-data")] {
            let e = decode_declared(&w, ct).unwrap_err();
            assert!(e.is::<Unsupported>(), "{ct:?}: {e}");
        }
        assert!(decode_declared(M4A, Some("audio/wav")).is_err(), "an M4A sent as WAV");
        assert!(decode_declared(&w, Some("audio/mpeg")).is_err(), "a WAV sent as MP3");
    }

    #[test]
    fn rates_outside_the_range_are_refused_before_any_allocation() {
        let pcm = vec![0u8; 3200];
        for ct in ["audio/L16; rate=1", "audio/L16; rate=0", "audio/L16; rate=7999", "audio/L16; rate=192001", "audio/L16; rate=x"] {
            assert!(decode(&pcm, Some(ct)).is_err(), "{ct}");
        }
        assert!(decode(&pcm, Some("audio/L16; rate=8000")).is_ok());
        assert!(decode(&pcm, Some("audio/L16; rate=192000")).is_ok());
        // a WAV that claims 1 Hz
        let mut w = wav_bytes(&[0.1; 160]).unwrap();
        w[24..28].copy_from_slice(&1u32.to_le_bytes());
        w[28..32].copy_from_slice(&2u32.to_le_bytes());
        let e = decode(&w, None).unwrap_err();
        assert!(e.is::<Unsupported>(), "{e}");
    }

    #[test]
    fn a_wav_header_cannot_claim_more_than_the_body_holds() {
        let mut w = wav_bytes(&[0.1; 160]).unwrap();
        // the data chunk says 4 GB
        let data = w.windows(4).position(|x| x == b"data").unwrap();
        w[data + 4..data + 8].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        assert!(decode(&w, None).is_err());
    }

    #[test]
    fn longer_than_the_limit_is_refused() {
        assert!(check_limit(MAX_SECONDS * 8_000, 8_000, MAX_SAMPLES).is_ok());
        assert!(check_limit(FILE_SAMPLES as u64 / 2 + 1, 8_000, FILE_SAMPLES).is_err());
    }

    #[test]
    fn ogg_opus_decodes_from_memory_or_the_open_file() {
        let dir = std::env::temp_dir().join(format!("nurvoice-audio-in-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.opus");
        let tone: Vec<f32> = (0..16_000).map(|i| ((i as f32) * 0.05).sin() * 0.5).collect();
        opusfile::write(&path, &tone).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let back = decode(&bytes, Some("audio/ogg")).unwrap();
        assert_eq!(back.len(), tone.len());
        assert_eq!(decode_file(&path).unwrap(), back);
        assert!(ogg_opus(Cursor::new(&bytes), 0).is_err());
        // a synced track file, whatever its format
        let m4a = dir.join("blob");
        std::fs::write(&m4a, M4A).unwrap();
        one_second(&read_file(&m4a).unwrap());
        assert_eq!(read_file(&path).unwrap().len(), tone.len());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ogg_keeps_one_serial_and_stops_at_the_first_link() {
        let a = include_bytes!("../tests/data/two-opus.ogg");
        let b = include_bytes!("../tests/data/opus-vorbis.ogg");
        // The selected track carries a tone; the other track is silent.
        for bytes in [&a[..], &b[..]] {
            let tone = decode_with_limit(bytes, None, 16_000).unwrap();
            assert_eq!(tone.len(), 16_000);
            assert!(tone.iter().any(|s| s.abs() > 0.05));
            assert!(decode_with_limit(bytes, None, 15_999).unwrap_err().is::<TooLong>());
        }
        let chained = [&a[..], &b[..]].concat();
        assert_eq!(decode(&chained, None).unwrap(), decode(a, None).unwrap());
    }

    #[test]
    fn sniffing() {
        assert_eq!(Format::sniff(M4A), Some(Format::Mp4));
        assert_eq!(Format::sniff(MP3), Some(Format::Mp3));
        assert_eq!(Format::sniff(&[0xFF, 0xF1, 0x50]), Some(Format::Aac));
        assert_eq!(Format::sniff(&[0xFF, 0xFB, 0x90]), Some(Format::Mp3));
        assert_eq!(Format::sniff(b"\x00\x00"), None);
    }

    #[test]
    fn decoded_audio_is_bounded_by_its_output_not_by_the_declared_rate() {
        // the 1 s fixtures give 16000 samples: a smaller budget stops them
        assert!(compressed_within(M4A, "m4a", 8_000).is_err());
        assert!(compressed_within(MP3, "mp3", 8_000).is_err());
        one_second(&compressed_within(M4A, "m4a", 17_000).unwrap());
        one_second(&compressed_within(MP3, "mp3", 17_000).unwrap());
    }

    #[test]
    fn a_stream_keeps_one_sample_rate() {
        let mut rate = None;
        assert!(packet_rate(&mut rate, 4_000).is_err(), "below the range");
        assert_eq!(rate, None);
        assert_eq!(packet_rate(&mut rate, 44_100).unwrap(), 44_100);
        assert_eq!(packet_rate(&mut rate, 44_100).unwrap(), 44_100);
        let e = packet_rate(&mut rate, 8_000).unwrap_err();
        assert!(e.downcast_ref::<Unsupported>().is_some(), "{e}");
        // a rate the container declares is held to as well
        let mut declared = Some(22_050);
        assert!(packet_rate(&mut declared, 44_100).is_err());
    }

    #[test]
    fn resampling_in_pieces_gives_what_resampling_the_whole_gives() {
        let x: Vec<f32> = (0..10_000).map(|i| ((i as f32) * 0.013).sin()).collect();
        for (from, piece) in [(44_100, 1024), (48_000, 1152), (8_000, 333), (16_000, 1000), (22_050, 1)] {
            let mut r = Resampler::new(from).unwrap();
            for p in x.chunks(piece) {
                r.push(p);
            }
            let mut whole = Resampler::new(from).unwrap();
            whole.push(&x);
            let whole = whole.finish();
            let pieces = r.finish();
            assert_eq!(pieces.len(), whole.len(), "{from}");
            assert!(pieces.iter().zip(&whole).all(|(a, b)| (a - b).abs() < 1e-5), "{from}");
        }
    }

    #[test]
    fn resampling_keeps_the_length_in_time() {
        for rate in [8_000, 16_000, 44_100, 48_000, 48_001, 192_000] {
            let mut r = Resampler::new(rate).unwrap();
            r.push(&vec![0.5; rate as usize]);
            assert_eq!(r.finish().len(), RATE as usize, "{rate} Hz");
        }
    }

    #[test]
    fn downsampling_filters_out_the_twelve_khz_alias() {
        // A 12 kHz tone sampled at 48 kHz is a repeating four-sample wave.
        let pcm: Vec<u8> = [0i16, 4096, 0, -4096].into_iter().cycle().take(48_000)
            .flat_map(i16::to_le_bytes).collect();
        let out = decode(&pcm, Some("audio/L16;rate=48000")).unwrap();
        assert_eq!(out.len(), 16_000);
        // Ignore the filter transients at the two ends of the recording.
        let peak = out[320..15_680].iter().fold(0.0f32, |p, x| p.max(x.abs()));
        assert!(peak < 1e-4, "4 kHz alias: {peak}");
    }
}
