//! Transport for `nurvoice_base::ipc`: JSON lines over a local socket (Unix
//! socket file on Linux and macOS, named pipe on Windows), via `interprocess`.
//!
//! The server is a blocking accept thread plus one thread per connection, so
//! an idle daemon sleeps in `accept` without waking up. The client is
//! synchronous; one connection carries any number of calls in sequence.
//!
//! A connection that sends `Subscribe` becomes an event stream: its thread
//! writes every event the handler hands it and reads nothing more (reading
//! and writing one named pipe from two threads would serialize on Windows).
//! A client that went away is noticed at the next event.
//!
//! Windows: the pipe is named after the user's SID, carries a DACL for that
//! user only, and both client and a second daemon check its owner before
//! trusting it (module `win`). Named pipes have no read timeouts, so there
//! the client waits for an answer on a short-lived thread.

mod local;
pub use local::LocalApi;

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use interprocess::local_socket::traits::{Listener as _, Stream as _};
use interprocess::local_socket::{GenericFilePath, ListenerOptions, Name, Stream, ToFsName};
use nurvoice_base::ipc::{
    self, AccelTestResult, Event, GpuReport, Handler, MicTestResult, Pong, Request, Response, StatusInfo, decode_event, decode_request,
    decode_response, encode_event, encode_request, encode_response,
};
use nurvoice_base::ports::InputDevice;
use serde_json::Value;

#[cfg(windows)]
pub mod win;

/// Explicit local recovery shared by the desktop clients. The caller must
/// obtain confirmation first; ordinary settings saves must never use this.
pub fn reset_config(path: &std::path::Path) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid config path"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

/// Address of the daemon for this user: `NURVOICE_SOCKET`, else the socket
/// file (Unix) or the named pipe with the user's SID (Windows).
pub fn default_addr() -> String {
    #[cfg(windows)]
    let sid = win::current_user_sid().map_err(|e| log::warn!("user SID: {e}")).ok();
    #[cfg(not(windows))]
    let sid: Option<String> = None;
    nurvoice_base::paths::socket_for(sid.as_deref())
}

/// SDDL of the pipe's security descriptor: `sid` owns it and is the only
/// entry of a protected DACL (no inherited entries), with full access.
pub fn owner_only_sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;;GA;;;{sid})")
}

/// Refuses a pipe another user created (Windows); elsewhere the socket file's
/// mode and directory protect it.
fn check_owner(stream: &Stream) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        #[allow(irrefutable_let_patterns)]
        if let Stream::NamedPipe(p) = stream
            && !win::owned_by_current_user(p.inner().as_handle())?
        {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe belongs to another user"));
        }
    }
    let _ = stream;
    Ok(())
}

/// Longest request or response line accepted; a transcript list stays far below.
const MAX_LINE: u64 = 16 << 20;

fn name(addr: &str) -> io::Result<Name<'_>> {
    addr.to_fs_name::<GenericFilePath>()
}

/// The client end of the daemon's socket or pipe (on Windows opened for
/// identification only, `win::connect_pipe`).
fn connect_stream(addr: &str) -> io::Result<Stream> {
    #[cfg(windows)]
    return win::connect_pipe(addr);
    #[cfg(not(windows))]
    Stream::connect(name(addr)?)
}

/// How long the daemon may take over a local HTTP call: a refresh asks every
/// device and waits for the slowest.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(30);

/// One HTTP call on the owner's socket (`/local/v1/...`): the status and the
/// JSON body. An error status is an answer, see [`local_error`]; `Err` means
/// that there was none.
pub fn local_call(addr: &str, method: &str, path: &str, body: Option<&Value>) -> io::Result<(u16, Value)> {
    let mut stream = connect_stream(addr)?;
    check_owner(&stream)?;
    for set in [Stream::set_recv_timeout, Stream::set_send_timeout] {
        match set(&stream, Some(LOCAL_TIMEOUT)) {
            // named pipes have no timeouts
            Err(e) if e.kind() != io::ErrorKind::Unsupported => return Err(e),
            _ => {}
        }
    }
    let body = body.map(Value::to_string).unwrap_or_default();
    let kind = if body.is_empty() { "" } else { "Content-Type: application/json\r\n" };
    write!(stream, "{method} {path} HTTP/1.0\r\nHost: localhost\r\n{kind}Content-Length: {}\r\n\r\n{body}", body.len())?;
    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    // an older daemon takes the line for an IPC request and keeps the connection
    reader.by_ref().take(4096).read_line(&mut response)?;
    if !response.starts_with("HTTP/") {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "the daemon does not support this call"));
    }
    reader.by_ref().take(MAX_LINE).read_to_string(&mut response)?;
    let answer = || {
        let (head, body) = response.split_once("\r\n\r\n")?;
        Some((head.split_whitespace().nth(1)?.parse().ok()?, serde_json::from_str(body).ok()?))
    };
    let (status, body): (u16, Value) = answer().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid response"))?;
    // versions that knew only the renewal say it in one word, later ones in an object
    if status == 404 && body["error"] == "unknown path" {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "the daemon does not support this call"));
    }
    Ok((status, body))
}

/// The message of an error answer of [`local_call`].
pub fn local_error(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or("the call failed")
}

/// The owner confirms a new device identity.
pub fn request_renewal(addr: &str) -> io::Result<()> {
    let confirm = serde_json::json!({"confirm":true});
    match local_call(addr, "POST", "/local/v1/devices/renew", Some(&confirm))? {
        (200, body) if body == serde_json::json!({"restart_required":true}) => Ok(()),
        _ => Err(io::Error::other("could not prepare a new identity; check the device list and node settings")),
    }
}

/// Reads one line into `buf` (cleared first); Ok(false) at the end of the stream.
fn read_line(r: &mut impl BufRead, buf: &mut String) -> io::Result<bool> {
    buf.clear();
    let n = r.take(MAX_LINE).read_line(buf)?;
    if n == 0 {
        return Ok(false);
    }
    if !buf.ends_with('\n') && n as u64 >= MAX_LINE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
    }
    Ok(true)
}

// ---------------------------------------------------------------- client

#[derive(Debug)]
pub enum ClientError {
    /// Nobody listens at the address: the daemon is not running.
    Unreachable(io::Error),
    /// The connection broke or timed out during a call.
    Io(io::Error),
    /// The answer was no valid response line or not the expected kind.
    Protocol(String),
    /// The daemon answered with an error.
    Daemon(ipc::Error),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Unreachable(e) => write!(f, "nurvoiced not reachable: {e}"),
            ClientError::Io(e) => write!(f, "nurvoiced connection: {e}"),
            ClientError::Protocol(e) => write!(f, "nurvoiced protocol: {e}"),
            ClientError::Daemon(e) => f.write_str(&e.message),
        }
    }
}

impl std::error::Error for ClientError {}

pub type Result<T> = std::result::Result<T, ClientError>;

/// How long a call may take before the client gives up.
pub fn default_timeout(req: &Request) -> Duration {
    Duration::from_secs(match req {
        Request::CaptureHotkey { timeout_secs } => u64::from((*timeout_secs).clamp(1, 60)) + 10,
        // the transcript of the test waits for the Whisper worker to load
        Request::MicTestStop => 70,
        // starts a child and loads a Whisper model; Vulkan compiles its shaders on first use
        Request::AccelTest { .. } => 300,
        // Waiting for an idle GPU can take much longer than decoding the file.
        Request::TranscribeFile { .. } => 24 * 60 * 60,
        // finds and reaches the other node, over a relay if need be
        Request::PairPeer { .. } => 100,
        // the provider gets `timeout_secs`, the answer needs a moment more
        Request::AiTest { config, .. } | Request::AiModels { config, .. } => {
            config.timeout_secs.clamp(5, nurvoice_base::ai::MAX_TIMEOUT_SECS) + 10
        }
        r if r.is_slow() => 15,
        _ => 5,
    })
}

pub struct Client {
    /// A failed call drops the connection. The next one reconnects rather
    /// than reading a late reply as its own.
    reader: Option<BufReader<Stream>>,
    line: String,
    addr: String,
    /// wait for answers on a thread instead of with a socket timeout
    read_thread: bool,
}

macro_rules! expect {
    ($resp:expr, $pat:pat => $out:expr) => {
        match $resp {
            $pat => Ok($out),
            other => Err(ClientError::Protocol(format!("unexpected answer {other:?}"))),
        }
    };
}

impl Client {
    /// Connects to the running daemon at the default address.
    pub fn connect() -> Result<Self> {
        Self::connect_to(&default_addr())
    }

    pub fn connect_to(addr: &str) -> Result<Self> {
        let stream = connect_stream(addr).map_err(ClientError::Unreachable)?;
        check_owner(&stream).map_err(ClientError::Unreachable)?;
        let reader = Some(BufReader::new(stream));
        Ok(Self { reader, line: String::new(), addr: addr.to_string(), read_thread: false })
    }

    /// Always wait for answers on a thread, as on Windows where named pipes
    /// have no timeouts; lets tests on other systems cover that path.
    #[doc(hidden)]
    pub fn with_read_thread(mut self) -> Self {
        self.read_thread = true;
        self
    }

    /// One request with its default timeout.
    pub fn call(&mut self, req: &Request) -> Result<Response> {
        self.call_timeout(req, default_timeout(req))
    }

    pub fn call_timeout(&mut self, req: &Request, timeout: Duration) -> Result<Response> {
        if self.reader.is_none() {
            let read_thread = self.read_thread;
            *self = Self::connect_to(&self.addr)?;
            self.read_thread = read_thread;
        }
        let r = self.exchange(req, timeout);
        if matches!(r, Err(ClientError::Io(_))) {
            self.reader = None;
        }
        r
    }

    fn exchange(&mut self, req: &Request, timeout: Duration) -> Result<Response> {
        let mut threaded = self.read_thread;
        let mut reader = self.reader.take().ok_or_else(|| ClientError::Io(io::ErrorKind::NotConnected.into()))?;
        // named pipes have no socket timeouts (Unsupported); a request line
        // is small enough that writing it never waits on the daemon
        for set in [Stream::set_recv_timeout, Stream::set_send_timeout] {
            match set(reader.get_ref(), Some(timeout)) {
                Err(e) if e.kind() == io::ErrorKind::Unsupported => threaded = true,
                Err(e) => return Err(ClientError::Io(e)),
                Ok(()) => {}
            }
        }
        let mut line = encode_request(req);
        line.push('\n');
        reader.get_mut().write_all(line.as_bytes()).map_err(ClientError::Io)?;
        if threaded && matches!(req, Request::TranscribeFile { .. }) {
            // A blocked pipe reader would keep the connection (and the job)
            // alive after timeout. Wait for the reply before starting a read.
            let start = std::time::Instant::now();
            while !readable(reader.get_ref()).map_err(ClientError::Io)? {
                let left = timeout.checked_sub(start.elapsed()).ok_or(ClientError::Io(io::ErrorKind::TimedOut.into()))?;
                thread::sleep(left.min(Duration::from_millis(50)));
            }
        }
        let got = if threaded {
            match read_line_within(reader, std::mem::take(&mut self.line), timeout) {
                Some((r, l, got)) => {
                    reader = r;
                    self.line = l;
                    got
                }
                // the thread keeps the reader until the late answer comes;
                // the call was marked stale and reconnects next time
                None => return Err(ClientError::Io(io::Error::new(io::ErrorKind::TimedOut, "no answer from nurvoiced in time"))),
            }
        } else {
            read_line(&mut reader, &mut self.line)
        };
        self.reader = Some(reader);
        if !got.map_err(ClientError::Io)? {
            return Err(ClientError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        decode_response(self.line.trim_end()).map_err(ClientError::Protocol)?.map_err(ClientError::Daemon)
    }

    pub fn ping(&mut self) -> Result<Pong> {
        expect!(self.call(&Request::Ping)?, Response::Pong(p) => p)
    }

    pub fn status(&mut self) -> Result<StatusInfo> {
        expect!(self.call(&Request::Status)?, Response::Status(s) => s)
    }

    pub fn list(&mut self, limit: u32) -> Result<Value> {
        expect!(self.call(&Request::list(limit))?, Response::Recordings(v) => v)
    }

    pub fn timeline(&mut self, id: i64) -> Result<Value> {
        expect!(self.call(&Request::Timeline { id })?, Response::Timeline(v) => v)
    }

    pub fn transcripts(&mut self, id: i64) -> Result<Value> {
        expect!(self.call(&Request::Transcripts { id })?, Response::Transcripts(v) => v)
    }

    /// Marks a recording local or shared for sync between own devices.
    pub fn set_share(&mut self, id: i64, mark: Option<nurvoice_base::ipc::ShareMark>) -> Result<()> {
        expect!(self.call(&Request::SetShare { id, mark })?, Response::Done => ())
    }

    pub fn transcribe_now(&mut self, id: Option<i64>) -> Result<()> {
        expect!(self.call(&Request::TranscribeNow { id })?, Response::Done => ())
    }

    pub fn retranscribe(&mut self, id: i64, params: Value) -> Result<()> {
        expect!(self.call(&Request::Retranscribe { id, params })?, Response::Done => ())
    }

    /// The next chord pressed on the grabbed keyboards, "" on Escape or timeout.
    pub fn capture_hotkey(&mut self, timeout_secs: u32) -> Result<String> {
        expect!(self.call(&Request::CaptureHotkey { timeout_secs })?, Response::Hotkey(h) => h)
    }

    /// "" records the configured microphone.
    pub fn mic_test_start(&mut self, mic: &str, gain_db: f64, denoise: bool) -> Result<()> {
        let req = Request::MicTestStart { mic: mic.to_string(), gain_db, denoise };
        expect!(self.call(&req)?, Response::Done => ())
    }

    pub fn mic_test_level(&mut self) -> Result<f64> {
        expect!(self.call(&Request::MicTestLevel)?, Response::Level(l) => l)
    }

    pub fn mic_test_stop(&mut self) -> Result<MicTestResult> {
        expect!(self.call(&Request::MicTestStop)?, Response::MicTest(r) => r)
    }

    pub fn list_microphones(&mut self) -> Result<Vec<InputDevice>> {
        expect!(self.call(&Request::ListMicrophones)?, Response::Microphones(m) => m)
    }

    pub fn gpu_info(&mut self) -> Result<Option<GpuReport>> {
        expect!(self.call(&Request::GpuInfo)?, Response::Gpu(g) => g)
    }

    /// The built-in test sentence through the child of `variant`; see `Request::AccelTest`.
    pub fn accel_test(&mut self, variant: &str, model: &str) -> Result<AccelTestResult> {
        let req = Request::AccelTest { variant: variant.into(), model: model.into() };
        expect!(self.call(&req)?, Response::AccelTest(r) => r)
    }

    pub fn shutdown(&mut self) -> Result<()> {
        expect!(self.call(&Request::Shutdown)?, Response::Done => ())
    }

    /// Turns this connection into an event stream. A daemon from before
    /// events answers with `ClientError::Daemon` (kind `InvalidArgs`); keep
    /// asking in intervals then.
    pub fn subscribe(self, levels: bool) -> Result<Events> {
        self.subscribe_as(levels, false)
    }

    /// `app`: as the app's window, which clicks on notifications go to
    /// (`Event::Open`).
    pub fn subscribe_as(mut self, levels: bool, app: bool) -> Result<Events> {
        let req = Request::Subscribe { levels, app };
        expect!(self.call(&req)?, Response::Done => ())?;
        let reader = self.reader.take().ok_or_else(|| ClientError::Io(io::ErrorKind::NotConnected.into()))?;
        // events come whenever they come: no timeout from here on
        for set in [Stream::set_recv_timeout, Stream::set_send_timeout] {
            match set(reader.get_ref(), None) {
                Err(e) if e.kind() != io::ErrorKind::Unsupported => return Err(ClientError::Io(e)),
                _ => {}
            }
        }
        Ok(Events { reader, line: String::new() })
    }
}

/// A subscribed connection (`Client::subscribe`).
pub struct Events {
    reader: BufReader<Stream>,
    line: String,
}

impl Events {
    /// Blocks until the next event; None when the daemon closed the stream
    /// (it stopped, or sent `Event::Lagged` first). Lines of event types this
    /// client does not know are skipped.
    pub fn next_event(&mut self) -> Result<Option<Event>> {
        loop {
            if !read_line(&mut self.reader, &mut self.line).map_err(ClientError::Io)? {
                return Ok(None);
            }
            let text = self.line.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(ev) = decode_event(text).map_err(ClientError::Protocol)? {
                return Ok(Some(ev));
            }
        }
    }
}

impl Iterator for Events {
    type Item = Result<Event>;

    /// Ends with the stream; an error ends it as well.
    fn next(&mut self) -> Option<Self::Item> {
        self.next_event().transpose()
    }
}

type LineRead<R> = (BufReader<R>, String, io::Result<bool>);

/// [`read_line`] on a thread, for streams without read timeouts. Gives the
/// reader and buffer back with the result, or None when `timeout` passes
/// first; the thread then ends once the stream delivers or closes.
fn read_line_within<R: Read + Send + 'static>(mut reader: BufReader<R>, mut buf: String, timeout: Duration) -> Option<LineRead<R>> {
    let (tx, rx) = mpsc::sync_channel(1);
    let spawned = thread::Builder::new().name("ipc-client-read".into()).spawn(move || {
        let got = read_line(&mut reader, &mut buf);
        let _ = tx.send((reader, buf, got));
    });
    if let Err(e) = spawned {
        log::warn!("ipc read thread: {e}");
        return None;
    }
    rx.recv_timeout(timeout).ok()
}

// ---------------------------------------------------------------- server

#[derive(Debug)]
pub enum BindError {
    /// Another daemon answers at this address.
    AlreadyRunning(String),
    Io(io::Error),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BindError::AlreadyRunning(a) => write!(f, "another nurvoiced is already running at {a}"),
            BindError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BindError {}

impl From<io::Error> for BindError {
    fn from(e: io::Error) -> Self {
        BindError::Io(e)
    }
}

/// A bound socket. Binding doubles as the single-instance lock: it fails with
/// `AlreadyRunning` while another daemon listens at the same address.
pub struct Server {
    listener: interprocess::local_socket::Listener,
    addr: String,
}

fn listen(addr: &str) -> io::Result<interprocess::local_socket::Listener> {
    let opts = ListenerOptions::new().name(name(addr)?);
    // only the owner may connect: the socket can start recordings
    #[cfg(target_os = "linux")]
    let opts = interprocess::os::unix::local_socket::ListenerOptionsExt::mode(opts, 0o600);
    #[cfg(windows)]
    let opts = interprocess::os::windows::local_socket::ListenerOptionsExt::security_descriptor(opts, win::owner_only_descriptor()?);
    opts.create_sync()
}

impl Server {
    pub fn bind(addr: &str) -> std::result::Result<Self, BindError> {
        #[cfg(unix)]
        if let Some(dir) = std::path::Path::new(addr).parent() {
            std::fs::create_dir_all(dir)?;
        }
        let listener = match listen(addr) {
            Ok(l) => l,
            // Windows refuses a second first instance of a pipe (PermissionDenied);
            // Unix leaves the socket file of a crashed daemon behind (AddrInUse)
            Err(e) if matches!(e.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied) => {
                if let Ok(other) = connect_stream(addr) {
                    // someone else's pipe under our name is no reason to step back quietly
                    check_owner(&other)?;
                    return Err(BindError::AlreadyRunning(addr.to_string()));
                }
                if !is_socket_file(addr) {
                    return Err(e.into());
                }
                log::info!("removing stale socket {addr}");
                std::fs::remove_file(addr)?;
                listen(addr)?
            }
            Err(e) => return Err(e.into()),
        };
        Ok(Self { listener, addr: addr.to_string() })
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Accepts connections on a thread named "ipc" and answers each on its own
    /// thread until the client hangs up. Returns at once.
    pub fn spawn(self, handler: Arc<dyn Handler>) -> io::Result<()> {
        thread::Builder::new().name("ipc".into()).spawn(move || self.serve(handler))?;
        Ok(())
    }

    /// The accept loop; never returns while the listener works.
    pub fn serve(self, handler: Arc<dyn Handler>) {
        self.listen_with(handler, None)
    }

    pub fn spawn_local<T: Handler + LocalApi>(self, handler: Arc<T>) -> io::Result<()> {
        thread::Builder::new().name("ipc".into()).spawn(move || self.listen_with(handler.clone(), Some(handler)))?;
        Ok(())
    }

    fn listen_with(self, handler: Arc<dyn Handler>, local: Option<Arc<dyn LocalApi>>) {
        loop {
            let stream = match self.listener.accept() {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("ipc accept: {e}");
                    // e.g. EMFILE; do not spin on a persistent error
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let h = handler.clone();
            let api = local.clone();
            if let Err(e) = thread::Builder::new().name("ipc-conn".into()).spawn(move || connection(stream, h, api)) {
                log::warn!("ipc connection thread: {e}");
            }
        }
    }
}

/// Probe without consuming a byte or starting a blocking pipe read. EOF is
/// distinct from an open connection with no data yet.
fn readable(stream: &Stream) -> io::Result<bool> {
    match stream {
        #[cfg(unix)]
        Stream::UdSocket(s) => {
            use std::os::fd::AsRawFd;
            let mut byte = 0u8;
            // SAFETY: the socket stays open and byte is writable for this call.
            let n = unsafe { libc::recv(s.inner().as_raw_fd(), (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
            match n {
                0 => Err(io::ErrorKind::UnexpectedEof.into()),
                -1 => {
                    let e = io::Error::last_os_error();
                    match e.kind() {
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(false),
                        _ => Err(e),
                    }
                }
                _ => Ok(true),
            }
        }
        #[cfg(windows)]
        Stream::NamedPipe(p) => {
            use std::os::windows::io::{AsHandle, AsRawHandle};
            use std::ptr::null_mut;
            let mut available = 0;
            // SAFETY: the pipe stays open; only the byte count is requested.
            let ok = unsafe {
                windows_sys::Win32::System::Pipes::PeekNamedPipe(
                    p.inner().as_handle().as_raw_handle(), null_mut(), 0, null_mut(), &mut available, null_mut(),
                )
            };
            if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(available != 0) }
        }
        #[allow(unreachable_patterns)]
        _ => Err(io::ErrorKind::Unsupported.into()),
    }
}

fn connection(stream: Stream, handler: Arc<dyn Handler>, mut api: Option<Arc<dyn LocalApi>>) {
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    loop {
        match read_line(&mut reader, &mut line) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                log::debug!("ipc read: {e}");
                return;
            }
        }
        if let Some(api) = api.take()
            && line.split_once(' ').is_some_and(|(_, rest)| rest.starts_with("/local/v1/"))
        {
            return local::serve(&line, &mut reader, &stream, &*api);
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let req = decode_request(text);
        if let Ok(Request::Subscribe { levels, app }) = req {
            match handler.subscribe(levels, app) {
                Ok(events) => return stream_events(&stream, events),
                Err(e) => {
                    let mut out = encode_response(Err(e));
                    out.push('\n');
                    if (&stream).write_all(out.as_bytes()).is_err() {
                        return;
                    }
                    continue;
                }
            }
        }
        let shutdown = matches!(req, Ok(Request::Shutdown));
        let outcome = req.and_then(|req| handler.handle_connected(req, &|| readable(&stream).is_ok()));
        let mut out = encode_response(outcome);
        out.push('\n');
        if (&stream).write_all(out.as_bytes()).and_then(|_| (&stream).flush()).is_err() {
            return;
        }
        if shutdown {
            return;
        }
    }
}

/// Confirms the subscription, then writes each event as a line until the
/// handler drops its sender or the client is gone (a write fails). Returning
/// closes the connection.
fn stream_events(stream: &Stream, events: mpsc::Receiver<Event>) {
    let mut w = io::BufWriter::new(stream);
    let mut out = encode_response(Ok(Response::Done));
    out.push('\n');
    if w.write_all(out.as_bytes()).and_then(|_| w.flush()).is_err() {
        return;
    }
    while let Ok(ev) = events.recv() {
        let mut line = encode_event(&ev);
        line.push('\n');
        if w.write_all(line.as_bytes()).is_err() {
            return;
        }
        // several events that came at once go out in one write
        let mut batch_ok = true;
        while let Ok(ev) = events.try_recv() {
            let mut line = encode_event(&ev);
            line.push('\n');
            if w.write_all(line.as_bytes()).is_err() {
                batch_ok = false;
                break;
            }
        }
        if !batch_ok || w.flush().is_err() {
            return;
        }
    }
}

/// A socket file exists at `addr`; never true for a named pipe.
fn is_socket_file(addr: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::symlink_metadata(addr).is_ok_and(|m| m.file_type().is_socket())
    }
    #[cfg(not(unix))]
    {
        let _ = addr;
        false
    }
}

/// Removes the socket file at `addr`; call when the daemon exits.
pub fn remove_socket(addr: &str) {
    if is_socket_file(addr) {
        let _ = std::fs::remove_file(addr);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_connection_test_waits_for_the_provider() {
        use nurvoice_base::ai::AiConfig;
        let test = |timeout_secs| Request::AiTest { config: AiConfig { timeout_secs, ..AiConfig::default() }, api_key: None };
        assert_eq!(default_timeout(&test(120)), Duration::from_secs(130));
        assert_eq!(default_timeout(&test(1)), Duration::from_secs(15));
        assert_eq!(default_timeout(&test(u64::MAX)), Duration::from_secs(1810));
        assert_eq!(default_timeout(&Request::Ping), Duration::from_secs(5));
    }

    use super::*;

    #[test]
    fn sddl_names_the_user_as_owner_and_only_entry() {
        assert_eq!(owner_only_sddl("S-1-5-21-1-2-3-1001"), "O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)");
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_from_before_a_local_call_is_told_from_one_that_refuses_it() {
        let dir = std::env::temp_dir().join(format!("nurvoice-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("d.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let answers = [r#"{"error":"unknown path"}"#, r#"{"error":{"code":"not_found","message":"no such device","type":"x"}}"#];
        let daemon = std::thread::spawn(move || {
            for body in answers {
                let mut s = BufReader::new(listener.accept().unwrap().0);
                let mut line = String::new();
                while line != "\r\n" {
                    line.clear();
                    s.read_line(&mut line).unwrap();
                }
                write!(s.get_mut(), "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let call = || local_call(path.to_str().unwrap(), "GET", "/local/v1/devices", None);
        assert_eq!(call().unwrap_err().kind(), io::ErrorKind::Unsupported);
        let (status, body) = call().unwrap();
        assert_eq!((status, local_error(&body)), (404, "no such device"));
        daemon.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_read_thread_returns_the_line_or_gives_up() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut w = &b;
        w.write_all(b"one\n").unwrap();
        let (r, buf, got) = read_line_within(BufReader::new(a), String::new(), Duration::from_secs(5)).unwrap();
        assert!(got.unwrap());
        assert_eq!(buf, "one\n");
        let t = std::time::Instant::now();
        assert!(read_line_within(r, buf, Duration::from_millis(50)).is_none());
        assert!(t.elapsed() < Duration::from_secs(2));
        // the abandoned thread ends when the stream closes
        drop(b);
    }
}
