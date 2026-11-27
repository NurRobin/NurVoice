//! Program provider: the configured executable without a shell, prompt and
//! transcript on stdin, the answer (JSON, possibly inside a CLI envelope) on
//! stdout, killed with its process group when the time is up.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nurvoice_base::ai::AiConfig;
use nurvoice_base::i18n::trf;

use crate::{Error, Result, snippet, timeout};

/// Larger answers are cut; a title and a summary are a few KB.
const STDOUT_MAX: u64 = 4 << 20;
const STDERR_MAX: u64 = 16 << 10;

/// What the program reads: the instructions, then the transcript.
pub(crate) fn input(instructions: &str, transcript: &str) -> String {
    format!("{instructions}\n\n--- Transcript ---\n{}\n", transcript.trim())
}

/// Where the program runs unless the caller names a folder: `ai-cwd` in the
/// data folder, which is closed to other users.
pub(crate) fn default_work_dir() -> PathBuf {
    nurvoice_base::paths::data_root().join("ai-cwd")
}

/// Makes `dir` an empty folder of this user alone and returns it. Agent CLIs
/// read settings, hooks and instructions from the folder they start in
/// (`.claude/settings.json`, `CLAUDE.md`, `AGENTS.md`), and in their
/// non-interactive mode without asking. In a folder others can write to,
/// like /tmp, that is their code running as this user.
fn prepare_work_dir(dir: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    if !dir.is_absolute() {
        return Err(Error::new(ErrorKind::InvalidInput, "not an absolute path"));
    }
    match std::fs::symlink_metadata(dir) {
        // a link or a file under the name is not ours to run in; removed, never followed
        Ok(m) if !m.is_dir() => std::fs::remove_file(dir)?,
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(Error::new(ErrorKind::AlreadyExists, "not a folder"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(Error::new(ErrorKind::PermissionDenied, "the folder belongs to another user"));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    // whatever an earlier run (or anyone before the folder was closed) left there
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// `cancel`: once set, the program and its children are killed.
pub(crate) fn run(
    cfg: &AiConfig,
    model: &str,
    instructions: &str,
    transcript: &str,
    work_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<String> {
    prepare_work_dir(work_dir).map_err(|e| {
        Error::Program(trf("working folder {folder}: {error}", &[("folder", &work_dir.display()), ("error", &e)]))
    })?;
    let args: Vec<String> = cfg.args.iter().map(|a| a.replace("{model}", model)).collect();
    let mut cmd = Command::new(cfg.command.trim());
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // not the daemon's working directory (CLIs like codex look for a
        // repository there) and not the shared temp folder either
        .current_dir(work_dir)
        .env("NO_COLOR", "1");
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // the daemon has no console on Windows; a console program would open one
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000 /* CREATE_NO_WINDOW */);
    let mut child = cmd.spawn().map_err(|e| Error::Program(trf("{program} does not start: {error}", &[("program", &cfg.command), ("error", &e)])))?;

    let stdin = child.stdin.take().expect("piped");
    let text = input(instructions, transcript);
    // a program that never reads stdin must not block us: write from a thread
    let writer = thread::Builder::new().name("ai-stdin".into()).spawn(move || {
        let mut stdin = stdin;
        let _ = stdin.write_all(text.as_bytes());
    });
    let read = |pipe: Option<Box<dyn Read + Send>>, max: u64| {
        thread::Builder::new().name("ai-pipe".into()).spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(max).read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>), STDOUT_MAX);
    let err = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>), STDERR_MAX);

    let deadline = Instant::now() + timeout(cfg);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) => {
                kill_group(&mut child);
                let _ = child.wait();
                return Err(Error::Cancelled);
            }
            Ok(None) if Instant::now() >= deadline => break None,
            // polls only while a program runs, never in the idle daemon
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(Error::Program(e.to_string())),
        }
    };
    let Some(status) = status else {
        kill_group(&mut child);
        let _ = child.wait();
        return Err(Error::Timeout);
    };
    let _ = writer.map(|w| w.join());
    // the pipes close when the program and its children are gone
    let stdout = out.ok().and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err.ok().and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        let why = if stderr.trim().is_empty() { snippet(&stdout, 300) } else { snippet(&stderr, 300) };
        return Err(Error::Program(trf("{program} ends with {status}: {why}", &[("program", &cfg.command), ("status", &status), ("why", &why)])));
    }
    if stdout.trim().is_empty() {
        return Err(Error::BadAnswer(trf("{program} prints nothing ({stderr})", &[("program", &cfg.command), ("stderr", &snippet(&stderr, 200))])));
    }
    Ok(stdout)
}

/// The program and everything it started (claude runs node, which may run more).
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // process_group(0) made the child the leader of a group with its own pid
        let pgid = child.id() as libc::pid_t;
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
    let _ = child.kill();
}
