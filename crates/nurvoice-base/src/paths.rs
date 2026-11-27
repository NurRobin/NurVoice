//! Where NurVoice keeps its files. `NURVOICE_CONFIG` and `NURVOICE_DATA_DIR`
//! override the config file and the archive root on every platform (tests).
//!
//! | | config | data | log |
//! |---|---|---|---|
//! | Linux | `$XDG_CONFIG_HOME/nurvoice/config.toml` | `$XDG_DATA_HOME/nurvoice` | journal (crash reports: `<data>/crashes`) |
//! | Windows | `%APPDATA%\NurVoice\config.toml` | `%LOCALAPPDATA%\NurVoice` | `%LOCALAPPDATA%\NurVoice\logs` |
//! | macOS | `~/Library/Application Support/NurVoice/config.toml` | `~/Library/Application Support/NurVoice` | `~/Library/Logs/NurVoice` |
//!
//! Note files (vault) default to `~/NurVoice`, on Windows `%USERPROFILE%\NurVoice`.
//!
//! The IPC socket is `$XDG_RUNTIME_DIR/nurvoice.sock` on Linux,
//! `nurvoice.sock` in the data directory on macOS and the named pipe
//! `\\.\pipe\nurvoice-<user SID>` on Windows (`socket_for`).
//!
//! Base directories come from environment variables only, so this module needs
//! no OS API. The archive lives in the local, not the roaming, profile on Windows.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The process environment, injectable for tests.
trait Env {
    fn var(&self, key: &str) -> Option<OsString>;
}

struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, key: &str) -> Option<OsString> {
        std::env::var_os(key)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Os {
    Linux,
    Windows,
    Mac,
}

const OS: Os = if cfg!(windows) {
    Os::Windows
} else if cfg!(target_os = "macos") {
    Os::Mac
} else {
    Os::Linux
};

fn home(env: &dyn Env) -> PathBuf {
    PathBuf::from(env.var("HOME").unwrap_or_default())
}

/// `$XDG_*_HOME` or the fallback below `$HOME`, as the XDG spec says.
fn xdg(env: &dyn Env, var: &str, fallback: &str) -> PathBuf {
    env.var(var).map(PathBuf::from).unwrap_or_else(|| home(env).join(fallback))
}

fn mac_support(env: &dyn Env) -> PathBuf {
    home(env).join("Library/Application Support/NurVoice")
}

fn config_file_in(env: &dyn Env, os: Os) -> PathBuf {
    if let Some(p) = env.var("NURVOICE_CONFIG") {
        return PathBuf::from(p);
    }
    match os {
        Os::Linux => xdg(env, "XDG_CONFIG_HOME", ".config").join("nurvoice/config.toml"),
        Os::Windows => PathBuf::from(env.var("APPDATA").unwrap_or_default()).join("NurVoice").join("config.toml"),
        Os::Mac => mac_support(env).join("config.toml"),
    }
}

/// The real data directory, ignoring `NURVOICE_DATA_DIR`.
fn data_home(env: &dyn Env, os: Os) -> PathBuf {
    match os {
        Os::Linux => xdg(env, "XDG_DATA_HOME", ".local/share").join("nurvoice"),
        Os::Windows => PathBuf::from(env.var("LOCALAPPDATA").unwrap_or_default()).join("NurVoice"),
        Os::Mac => mac_support(env),
    }
}

fn data_root_in(env: &dyn Env, os: Os) -> PathBuf {
    match env.var("NURVOICE_DATA_DIR") {
        Some(d) => PathBuf::from(d),
        None => data_home(env, os),
    }
}

fn models_dir_in(env: &dyn Env, os: Os) -> PathBuf {
    data_home(env, os).join("models")
}

fn runtime_dir_in(env: &dyn Env, os: Os) -> PathBuf {
    match os {
        // without a session there is no private runtime dir; /tmp is shared
        // with other users, who could take the socket name first
        Os::Linux => env.var("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| data_home(env, os)),
        // both are per user: %TEMP% on Windows, $TMPDIR (0700) on macOS
        Os::Windows | Os::Mac => std::env::temp_dir(),
    }
}

/// The named pipe of the daemon of the user with this SID (`S-1-5-21-…`).
/// Pipe names are global on a machine; unlike the user name the SID is
/// ASCII, unique and stays when the account is renamed. It is no secret,
/// so the pipe's DACL, not its name, keeps other users out.
pub fn pipe_name(user_sid: &str) -> String {
    let sid: String = user_sid.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    format!(r"\\.\pipe\nurvoice-{sid}")
}

fn socket_in(env: &dyn Env, os: Os, user_sid: Option<&str>) -> String {
    if let Some(s) = env.var("NURVOICE_SOCKET") {
        return s.to_string_lossy().into_owned();
    }
    let file = match os {
        Os::Windows => return pipe_name(user_sid.unwrap_or("unknown")),
        // a daemon with its own archive (tests) gets its own socket next to it
        _ if env.var("NURVOICE_DATA_DIR").is_some() => data_root_in(env, os),
        Os::Linux => runtime_dir_in(env, os),
        Os::Mac => data_home(env, os),
    }
    .join("nurvoice.sock");
    file.to_string_lossy().into_owned()
}

/// `NurVoice` in the user's home folder: visible, and outside
/// Documents, which Windows and macOS often mirror into a cloud. A daemon
/// with its own archive (`NURVOICE_DATA_DIR`, tests) keeps it in there.
fn vault_dir_in(env: &dyn Env, os: Os) -> PathBuf {
    if let Some(d) = env.var("NURVOICE_DATA_DIR") {
        return PathBuf::from(d).join("vault");
    }
    match os {
        Os::Windows => PathBuf::from(env.var("USERPROFILE").unwrap_or_default()).join("NurVoice"),
        Os::Linux | Os::Mac => home(env).join("NurVoice"),
    }
}

fn log_dir_in(env: &dyn Env, os: Os) -> Option<PathBuf> {
    match os {
        Os::Linux => None,
        Os::Windows => Some(data_home(env, os).join("logs")),
        Os::Mac => Some(home(env).join("Library/Logs/NurVoice")),
    }
}

/// Crash reports (`crash`): next to the log files where there are some, in
/// the data directory on Linux, whose log is the journal. A daemon with its
/// own archive (tests) keeps them there too.
fn crash_dir_in(env: &dyn Env, os: Os) -> PathBuf {
    if env.var("NURVOICE_DATA_DIR").is_some() {
        return data_root_in(env, os).join("crashes");
    }
    log_dir_in(env, os).unwrap_or_else(|| data_home(env, os)).join("crashes")
}

/// Creates `dir` with all its parents and leaves it to its owner alone
/// (0700 on Unix). Recordings, transcripts, the database, crash reports and
/// the settings lie below such folders, so whatever rights the files in them
/// have, another user of the machine cannot reach them, also where home
/// folders are readable for everyone. On Windows the profile folders are
/// private through their ACL.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir)?.permissions().mode();
        if mode & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & 0o7700))?;
        }
    }
    Ok(())
}

/// `private_dir` for the folders that are NurVoice's own: the data folder
/// and the folder of the config file. Run by every program at its start, so
/// an installation from before this rule is closed too. A folder named by
/// `NURVOICE_DATA_DIR` or `NURVOICE_CONFIG` belongs to whoever set it and
/// is left alone. Returns what could not be changed, for the log.
pub fn make_private() -> Vec<(PathBuf, std::io::Error)> {
    let env = &ProcessEnv;
    let mut dirs = Vec::new();
    if env.var("NURVOICE_DATA_DIR").is_none() {
        dirs.push(data_home(env, OS));
    }
    if env.var("NURVOICE_CONFIG").is_none() {
        dirs.extend(config_file_in(env, OS).parent().map(Path::to_path_buf));
    }
    dirs.dedup();
    // without HOME or the profile variables the paths are relative: not ours to touch
    dirs.into_iter().filter(|d| d.is_absolute()).filter_map(|d| private_dir(&d).err().map(|e| (d, e))).collect()
}

/// The config file, `NURVOICE_CONFIG` if set.
pub fn config_file() -> PathBuf {
    config_file_in(&ProcessEnv, OS)
}

/// Root of the archive (database and audio), `NURVOICE_DATA_DIR` if set.
pub fn data_root() -> PathBuf {
    data_root_in(&ProcessEnv, OS)
}

/// Whisper and VAD models. They stay in the real data directory even when
/// `NURVOICE_DATA_DIR` points elsewhere, so tests use the installed models.
pub fn models_dir() -> PathBuf {
    models_dir_in(&ProcessEnv, OS)
}

/// The speech model a config without a `model` line uses: Whisper turbo
/// q8_0. An install from before that default that has only the full-size
/// turbo keeps it, so an update never leaves a config pointing at a missing
/// file; nothing is written for that.
pub const DEFAULT_MODEL: &str = "ggml-large-v3-turbo-q8_0.bin";
const OLD_DEFAULT_MODEL: &str = "ggml-large-v3-turbo.bin";

pub fn default_model() -> PathBuf {
    default_model_in(&models_dir(), |p| p.exists())
}

fn default_model_in(models: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let q8 = models.join(DEFAULT_MODEL);
    let old = models.join(OLD_DEFAULT_MODEL);
    if !exists(&q8) && exists(&old) { old } else { q8 }
}

/// Short-lived files such as the mic-test WAV.
pub fn runtime_dir() -> PathBuf {
    runtime_dir_in(&ProcessEnv, OS)
}

/// Address of the daemon's IPC socket: a file path on Linux and macOS, a
/// named pipe on Windows. `NURVOICE_SOCKET` overrides it; with
/// `NURVOICE_DATA_DIR` set it lies in that directory (Unix), so a test daemon
/// never takes the address of the real one.
///
/// On Windows the pipe name carries the user's SID, which this OS-free crate
/// cannot read: `nurvoice_ipc::default_addr` looks it up and passes it.
/// Elsewhere `user_sid` is ignored.
pub fn socket_for(user_sid: Option<&str>) -> String {
    socket_in(&ProcessEnv, OS, user_sid)
}

/// Default folder of the note files (config `vault_dir` overrides it).
pub fn vault_dir() -> PathBuf {
    vault_dir_in(&ProcessEnv, OS)
}

/// Directory for log files; None where the service manager keeps the log
/// (the journal on Linux).
pub fn log_dir() -> Option<PathBuf> {
    log_dir_in(&ProcessEnv, OS)
}

/// Directory for crash reports, see `crash`.
pub fn crash_dir() -> PathBuf {
    crash_dir_in(&ProcessEnv, OS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Fake(HashMap<&'static str, &'static str>);

    impl Env for Fake {
        fn var(&self, key: &str) -> Option<OsString> {
            self.0.get(key).map(OsString::from)
        }
    }

    fn env(vars: &[(&'static str, &'static str)]) -> Fake {
        Fake(vars.iter().copied().collect())
    }

    #[test]
    fn linux_without_xdg_variables() {
        let e = env(&[("HOME", "/home/alex")]);
        assert_eq!(config_file_in(&e, Os::Linux), PathBuf::from("/home/alex/.config/nurvoice/config.toml"));
        assert_eq!(data_root_in(&e, Os::Linux), PathBuf::from("/home/alex/.local/share/nurvoice"));
        assert_eq!(models_dir_in(&e, Os::Linux), PathBuf::from("/home/alex/.local/share/nurvoice/models"));
        assert_eq!(runtime_dir_in(&e, Os::Linux), PathBuf::from("/home/alex/.local/share/nurvoice"));
        assert_eq!(log_dir_in(&e, Os::Linux), None);
        assert_eq!(crash_dir_in(&e, Os::Linux), PathBuf::from("/home/alex/.local/share/nurvoice/crashes"));
        assert_eq!(PathBuf::from(socket_in(&e, Os::Linux, None)), PathBuf::from("/home/alex/.local/share/nurvoice/nurvoice.sock"));
    }

    #[test]
    fn linux_with_xdg_variables() {
        let e = env(&[
            ("HOME", "/home/alex"),
            ("XDG_CONFIG_HOME", "/cfg"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]);
        assert_eq!(config_file_in(&e, Os::Linux), PathBuf::from("/cfg/nurvoice/config.toml"));
        assert_eq!(data_root_in(&e, Os::Linux), PathBuf::from("/data/nurvoice"));
        assert_eq!(models_dir_in(&e, Os::Linux), PathBuf::from("/data/nurvoice/models"));
        assert_eq!(runtime_dir_in(&e, Os::Linux), PathBuf::from("/run/user/1000"));
        assert_eq!(PathBuf::from(socket_in(&e, Os::Linux, None)), PathBuf::from("/run/user/1000/nurvoice.sock"));
    }

    #[test]
    fn overrides_win_and_models_stay_in_the_real_data_dir() {
        let e = env(&[
            ("HOME", "/home/alex"),
            ("XDG_DATA_HOME", "/data"),
            ("NURVOICE_CONFIG", "/tmp/t/config.toml"),
            ("NURVOICE_DATA_DIR", "/tmp/t/data"),
        ]);
        for os in [Os::Linux, Os::Windows, Os::Mac] {
            assert_eq!(config_file_in(&e, os), PathBuf::from("/tmp/t/config.toml"));
            assert_eq!(data_root_in(&e, os), PathBuf::from("/tmp/t/data"));
        }
        assert_eq!(models_dir_in(&e, Os::Linux), PathBuf::from("/data/nurvoice/models"));
        assert_eq!(PathBuf::from(socket_in(&e, Os::Linux, None)), PathBuf::from("/tmp/t/data/nurvoice.sock"));
        assert_eq!(PathBuf::from(socket_in(&e, Os::Mac, None)), PathBuf::from("/tmp/t/data/nurvoice.sock"));
        for os in [Os::Linux, Os::Windows, Os::Mac] {
            assert_eq!(crash_dir_in(&e, os), PathBuf::from("/tmp/t/data/crashes"));
        }
    }

    #[test]
    fn socket_override_and_pipe_name() {
        let e = env(&[("NURVOICE_SOCKET", "/tmp/s.sock"), ("NURVOICE_DATA_DIR", "/tmp/t/data")]);
        for os in [Os::Linux, Os::Windows, Os::Mac] {
            assert_eq!(socket_in(&e, os, Some("S-1")), "/tmp/s.sock");
        }
        let w = env(&[("USERNAME", "Jörg K"), ("NURVOICE_DATA_DIR", "C:/t")]);
        let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
        assert_eq!(socket_in(&w, Os::Windows, Some(sid)), format!(r"\\.\pipe\nurvoice-{sid}"));
        // nothing from a SID string can leave the pipe namespace
        assert_eq!(pipe_name(r"S-1\..\x y"), r"\\.\pipe\nurvoice-S-1____x_y");
        let m = env(&[("HOME", "/Users/r")]);
        assert_eq!(PathBuf::from(socket_in(&m, Os::Mac, None)), PathBuf::from("/Users/r/Library/Application Support/NurVoice/nurvoice.sock"));
    }

    #[test]
    fn windows_and_macos() {
        let w = env(&[("APPDATA", "C:/Users/r/AppData/Roaming"), ("LOCALAPPDATA", "C:/Users/r/AppData/Local")]);
        assert_eq!(config_file_in(&w, Os::Windows), PathBuf::from("C:/Users/r/AppData/Roaming/NurVoice/config.toml"));
        assert_eq!(data_root_in(&w, Os::Windows), PathBuf::from("C:/Users/r/AppData/Local/NurVoice"));
        assert_eq!(models_dir_in(&w, Os::Windows), PathBuf::from("C:/Users/r/AppData/Local/NurVoice/models"));
        assert_eq!(log_dir_in(&w, Os::Windows), Some(PathBuf::from("C:/Users/r/AppData/Local/NurVoice/logs")));
        let m = env(&[("HOME", "/Users/r")]);
        assert_eq!(config_file_in(&m, Os::Mac), PathBuf::from("/Users/r/Library/Application Support/NurVoice/config.toml"));
        assert_eq!(data_root_in(&m, Os::Mac), PathBuf::from("/Users/r/Library/Application Support/NurVoice"));
        assert_eq!(log_dir_in(&m, Os::Mac), Some(PathBuf::from("/Users/r/Library/Logs/NurVoice")));
        assert_eq!(crash_dir_in(&m, Os::Mac), PathBuf::from("/Users/r/Library/Logs/NurVoice/crashes"));
        assert_eq!(crash_dir_in(&w, Os::Windows), PathBuf::from("C:/Users/r/AppData/Local/NurVoice/logs/crashes"));
    }

    #[test]
    fn the_vault_lies_in_the_home_folder_or_next_to_a_test_archive() {
        let e = env(&[("HOME", "/home/alex"), ("XDG_DATA_HOME", "/data")]);
        assert_eq!(vault_dir_in(&e, Os::Linux), PathBuf::from("/home/alex/NurVoice"));
        let m = env(&[("HOME", "/Users/r")]);
        assert_eq!(vault_dir_in(&m, Os::Mac), PathBuf::from("/Users/r/NurVoice"));
        // Windows has no HOME; Documents is not used, it is often mirrored into OneDrive
        let w = env(&[("USERPROFILE", "C:/Users/r"), ("LOCALAPPDATA", "C:/Users/r/AppData/Local")]);
        assert_eq!(vault_dir_in(&w, Os::Windows), PathBuf::from("C:/Users/r/NurVoice"));
        let t = env(&[("HOME", "/home/alex"), ("NURVOICE_DATA_DIR", "/tmp/t/data"), ("USERPROFILE", "C:/Users/r")]);
        for os in [Os::Linux, Os::Windows, Os::Mac] {
            assert_eq!(vault_dir_in(&t, os), PathBuf::from("/tmp/t/data/vault"), "a test never writes into the real one");
        }
    }

    #[test]
    fn the_default_model_is_turbo_q8_unless_only_the_old_default_is_there() {
        let m = Path::new("/m");
        let has = |names: &'static [&'static str]| move |p: &Path| names.iter().any(|n| p == m.join(n));
        let q8 = m.join("ggml-large-v3-turbo-q8_0.bin");
        let old = m.join("ggml-large-v3-turbo.bin");
        assert_eq!(default_model_in(m, has(&[])), q8, "fresh install: q8_0, the assistant fetches it");
        assert_eq!(default_model_in(m, has(&["ggml-large-v3-turbo.bin"])), old, "an older install keeps its model");
        assert_eq!(default_model_in(m, has(&["ggml-large-v3-turbo.bin", "ggml-large-v3-turbo-q8_0.bin"])), q8);
        assert_eq!(default_model_in(m, has(&["ggml-large-v3-turbo-q8_0.bin"])), q8);
    }

    /// The public functions read the real environment the same way.
    #[cfg(target_os = "linux")]
    #[test]
    fn process_environment_matches() {
        assert_eq!(config_file(), config_file_in(&ProcessEnv, Os::Linux));
        assert_eq!(data_root(), data_root_in(&ProcessEnv, Os::Linux));
    }

    #[cfg(unix)]
    #[test]
    fn a_private_folder_is_closed_to_others_and_keeps_its_owner_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nurvoice-paths-{}", std::process::id()));
        let inner = dir.join("a/b");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        // a folder the owner made read-only stays read-only
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o550)).unwrap();
        private_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o500);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        private_dir(&inner).unwrap();
        assert_eq!(std::fs::metadata(&inner).unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
