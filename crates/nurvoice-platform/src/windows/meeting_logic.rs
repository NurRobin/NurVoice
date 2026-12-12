//! Plain logic of the Windows gespräch capture (`meeting_audio`), tested on
//! every system.

/// First Windows build with process loopback capture (Microsoft's
/// ApplicationLoopback sample); Windows 10 ends at 19045.
pub const PROCESS_LOOPBACK_BUILD: u32 = 20348;

/// Whether this build can record a single app.
pub fn process_loopback(build: u32) -> bool {
    build >= PROCESS_LOOPBACK_BUILD
}

/// Whether the whole desktop can be recorded without NurVoice's own sound
/// (process loopback in exclude mode). Only for the default output: a
/// chosen output is recorded through its loopback, sounds included.
pub fn desktop_capture(build: u32) -> bool {
    process_loopback(build)
}

/// The program file of a full path: `C:\Program Files\x\Teams.exe` → `Teams.exe`.
pub fn exe_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// An audio session of the default output: process, program file, playing now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub pid: u32,
    pub exe: String,
    pub active: bool,
}

/// The process to record for the app `exe` (case does not count): a playing
/// session first, else any session of it.
pub fn pick(sessions: &[Session], exe: &str) -> Option<u32> {
    let of_app = |s: &&Session| s.exe.eq_ignore_ascii_case(exe);
    sessions.iter().filter(of_app).find(|s| s.active).or_else(|| sessions.iter().find(of_app)).map(|s| s.pid)
}

/// Keep the current process while its session exists; otherwise resolve the app again.
pub fn resolve(sessions: &[Session], exe: &str, current: Option<u32>) -> Option<u32> {
    current.filter(|pid| sessions.iter().any(|s| s.pid == *pid && s.exe.eq_ignore_ascii_case(exe)))
        .or_else(|| pick(sessions, exe))
}

/// `PKEY_AudioEndpoint_FormFactor` of the default output as loudspeaker or
/// not: Speakers (1) and LineLevel used as speakers are loudspeakers;
/// Headphones (3), Headset (5) and Handset (6) are not; the rest is unknown.
pub fn form_factor_is_speaker(form: u32) -> Option<bool> {
    match form {
        1 => Some(true),
        3 | 5 | 6 => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_builds_record_one_app() {
        assert!(!process_loopback(19045), "Windows 10 22H2");
        assert!(process_loopback(20348));
        assert!(process_loopback(22631), "Windows 11 23H2");
        assert!(!desktop_capture(19045), "Windows 10: the default output's loopback");
        assert!(desktop_capture(26100), "Windows 11 24H2");
    }

    #[test]
    fn sessions_by_program() {
        assert_eq!(exe_name(r"C:\Program Files\Teams\ms-teams.exe"), "ms-teams.exe");
        assert_eq!(exe_name("Discord.exe"), "Discord.exe");
        let s = |pid, exe: &str, active| Session { pid, exe: exe.into(), active };
        let all = [s(10, "chrome.exe", false), s(11, "Discord.exe", false), s(12, "chrome.exe", true)];
        assert_eq!(pick(&all, "CHROME.EXE"), Some(12), "the playing one");
        assert_eq!(pick(&all, "discord.exe"), Some(11));
        assert_eq!(pick(&all, "zoom.exe"), None);
    }

    #[test]
    fn reconnects_by_executable_and_keeps_current_session() {
        let s = |pid, exe: &str, active| Session { pid, exe: exe.into(), active };
        let sessions = [s(11, "call.exe", false), s(12, "CALL.EXE", true), s(13, "other.exe", true)];
        assert_eq!(resolve(&sessions, "call.exe", Some(11)), Some(11));
        assert_eq!(resolve(&sessions, "call.exe", Some(10)), Some(12));
        assert_eq!(resolve(&[], "call.exe", Some(10)), None);
        assert_eq!(resolve(&[s(10, "other.exe", true)], "call.exe", Some(10)), None);
        assert_eq!(resolve(&[s(20, "CALL.EXE", true)], "call.exe", None), Some(20));
    }

    #[test]
    fn form_factors() {
        assert_eq!(form_factor_is_speaker(1), Some(true));
        assert_eq!(form_factor_is_speaker(3), Some(false));
        assert_eq!(form_factor_is_speaker(5), Some(false));
        assert_eq!(form_factor_is_speaker(9), None, "SPDIF");
    }
}
