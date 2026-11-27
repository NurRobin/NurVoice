//! Notifications through the desktop's command-line tool.

use std::process::{Command, Stdio};
use std::thread;

use nurvoice_base::ports::Notifier;

pub struct NotifySend;

impl Notifier for NotifySend {
    fn notify(&self, summary: &str, body: &str) {
        let _ = Command::new("notify-send")
            // "--": a text that starts with a dash (a dialogue line) is no option
            .args(["-a", "NurVoice", "-i", "audio-input-microphone", "-t", "4000", "--", summary, &plain(body)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|mut c| thread::spawn(move || c.wait()));
    }
}

/// `text` for a notification body, which the desktop reads as markup: a
/// transcript or an error text of a server is shown, never interpreted.
fn plain(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_in_a_body_is_text() {
        assert_eq!(plain("<a href=\"https://x.example\">hier</a> & mehr"), "&lt;a href=\"https://x.example\"&gt;hier&lt;/a&gt; &amp; mehr");
        assert_eq!(plain("- Guten Tag."), "- Guten Tag.");
    }
}

