//! Autostart of the daemon on Windows: the value `NurVoice` under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` holds the quoted
//! path of `nurvoiced.exe`. Needs no administrator rights. The data lives
//! here as plain logic; the registry calls are in `service`.

use std::path::{Path, PathBuf};

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const VALUE: &str = "NurVoice";

/// File name of the daemon binary on this OS.
pub fn daemon_file_name() -> String {
    format!("nurvoiced{}", std::env::consts::EXE_SUFFIX)
}

/// The daemon next to the running program (the UI sits in the same folder).
pub fn daemon_next_to(exe: &Path) -> PathBuf {
    exe.with_file_name(daemon_file_name())
}

/// The command line for the Run value: the path in quotes, so a folder with
/// spaces (`C:\Users\Max Muster\…`) stays one argument.
pub fn run_command(daemon: &Path) -> String {
    format!("\"{}\"", daemon.display())
}

/// The program a Run value starts: the quoted path or, unquoted, everything
/// up to the first `.exe` (how Windows reads such entries).
pub fn program_of(command: &str) -> Option<PathBuf> {
    let c = command.trim();
    let path = if let Some(rest) = c.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        let lower = c.to_ascii_lowercase();
        match lower.find(".exe") {
            Some(i) => &c[..i + 4],
            None => c.split_whitespace().next()?,
        }
    };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_value_round_trip() {
        let exe = Path::new(r"C:\Users\Max Muster\AppData\Local\Programs\NurVoice\nurvoiced.exe");
        let cmd = run_command(exe);
        assert_eq!(cmd, r#""C:\Users\Max Muster\AppData\Local\Programs\NurVoice\nurvoiced.exe""#);
        assert_eq!(program_of(&cmd).as_deref(), Some(exe));
        assert_eq!(program_of(r"C:\Tools\nurvoiced.exe --flag").as_deref(), Some(Path::new(r"C:\Tools\nurvoiced.exe")));
        assert_eq!(program_of(r"C:\Program Files\x\NurVoiced.EXE").as_deref(), Some(Path::new(r"C:\Program Files\x\NurVoiced.EXE")));
        assert_eq!(program_of("  "), None);
        assert_eq!(program_of("\"\""), None);
    }

    #[test]
    fn daemon_sits_next_to_the_ui() {
        let ui = Path::new("/opt/nurvoice/nurvoice-ui");
        assert_eq!(daemon_next_to(ui), Path::new("/opt/nurvoice").join(daemon_file_name()));
    }
}
