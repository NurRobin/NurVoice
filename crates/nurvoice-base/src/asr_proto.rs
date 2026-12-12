//! Protocol between nurvoiced and its transcription child process (`nurvoice-asr`).
//!
//! The child holds exactly one loaded model; ending the process frees all of its
//! memory, including VRAM. Wire format over the child's stdin/stdout:
//! - parent to child: one JSON line per [`Request`]; `Transcribe` is followed by
//!   `n_samples` little-endian f32 (16 kHz mono).
//! - child to parent: one JSON line per [`Response`], one per `Preload` or
//!   `Transcribe`. `Abort` gets no response of its own: the running
//!   `Transcribe` ends with [`Response::Aborted`].
//!
//! [`serve`] is the child's side. A reader thread owns stdin so that `Abort`
//! arrives while a transcription runs; it sets the flag the engine polls.
//! The same loop drives the real engines and the test stub.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

/// Only background children lower CPU and I/O priority before model load.
pub const BACKGROUND_ENV: &str = "NURVOICE_ASR_BACKGROUND";

/// Parameters of one transcription run. Stored with every transcript version so a
/// re-transcription can be compared with the original.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrParams {
    /// Language code; `None` means auto-detect.
    pub language: Option<String>,
    pub beam_size: u32,
    pub initial_prompt: Option<String>,
    /// Path to a ggml Silero VAD model; `None` disables VAD.
    pub vad_model: Option<String>,
    /// Threads for Whisper; 0: the engine picks (`cpu_threads` on the
    /// processor, `GPU_THREADS` next to a GPU).
    pub threads: u32,
}

impl Default for AsrParams {
    fn default() -> Self {
        Self { language: None, beam_size: 1, initial_prompt: None, vad_model: None, threads: 0 }
    }
}

/// Most threads Whisper gets on the processor by itself: beyond this it
/// gains little and keeps everything else on the machine waiting.
pub const MAX_CPU_THREADS: u32 = 8;

/// Threads Whisper gets next to a GPU, where they only feed the card.
pub const GPU_THREADS: u32 = 4;

/// Threads for Whisper on the processor: one per physical core, up to
/// `MAX_CPU_THREADS`. A second thread per core (SMT) makes it slower
/// (6 s audio, 8 cores: 4 threads 8.9 s, 8 threads 4.8 s, 16 threads 6.0 s).
pub fn cpu_threads() -> u32 {
    physical_cores().clamp(1, MAX_CPU_THREADS)
}

/// `threads` as configured, or the engine's choice for 0.
pub fn effective_threads(threads: u32, on_gpu: bool) -> u32 {
    match threads {
        0 if on_gpu => GPU_THREADS,
        0 => cpu_threads(),
        n => n,
    }
}

/// Physical cores. Linux counts the distinct core sibling sets in sysfs;
/// elsewhere the logical processors, halved on Windows where nearly every
/// x86 processor runs two threads per core (macOS on Apple silicon has one).
fn physical_cores() -> u32 {
    let logical = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    #[cfg(target_os = "linux")]
    {
        let mut sets = std::collections::HashSet::new();
        if let Ok(dir) = std::fs::read_dir("/sys/devices/system/cpu") {
            for e in dir.flatten() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if !name.strip_prefix("cpu").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
                    continue;
                }
                if let Ok(s) = std::fs::read_to_string(e.path().join("topology/core_cpus_list"))
                    .or_else(|_| std::fs::read_to_string(e.path().join("topology/thread_siblings_list")))
                {
                    sets.insert(s.trim().to_string());
                }
            }
        }
        if !sets.is_empty() {
            return (sets.len() as u32).min(logical);
        }
        logical
    }
    #[cfg(windows)]
    {
        if logical >= 4 { logical / 2 } else { logical }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        logical
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    /// Who speaks: set only by a diarization engine (Sortformer), whose
    /// segments carry no text; numbered from 0 in the engine's order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<u32>,
}

impl Segment {
    /// A transcript segment (no speaker).
    pub fn new(start_ms: i64, end_ms: i64, text: impl Into<String>) -> Self {
        Self { start_ms, end_ms, text: text.into(), speaker: None }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Transcript {
    pub text: String,
    pub segments: Vec<Segment>,
    pub elapsed: Duration,
}

/// What an engine can do; the settings offer only what the loaded model supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    /// The language can be fixed (`AsrParams::language`); otherwise the model detects it.
    pub language_select: bool,
    /// `AsrParams::initial_prompt` is used.
    pub prompt: bool,
    /// `AsrParams::beam_size` above 1 is used.
    pub beam: bool,
    /// Segments carry real timestamps.
    pub timestamps: bool,
    pub translate: bool,
    /// Longest audio the engine takes in one piece; `None`: no limit.
    pub max_secs: Option<u32>,
}

/// Engine output before the child adds timing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Raw {
    pub text: String,
    pub segments: Vec<Segment>,
}

/// A speech recognition engine inside the child process.
pub trait Engine {
    /// Transcribe 16 kHz mono samples. Returns [`Aborted`] as the error when
    /// `abort` became true before the result was complete.
    fn transcribe(&mut self, samples: &[f32], params: &AsrParams, abort: &AtomicBool) -> Result<Raw>;
    fn caps(&self) -> Caps;
}

#[derive(Debug)]
pub struct Aborted;

impl std::fmt::Display for Aborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("transcription aborted")
    }
}

impl std::error::Error for Aborted {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Load the model now; answered with `Loaded`.
    Preload,
    /// Followed by `n_samples` little-endian f32. Loads the model if needed.
    Transcribe { params: AsrParams, n_samples: usize },
    /// Stop the running transcription; it answers `Aborted`. Ignored when idle.
    Abort,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    /// `load_ms` is 0 when the model was already loaded.
    Loaded { load_ms: u64, caps: Caps },
    Done { text: String, segments: Vec<Segment>, elapsed_ms: u64 },
    Aborted,
    Error(String),
}

/// Writes one message as a JSON line (without flushing).
pub fn write_msg<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    serde_json::to_writer(&mut *w, msg)?;
    w.write_all(b"\n")?;
    Ok(())
}

/// Reads one JSON line; `None` at end of stream.
pub fn read_msg<R: BufRead, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<Option<T>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    // the start is enough to see what it was; a result line carries the whole transcript, which a log must not get
    Ok(Some(serde_json::from_str(&line).with_context(|| {
        let line = line.trim();
        let head: String = line.chars().take(60).collect();
        format!("bad message ({} bytes): {head}", line.len())
    })?))
}

pub fn write_samples<W: Write>(w: &mut W, samples: &[f32]) -> Result<()> {
    let bytes: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    w.write_all(&bytes)?;
    Ok(())
}

/// Most samples one message may announce: a day of audio at 16 kHz. A
/// length beyond it is a broken stream, not a recording, and must not be
/// allocated on its word.
pub const MAX_SAMPLES: usize = 16_000 * 60 * 60 * 24;

pub fn read_samples<R: Read>(r: &mut R, n: usize) -> Result<Vec<f32>> {
    if n > MAX_SAMPLES {
        bail!("{n} samples announced, more than a day of audio");
    }
    let mut bytes = vec![0u8; n * 4];
    r.read_exact(&mut bytes)?;
    Ok(bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect())
}

/// Child side of the protocol: answers requests from `input` on `output` until
/// `input` ends (the parent closed it, which is how it unloads the model).
/// `load` runs on the first `Preload` or `Transcribe`; its error is reported to
/// the parent and retried on the next request.
pub fn serve<R, W, L>(input: R, mut output: W, mut load: L) -> Result<()>
where
    R: Read + Send + 'static,
    W: Write,
    L: FnMut() -> Result<Box<dyn Engine>>,
{
    let abort = Arc::new(AtomicBool::new(false));
    let (jobs_tx, jobs) = channel::<Result<(Request, Vec<f32>)>>();
    let flag = abort.clone();
    std::thread::Builder::new().name("asr-stdin".into()).spawn(move || {
        let mut input = BufReader::new(input);
        loop {
            let msg = match read_msg::<_, Request>(&mut input) {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(e) => {
                    let _ = jobs_tx.send(Err(e));
                    break;
                }
            };
            let job = match msg {
                Request::Abort => {
                    flag.store(true, Ordering::Relaxed);
                    continue;
                }
                Request::Transcribe { n_samples, .. } => {
                    let samples = match read_samples(&mut input, n_samples) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = jobs_tx.send(Err(e));
                            break;
                        }
                    };
                    // an Abort meant for an earlier job must not stop this one; the
                    // parent sends Abort only after a Transcribe, so stream order decides
                    flag.store(false, Ordering::Relaxed);
                    (msg, samples)
                }
                Request::Preload => (msg, Vec::new()),
            };
            if jobs_tx.send(Ok(job)).is_err() {
                break;
            }
        }
        // the parent is gone: nobody waits for the running transcription
        flag.store(true, Ordering::Relaxed);
    })?;

    let mut engine: Option<Box<dyn Engine>> = None;
    let mut ensure = |engine: &mut Option<Box<dyn Engine>>| -> Result<u64> {
        if engine.is_some() {
            return Ok(0);
        }
        let t0 = Instant::now();
        *engine = Some(load()?);
        Ok(t0.elapsed().as_millis().max(1) as u64)
    };
    for job in jobs {
        let (req, samples) = job?;
        let resp = match req {
            Request::Preload => match ensure(&mut engine) {
                Ok(load_ms) => Response::Loaded { load_ms, caps: engine.as_ref().unwrap().caps() },
                Err(e) => Response::Error(format!("{e:#}")),
            },
            Request::Transcribe { params, .. } => match ensure(&mut engine) {
                Err(e) => Response::Error(format!("{e:#}")),
                Ok(_) => {
                    let t0 = Instant::now();
                    match engine.as_mut().unwrap().transcribe(&samples, &params, &abort) {
                        Ok(raw) => Response::Done {
                            text: raw.text,
                            segments: raw.segments,
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                        },
                        Err(e) if e.is::<Aborted>() => Response::Aborted,
                        Err(e) => Response::Error(format!("{e:#}")),
                    }
                }
            },
            Request::Abort => bail!("Abort is handled by the reader"),
        };
        write_msg(&mut output, &resp)?;
        output.flush()?;
    }
    Ok(())
}

/// Turns a response to `Transcribe` into a result for the parent.
pub fn transcript_from(resp: Response) -> Result<Transcript> {
    match resp {
        Response::Done { text, segments, elapsed_ms } => {
            Ok(Transcript { text, segments, elapsed: Duration::from_millis(elapsed_ms) })
        }
        Response::Aborted => Err(Aborted.into()),
        Response::Error(e) => Err(anyhow!(e)),
        Response::Loaded { .. } => Err(anyhow!("unexpected response Loaded")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc::{Receiver, Sender};

    #[test]
    fn whisper_threads_follow_the_cores_unless_configured() {
        let auto = cpu_threads();
        assert!((1..=MAX_CPU_THREADS).contains(&auto), "{auto}");
        assert!(auto <= std::thread::available_parallelism().map_or(1, |n| n.get() as u32));
        assert_eq!(effective_threads(0, false), auto);
        assert_eq!(effective_threads(0, true), GPU_THREADS);
        // a configured number wins, also beyond the cap
        assert_eq!(effective_threads(12, false), 12);
        assert_eq!(effective_threads(2, true), 2);
        assert_eq!(AsrParams::default().threads, 0);
    }

    /// Returns "n samples" or waits for the abort flag when the first sample is negative.
    struct Fake;

    impl Engine for Fake {
        fn transcribe(&mut self, samples: &[f32], _: &AsrParams, abort: &AtomicBool) -> Result<Raw> {
            if samples.first().is_some_and(|s| *s < 0.0) {
                while !abort.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                return Err(Aborted.into());
            }
            Ok(Raw { text: format!("{} samples", samples.len()), segments: vec![] })
        }
        fn caps(&self) -> Caps {
            Caps { language_select: true, prompt: false, beam: false, timestamps: false, translate: false, max_secs: Some(60) }
        }
    }

    fn request(req: &Request, samples: &[f32]) -> Vec<u8> {
        let mut b = Vec::new();
        write_msg(&mut b, req).unwrap();
        write_samples(&mut b, samples).unwrap();
        b
    }

    fn responses(out: &[u8]) -> Vec<Response> {
        let mut r = Cursor::new(out);
        std::iter::from_fn(|| read_msg(&mut r).unwrap()).collect()
    }

    #[test]
    fn preload_transcribe_and_load_once() {
        let params = AsrParams::default();
        let mut input = request(&Request::Preload, &[]);
        input.extend(request(&Request::Transcribe { params: params.clone(), n_samples: 3 }, &[0.1, 0.2, 0.3]));
        input.extend(request(&Request::Preload, &[]));
        let mut out = Vec::new();
        let mut loads = 0;
        serve(Cursor::new(input), &mut out, || {
            loads += 1;
            Ok(Box::new(Fake))
        })
        .unwrap();
        assert_eq!(loads, 1);
        let r = responses(&out);
        assert!(matches!(&r[0], Response::Loaded { load_ms, caps } if *load_ms > 0 && caps.max_secs == Some(60)));
        assert!(matches!(&r[1], Response::Done { text, .. } if text == "3 samples"));
        assert!(matches!(&r[2], Response::Loaded { load_ms: 0, .. }));
    }

    #[test]
    fn load_error_is_reported_and_retried() {
        let mut input = request(&Request::Preload, &[]);
        input.extend(request(&Request::Preload, &[]));
        let mut out = Vec::new();
        let mut first = true;
        serve(Cursor::new(input), &mut out, || {
            if std::mem::take(&mut first) { Err(anyhow!("unknown engine 'x'")) } else { Ok(Box::new(Fake)) }
        })
        .unwrap();
        let r = responses(&out);
        assert!(matches!(&r[0], Response::Error(e) if e.contains("unknown engine")));
        assert!(matches!(&r[1], Response::Loaded { .. }));
    }

    /// Input fed through a channel, so the test decides when each request arrives.
    struct Pipe(Receiver<Vec<u8>>, Vec<u8>);

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(b) => self.1 = b,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    struct Out(Sender<Response>, Vec<u8>);

    impl Write for Out {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.1.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            for r in responses(&std::mem::take(&mut self.1)) {
                let _ = self.0.send(r);
            }
            Ok(())
        }
    }

    #[test]
    fn abort_stops_the_running_job_and_not_the_next() {
        let (in_tx, in_rx) = channel();
        let (out_tx, out_rx) = channel();
        let child = std::thread::spawn(move || serve(Pipe(in_rx, vec![]), Out(out_tx, vec![]), || Ok(Box::new(Fake))));
        let params = AsrParams::default();
        // a stale Abort while idle is forgotten by the next job
        in_tx.send(request(&Request::Abort, &[])).unwrap();
        in_tx.send(request(&Request::Transcribe { params: params.clone(), n_samples: 1 }, &[0.5])).unwrap();
        assert!(matches!(out_rx.recv().unwrap(), Response::Done { .. }));
        // a job that only ends when aborted
        in_tx.send(request(&Request::Transcribe { params: params.clone(), n_samples: 1 }, &[-1.0])).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        in_tx.send(request(&Request::Abort, &[])).unwrap();
        assert!(matches!(out_rx.recv_timeout(Duration::from_secs(5)).unwrap(), Response::Aborted));
        in_tx.send(request(&Request::Transcribe { params, n_samples: 2 }, &[0.5, 0.5])).unwrap();
        assert!(matches!(out_rx.recv().unwrap(), Response::Done { text, .. } if text == "2 samples"));
        drop(in_tx);
        child.join().unwrap().unwrap();
    }

    #[test]
    fn closed_input_aborts_the_running_job() {
        let (in_tx, in_rx) = channel();
        let (out_tx, out_rx) = channel();
        let child = std::thread::spawn(move || serve(Pipe(in_rx, vec![]), Out(out_tx, vec![]), || Ok(Box::new(Fake))));
        in_tx.send(request(&Request::Transcribe { params: AsrParams::default(), n_samples: 1 }, &[-1.0])).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        drop(in_tx);
        assert!(matches!(out_rx.recv_timeout(Duration::from_secs(5)).unwrap(), Response::Aborted));
        child.join().unwrap().unwrap();
    }
}
