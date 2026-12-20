//! Ogg/Opus storage for 16 kHz mono recordings (RFC 7845). Granule positions are
//! always counted at 48 kHz, so every 16 kHz sample counts three.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use ogg::{PacketReader, PacketWriteEndInfo, PacketWriter};
use opus::{Application, Bitrate, Channels, Decoder, Encoder};

use crate::audio::RATE;

const FRAME: usize = (RATE as usize) / 50; // 20 ms
const SERIAL: u32 = 0x4e56_4f31; // "NVO1"

/// Encode 16 kHz mono samples as Ogg/Opus (VOIP mode, 24 kbit/s VBR).
pub fn write(path: &Path, samples: &[f32]) -> Result<()> {
    let tmp = path.with_extension("opus.part");
    let write = || -> Result<()> {
        let mut w = Writer::create(&tmp)?;
        w.push(samples)?;
        w.finish()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    };
    let result = write();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

/// An Ogg/Opus file written while the recording runs. Each second of audio
/// handed over ends an Ogg page and reaches the file at once, so a crash
/// loses only what was not pushed yet ([`repair`] closes such a file). [`Writer::finish`]
/// writes the end of the stream; the result is the same file `write` makes.
pub struct Writer {
    enc: Encoder,
    w: PacketWriter<'static, BufWriter<File>>,
    pre_skip: u16,
    /// samples of the frame not encoded yet
    partial: Vec<f32>,
    /// frames encoded so far
    frames: usize,
    /// samples handed over so far
    samples: usize,
}

impl Writer {
    /// Creates the file and writes the stream headers.
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Self::new(File::create(path).with_context(|| format!("create {}", path.display()))?)
    }

    /// Writes the stream headers into a file the caller opened.
    pub fn new(file: File) -> Result<Self> {
        let mut enc = Encoder::new(RATE, Channels::Mono, Application::Voip)?;
        enc.set_bitrate(Bitrate::Bits(24_000))?;
        let pre_skip = (enc.get_lookahead()? as u16) * 3;

        let mut w = PacketWriter::new(BufWriter::new(file));
        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1);
        head.push(1);
        head.extend_from_slice(&pre_skip.to_le_bytes());
        head.extend_from_slice(&RATE.to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes());
        head.push(0);
        w.write_packet(head, SERIAL, PacketWriteEndInfo::EndPage, 0)?;

        let vendor = b"nurvoiced";
        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes());
        w.write_packet(tags, SERIAL, PacketWriteEndInfo::EndPage, 0)?;
        w.inner_mut().flush()?;
        Ok(Self { enc, w, pre_skip, partial: Vec::with_capacity(FRAME), frames: 0, samples: 0 })
    }

    /// Samples handed over so far.
    pub fn len(&self) -> usize {
        self.samples
    }

    pub fn is_empty(&self) -> bool {
        self.samples == 0
    }

    /// Encodes every whole frame of `samples`; the page ends with the last
    /// of them and goes to the file, so what was pushed is on disk.
    pub fn push(&mut self, mut samples: &[f32]) -> Result<()> {
        self.samples += samples.len();
        let mut whole = (self.partial.len() + samples.len()) / FRAME;
        while !samples.is_empty() {
            let take = (FRAME - self.partial.len()).min(samples.len());
            self.partial.extend_from_slice(&samples[..take]);
            samples = &samples[take..];
            if self.partial.len() == FRAME {
                whole -= 1;
                let frame = std::mem::take(&mut self.partial);
                self.packet(&frame, None, whole == 0)?;
                self.partial = frame;
                self.partial.clear();
            }
        }
        Ok(())
    }

    /// One frame; `last` carries the stream's final granule position,
    /// `end_page` closes the page (also every 50 frames, one second).
    fn packet(&mut self, frame: &[f32], last: Option<u64>, end_page: bool) -> Result<()> {
        let mut buf = [0u8; 4000];
        let n = self.enc.encode_float(frame, &mut buf)?;
        self.frames += 1;
        let (info, granule) = match last {
            Some(g) => (PacketWriteEndInfo::EndStream, g),
            None if end_page || self.frames.is_multiple_of(50) => (PacketWriteEndInfo::EndPage, (self.frames * FRAME) as u64 * 3),
            None => (PacketWriteEndInfo::NormalPacket, (self.frames * FRAME) as u64 * 3),
        };
        self.w.write_packet(buf[..n].to_vec(), SERIAL, info, granule)?;
        if info != PacketWriteEndInfo::NormalPacket {
            self.w.inner_mut().flush()?;
        }
        Ok(())
    }

    /// Ends the stream: the rest of the last frame and enough silence to
    /// flush the encoder's lookahead, the final granule marking the real
    /// end. Returns the number of samples.
    pub fn finish(mut self) -> Result<usize> {
        // extra frames flush the encoder lookahead, otherwise the tail is cut off
        let n_frames = (self.samples + self.pre_skip as usize / 3).div_ceil(FRAME).max(self.frames + 1);
        let granule = (self.samples as u64) * 3 + self.pre_skip as u64;
        let mut frame = std::mem::take(&mut self.partial);
        while self.frames < n_frames {
            frame.resize(FRAME, 0.0);
            let last = self.frames + 1 == n_frames;
            self.packet(&frame, last.then_some(granule), false)?;
            frame.clear();
        }
        let file = self.w.into_inner().into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        Ok(self.samples)
    }
}

/// Like [`read`], but a torn end (a crash while writing) ends the samples
/// instead of failing.
pub fn read_salvage(path: &Path) -> Result<Vec<f32>> {
    let mut stream = Stream::open(path)?;
    stream.tolerant = true;
    let mut out = Vec::new();
    let mut buf = vec![0f32; 5760];
    loop {
        let n = stream.fill(&mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// Consume exactly one physical page. Its length is trustworthy only after
/// PageParser has verified the CRC over the header, lacing table and payload.
fn valid_page(f: &mut impl Read) -> std::io::Result<bool> {
    let mut header = [0; 27];
    f.read_exact(&mut header)?;
    if !header.starts_with(b"OggS") {
        return Ok(false);
    }
    let Ok((mut page, count)) = ogg::reading::PageParser::new(header) else { return Ok(false) };
    let mut segments = vec![0; count];
    f.read_exact(&mut segments)?;
    let mut payload = vec![0; page.parse_segments(segments)];
    f.read_exact(&mut payload)?;
    Ok(page.parse_packet_data(payload).is_ok())
}

/// A torn last page permits partial recovery. A CRC-valid page beyond a
/// gap means repair would silently discard later audio. Check all tracks
/// before changing any of them, with at most one Ogg page in memory.
pub fn has_hidden_page(path: &Path) -> std::io::Result<bool> {
    use std::io::{BufRead, ErrorKind, SeekFrom};
    let mut f = BufReader::new(File::open(path)?);
    let mut gap = false;
    while !f.fill_buf()?.is_empty() {
        let start = f.stream_position()?;
        match valid_page(&mut f) {
            Ok(true) if gap => return Ok(true),
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {}
            Err(e) => return Err(e),
        }
        // Retry one byte past the candidate, never past its claimed end:
        // even a length that fits can skip the next real capture pattern.
        gap = true;
        f.seek(SeekFrom::Start(start + 1))?;
        f.skip_until(b'O')?;
        if f.fill_buf()?.is_empty() {
            break;
        }
        f.seek_relative(-1)?;
    }
    Ok(false)
}

/// Makes a file a [`Writer`] left behind (a crash, a power cut) whole again:
/// decodes what is readable, up to a torn last page, and writes it as a
/// finished file in its place. Returns the number of samples.
pub fn repair(path: &Path) -> Result<usize> {
    let mut stream = Stream::open(path)?;
    stream.tolerant = true;
    let tmp = path.with_extension("opus.repair");
    let mut w = Writer::create(&tmp)?;
    let mut buf = vec![0f32; 16_000];
    loop {
        let n = stream.fill(&mut buf)?;
        if n == 0 {
            break;
        }
        w.push(&buf[..n])?;
    }
    let n = w.finish()?;
    std::fs::rename(&tmp, path)?;
    Ok(n)
}

/// Decode an Ogg/Opus file written by `write` back to 16 kHz mono samples.
pub fn read(path: &Path) -> Result<Vec<f32>> {
    let mut stream = Stream::open(path)?;
    let mut out = Vec::new();
    let mut buf = vec![0f32; 5760];
    loop {
        let n = stream.fill(&mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// A file written by `write`, decoded packet by packet as the samples are
/// asked for: playback of a long recording holds a few milliseconds of it,
/// not the whole hour. Read one logical stream only: its EOS ends playback,
/// even if another link follows in a chained Ogg file.
pub struct Stream<R: Read + Seek = BufReader<File>> {
    packets: PacketReader<R>,
    serial: u32,
    dec: Decoder,
    /// the last decoded packet and how much of it is handed out
    buf: Vec<f32>,
    have: std::ops::Range<usize>,
    /// decoder output to drop at the start (the encoder's lookahead)
    skip: usize,
    /// samples decoded so far, the skipped ones included
    decoded: usize,
    /// the stream ended (the last packet decoded)
    end: bool,
    /// a page that cannot be read ends the stream instead of failing ([`repair`])
    tolerant: bool,
}

impl Stream {
    /// Reads the headers; the audio follows with `fill`.
    pub fn open(path: &Path) -> Result<Self> {
        Self::from_reader(BufReader::new(File::open(path)?)).with_context(|| format!("open {}", path.display()))
    }
}

impl<R: Read + Seek> Stream<R> {
    /// Accept an already open file or an in-memory upload without staging it on disk.
    pub fn from_reader(reader: R) -> Result<Self> {
        let mut packets = PacketReader::new(reader);
        // A multiplexed file starts with one BOS packet per logical stream.
        // Select the first supported Opus track, not just the first packet.
        let head = loop {
            let p = packets.read_packet()?.context("missing OpusHead")?;
            if !p.first_in_stream() {
                bail!("no mono or stereo Opus track (mapping family 0)");
            }
            if p.data.starts_with(b"OpusHead") && p.data.len() >= 19
                && matches!(p.data[9], 1 | 2) && p.data[18] == 0
            {
                break p;
            }
        };
        let serial = head.stream_serial();
        let skip = u16::from_le_bytes([head.data[10], head.data[11]]) as usize / 3;
        loop {
            let tags = packets.read_packet()?.context("missing OpusTags")?;
            if tags.stream_serial() == serial {
                if !tags.data.starts_with(b"OpusTags") {
                    bail!("missing OpusTags");
                }
                break;
            }
        }
        let dec = Decoder::new(RATE, Channels::Mono)?;
        Ok(Self { packets, serial, dec, buf: vec![0f32; 5760], have: 0..0, skip, decoded: 0, end: false, tolerant: false })
    }

    /// Writes the next samples (16 kHz mono) into `out` and returns how many;
    /// 0 at the end of the stream.
    pub fn fill(&mut self, out: &mut [f32]) -> Result<usize> {
        let mut n = 0;
        while n < out.len() {
            if self.have.is_empty() && !self.next_packet()? {
                break;
            }
            let take = (out.len() - n).min(self.have.len());
            out[n..n + take].copy_from_slice(&self.buf[self.have.start..self.have.start + take]);
            self.have.start += take;
            n += take;
        }
        Ok(n)
    }

    /// Decodes one packet into `buf`; false at the end.
    fn next_packet(&mut self) -> Result<bool> {
        while !self.end {
            let p = match self.packets.read_packet() {
                Ok(Some(p)) => p,
                Ok(None) => {
                    self.end = true;
                    break;
                }
                // a torn last page: what came before stays
                Err(_) if self.tolerant => {
                    self.end = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            if p.stream_serial() != self.serial {
                continue;
            }
            let got = match self.dec.decode_float(&p.data, &mut self.buf, false) {
                Ok(n) => n,
                Err(_) if self.tolerant => {
                    self.end = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            let first = self.decoded;
            self.decoded += got;
            // the last page's granule position marks the end; the rest is padding
            let mut stop = self.decoded;
            if p.last_in_stream() {
                self.end = true;
                stop = stop.min(p.absgp_page() as usize / 3);
            }
            let start = self.skip.max(first);
            if start < stop {
                self.have = start - first..stop - first;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_rename_removes_the_partial_file() {
        let path = std::env::temp_dir().join(format!("nv-rename-{}.opus", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        assert!(write(&path, &[0.1; 320]).is_err());
        assert!(!path.with_extension("opus.part").exists());
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn roundtrip_keeps_length_and_signal() {
        for n in [RATE as usize * 3 / 2 + 123, RATE as usize, 1] {
            roundtrip(n);
        }
    }

    fn roundtrip(n: usize) {
        let samples: Vec<f32> =
            (0..n).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.5).collect();
        let dir = std::env::temp_dir().join(format!("nurvoice-test-{}", std::process::id()));
        let p = dir.join(format!("a{n}.opus"));
        write(&p, &samples).unwrap();
        let back = read(&p).unwrap();
        assert_eq!(back.len(), samples.len());
        // in small pieces, as a playback pulls them, the same samples come out
        let mut stream = Stream::open(&p).unwrap();
        let mut pieces = Vec::new();
        let mut buf = [0f32; 97];
        loop {
            let k = stream.fill(&mut buf).unwrap();
            if k == 0 {
                break;
            }
            pieces.extend_from_slice(&buf[..k]);
        }
        assert_eq!(pieces, back);
        // written in uneven pieces while it runs: the same samples come back
        let q = dir.join(format!("w{n}.opus"));
        let mut w = Writer::create(&q).unwrap();
        for chunk in samples.chunks(733) {
            w.push(chunk).unwrap();
        }
        assert_eq!(w.finish().unwrap(), n);
        assert_eq!(read(&q).unwrap().len(), n);
        let energy = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32;
        if n > 1000 {
            let ratio = energy(&back) / energy(&samples);
            assert!((0.7..1.3).contains(&ratio), "energy ratio {ratio}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_file_cut_off_mid_recording_is_repaired() {
        let rate = RATE as usize;
        let samples: Vec<f32> = (0..rate * 5 + 77).map(|i| (i as f32 * 0.03).sin() * 0.4).collect();
        let dir = std::env::temp_dir().join(format!("nurvoice-repair-{}", std::process::id()));
        let p = dir.join("cut.opus");
        let mut w = Writer::create(&p).unwrap();
        w.push(&samples).unwrap();
        // the process dies here: no end of stream, the open frame is lost
        drop(w);
        let whole = std::fs::read(&p).unwrap();
        // ... and a power cut tore the last page
        std::fs::write(&p, &whole[..whole.len() - 40]).unwrap();
        assert!(!has_hidden_page(&p).unwrap());
        let n = repair(&p).unwrap();
        assert!((rate * 3..=rate * 5).contains(&n), "{n} samples kept of {}", samples.len());
        let back = read(&p).unwrap();
        assert_eq!(back.len(), n);
        assert!(back.iter().any(|v| v.abs() > 0.1));
        std::fs::remove_dir_all(dir).ok();
    }
}
