//! The recording sheet and the opt-in feedback preview share a whitelist.
use crate::dienst::DIENST;
use crate::{AppWindow, VerlaufZeile};
use nurvoice_base::i18n::tr;
use nurvoice_proto::timeline::{Reason, Station, Timeline};
use slint::{ComponentHandle, ModelRc, VecModel};
use time::{OffsetDateTime, UtcOffset};

fn label(s: &Station) -> String {
    let mut name = match s.reason {
        Reason::Held => tr("recording · held"),
        Reason::Latched => tr("recording · latched"),
        Reason::Conversation => tr("conversation started"),
        Reason::Recording => tr("recording started"),
        Reason::Stopped => tr("stopped"),
        Reason::Saved => tr("saved"),
        Reason::Recovered => tr("recovered"),
        Reason::Preview => tr("on-device preview"),
        Reason::PreviewDone => tr("preview ready"),
        Reason::PreviewFailed => tr("preview failed"),
        Reason::PreviewSkipped => tr("preview skipped"),
        Reason::PreviewCancelled => tr("preview cancelled"),
        Reason::Upload => tr("uploading"),
        Reason::Uploaded => tr("uploaded"),
        Reason::Arrived => tr("received by PC"),
        Reason::Queued => tr("queued"),
        Reason::WaitingGpu => tr("waiting for GPU"),
        Reason::Loading => tr("loading model"),
        Reason::Transcribing => tr("transcribing"),
        Reason::Done => tr("done"),
        Reason::Failed => tr("failed"),
        Reason::Cancelled => tr("cancelled"),
        Reason::Retry => tr("retry"),
        Reason::Delivered => tr("result delivered"),
        Reason::Unknown => "–",
    }
    .to_owned();
    if let Some(pct) = s.gpu_pct {
        name.push_str(&format!(" · {pct} %"));
    }
    if let Some(seconds) = s.window_s {
        name.push_str(&format!(" · {seconds} s"));
    }
    name
}

pub fn feedback(t: &Timeline) -> String {
    let Some(start) = t.events().first() else {
        return String::new();
    };
    t.events()
        .iter()
        .map(|s| format!("+{} ms · {}", s.at_ms.saturating_sub(start.at_ms), label(s)))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn laden(ui: &AppWindow, id: i64, off: UtcOffset) {
    let w = ui.as_weak();
    let generation = ui.get_verlauf_nr().wrapping_add(1);
    ui.set_verlauf_nr(generation);
    std::thread::spawn(move || {
        let t = DIENST.verlauf(id).unwrap_or_default();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade().filter(|ui| ui.get_verlauf_nr() == generation) else {
                return;
            };
            let rows = t
                .events()
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let ts =
                        OffsetDateTime::from_unix_timestamp_nanos(i128::from(s.at_ms) * 1_000_000)
                            .unwrap_or(OffsetDateTime::UNIX_EPOCH)
                            .to_offset(off);
                    let ms = t
                        .events()
                        .get(i + 1)
                        .map(|next| next.at_ms.saturating_sub(s.at_ms));
                    VerlaufZeile {
                        zeit: format!("{:02}:{:02}:{:02}", ts.hour(), ts.minute(), ts.second())
                            .into(),
                        name: label(s).into(),
                        dauer: ms
                            .map(|n| match n {
                                0..1000 => format!("{n} ms"),
                                1000..60000 => {
                                    crate::dezimal(format!("{:.2} s", n as f64 / 1000.0))
                                }
                                _ => format!("{}:{:02} min", n / 60000, n / 1000 % 60),
                            })
                            .unwrap_or_default()
                            .into(),
                    }
                })
                .collect::<Vec<_>>();
            ui.set_d_verlauf(ModelRc::new(VecModel::from(rows)));
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_uses_only_relative_times_and_known_labels() {
        let t = serde_json::from_str(r#"[{"reason":"saved","at_ms":99999,"text":"private","audio":[42],"name":"private"},{"reason":"private","at_ms":100004}]"#).unwrap();
        assert_eq!(feedback(&t), format!("+0 ms · {}\n+5 ms · –", tr("saved")));
    }
}
