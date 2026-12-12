//! Relative times and closed diagnostic codes only, exactly as previewed.
use nurvoice_proto::timeline::Timeline;

pub fn feedback(t: &Timeline) -> String {
    let Some(start) = t.events().first() else {
        return String::new();
    };
    t.events()
        .iter()
        .map(|s| format!("+{} ms · {s}", s.at_ms.saturating_sub(start.at_ms)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_uses_only_relative_times_and_known_labels() {
        let t = serde_json::from_str(r#"[{"reason":"saved","at_ms":99999,"text":"private","audio":[42],"name":"private"},{"reason":"private","at_ms":100004}]"#).unwrap();
        assert_eq!(feedback(&t), "+0 ms · saved\n+5 ms · unknown");
    }
}
