//! The transcription answer in the `response_format` the client asked for,
//! byte for byte what an OpenAI client expects.

use axum::Json;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use nurvoice_proto::api::{
    Granularity, ResponseFormat, Segment, TranscriptionJson, TranscriptionVerbose,
};

/// Renders a finished job's result. `granularities` is the request's
/// `timestamp_granularities[]`: words are only included when asked for.
pub fn render(
    result: &TranscriptionVerbose,
    format: ResponseFormat,
    granularities: &[Granularity],
) -> Response {
    match format {
        ResponseFormat::Json => Json(TranscriptionJson {
            text: result.text.clone(),
        })
        .into_response(),
        ResponseFormat::VerboseJson => Json(verbose(result, granularities)).into_response(),
        ResponseFormat::Text => text("text/plain; charset=utf-8", format!("{}\n", result.text)),
        ResponseFormat::Srt => text("application/x-subrip; charset=utf-8", srt(result)),
        ResponseFormat::Vtt => text("text/vtt; charset=utf-8", vtt(result)),
    }
}

fn text(content_type: &'static str, body: String) -> Response {
    ([(CONTENT_TYPE, content_type)], body).into_response()
}

/// `verbose_json` as sent: words only when requested.
pub fn verbose(
    result: &TranscriptionVerbose,
    granularities: &[Granularity],
) -> TranscriptionVerbose {
    let mut r = result.clone();
    if !granularities.contains(&Granularity::Word) {
        r.words = None;
    }
    r
}

/// The cues: the segments, or the whole text as one cue when the engine
/// gave none.
fn cues(r: &TranscriptionVerbose) -> Vec<(f64, f64, &str)> {
    if r.segments.is_empty() {
        if r.text.trim().is_empty() {
            return Vec::new();
        }
        return vec![(0.0, r.duration, r.text.trim())];
    }
    r.segments
        .iter()
        .map(|s: &Segment| (s.start, s.end, s.text.trim()))
        .collect()
}

fn stamp(secs: f64, sep: char) -> String {
    let ms = (secs.max(0.0) * 1000.0).round() as u64;
    let (h, rest) = (ms / 3_600_000, ms % 3_600_000);
    let (m, rest) = (rest / 60_000, rest % 60_000);
    let (s, ms) = (rest / 1000, rest % 1000);
    format!("{h:02}:{m:02}:{s:02}{sep}{ms:03}")
}

pub fn srt(r: &TranscriptionVerbose) -> String {
    let mut out = String::new();
    for (i, (start, end, text)) in cues(r).into_iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            stamp(start, ','),
            stamp(end, ','),
            text
        ));
    }
    out
}

pub fn vtt(r: &TranscriptionVerbose) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for (start, end, text) in cues(r) {
        out.push_str(&format!(
            "{} --> {}\n{}\n\n",
            stamp(start, '.'),
            stamp(end, '.'),
            text
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::api::Word;

    fn sample() -> TranscriptionVerbose {
        TranscriptionVerbose {
            task: "transcribe".into(),
            language: "de".into(),
            duration: 3723.5,
            text: "Hallo Welt. Zweiter Satz.".into(),
            segments: vec![
                Segment {
                    id: 0,
                    start: 0.0,
                    end: 1.25,
                    text: " Hallo Welt.".into(),
                    ..Default::default()
                },
                Segment {
                    id: 1,
                    start: 3661.001,
                    end: 3723.5,
                    text: " Zweiter Satz.".into(),
                    ..Default::default()
                },
            ],
            words: Some(vec![Word {
                word: "Hallo".into(),
                start: 0.0,
                end: 0.4,
            }]),
            model: None,
            job_id: None,
            recording: None,
        }
    }

    #[test]
    fn srt_and_vtt_cues() {
        assert_eq!(
            srt(&sample()),
            "1\n00:00:00,000 --> 00:00:01,250\nHallo Welt.\n\n\
             2\n01:01:01,001 --> 01:02:03,500\nZweiter Satz.\n\n"
        );
        assert_eq!(
            vtt(&sample()),
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.250\nHallo Welt.\n\n\
             01:01:01.001 --> 01:02:03.500\nZweiter Satz.\n\n"
        );
    }

    #[test]
    fn words_only_when_asked() {
        assert!(verbose(&sample(), &[]).words.is_none());
        assert!(verbose(&sample(), &[Granularity::Segment]).words.is_none());
        assert!(verbose(&sample(), &[Granularity::Word]).words.is_some());
    }

    #[test]
    fn one_cue_without_segments() {
        let mut r = sample();
        r.segments.clear();
        r.duration = 2.0;
        assert_eq!(
            srt(&r),
            "1\n00:00:00,000 --> 00:00:02,000\nHallo Welt. Zweiter Satz.\n\n"
        );
    }
}
