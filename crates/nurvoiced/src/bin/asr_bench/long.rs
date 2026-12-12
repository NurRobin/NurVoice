use anyhow::{Result, ensure};

const RATE: usize = 16_000;
pub const MAX_WER_INCREASE: f64 = 0.02;

pub struct Recording {
    pub samples: Vec<f32>,
    /// Original Satznummern in der Reihenfolge der Aufnahme.
    pub order: Vec<usize>,
}

impl Recording {
    pub fn once(audio: &[Vec<f32>]) -> Self {
        let mut recording = Self { samples: Vec::new(), order: Vec::new() };
        for (i, clip) in audio.iter().enumerate() {
            recording.append(i, clip, 600);
        }
        recording
    }

    pub fn minutes(audio: &[Vec<f32>]) -> Result<Self> {
        let mut recording = Self { samples: Vec::new(), order: Vec::new() };
        let pauses = [280, 740, 410, 1250, 530, 900];
        // Unterschiedliche Pausen und Reihenfolgen verschieben die Schnittpunkte
        // gegenüber dem einfachen Zusammenschnitt. Kein Satz wird abgeschnitten.
        ensure!(!audio.is_empty(), "keine Clips für den Zusammenschnitt");
        while recording.samples.len() < 240 * RATE {
            let n = recording.order.len();
            let index = (n % audio.len() + n / audio.len()) % audio.len();
            let pause = pauses[n % pauses.len()];
            let clip = &audio[index];
            if recording.samples.len() + clip.len() + pause * RATE / 1000 > 300 * RATE {
                ensure!(recording.samples.len() >= 180 * RATE, "Clips zu lang für einen Zusammenschnitt von 3–5 Minuten");
                break;
            }
            recording.append(index, clip, pause);
        }
        Ok(recording)
    }

    fn append(&mut self, index: usize, clip: &[f32], pause_ms: usize) {
        self.order.push(index);
        self.samples.extend_from_slice(clip);
        self.samples.resize(self.samples.len() + pause_ms * RATE / 1000, 0.0);
    }

    pub fn seconds(&self) -> f64 {
        self.samples.len() as f64 / RATE as f64
    }
}

/// Wort-Ausrichtung für die Satzabdeckung: Eine kleine Gesamt-WER kann in
/// einer langen Aufnahme trotzdem einen vollständig fehlenden Satz verbergen.
/// Zählt Übereinstimmungen pro Referenzwort auf einem kürzesten Editierpfad.
fn matched_words(reference: &[&str], hypothesis: &[String]) -> Vec<bool> {
    let mut distance = vec![vec![0; hypothesis.len() + 1]; reference.len() + 1];
    for (j, cell) in distance[0].iter_mut().enumerate() {
        *cell = j;
    }
    for (i, word) in reference.iter().enumerate() {
        distance[i + 1][0] = i + 1;
        for (j, got) in hypothesis.iter().enumerate() {
            distance[i + 1][j + 1] = (distance[i][j] + usize::from(word != got)).min(distance[i][j + 1] + 1).min(distance[i + 1][j] + 1);
        }
    }
    let mut matched = vec![false; reference.len()];
    let (mut i, mut j) = (reference.len(), hypothesis.len());
    while i > 0 && j > 0 {
        let equal = reference[i - 1] == hypothesis[j - 1];
        let here = distance[i][j];
        if equal && here == distance[i - 1][j - 1] {
            matched[i - 1] = true;
            i -= 1;
            j -= 1;
        } else if here == distance[i - 1][j] + 1 {
            i -= 1;
        } else if here == distance[i][j - 1] + 1 {
            j -= 1;
        } else {
            i -= 1;
            j -= 1;
        }
    }
    matched
}

pub fn lost_sentences(order: &[usize], refs: &[Vec<String>], short_wer: &[f64], hypothesis: &[String]) -> usize {
    let reference: Vec<&str> = order.iter().flat_map(|&i| refs[i].iter().map(String::as_str)).collect();
    let matched = matched_words(&reference, hypothesis);
    let mut start = 0;
    order
        .iter()
        .filter(|&&i| {
            let len = refs[i].len();
            let hits = matched[start..start + len].iter().filter(|&&hit| hit).count();
            start += len;
            // Nur einzeln gut verstandene Sätze; ein paar zufällig passende
            // Funktionswörter reichen nicht aus, um einen Satz als erkannt zu zählen.
            short_wer[i] <= 0.25 && hits * 4 < len
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoiced::wer::normalize;

    #[test]
    fn minutes_keep_whole_clips_with_varying_pauses() {
        let audio = vec![vec![0.1; 5 * RATE], vec![0.2; 7 * RATE]];
        let recording = Recording::minutes(&audio).unwrap();
        assert!((240.0..=300.0).contains(&recording.seconds()));
        let speech: Vec<_> = recording.samples.split(|&v| v == 0.0).filter(|s| !s.is_empty()).collect();
        assert_eq!(speech.len(), recording.order.len());
        for (clip, &index) in speech.iter().zip(&recording.order) {
            assert_eq!(*clip, audio[index]);
        }
    }

    #[test]
    fn counts_a_missing_occurrence_but_not_small_errors_or_bad_short_clips() {
        let refs = [normalize("Snow fell softly tonight"), normalize("The little dog barked")];
        let got = normalize("Snow fell softly last night A little dog barked");
        assert_eq!(lost_sentences(&[0, 1], &refs, &[0.0, 0.0], &got), 0);
        assert_eq!(lost_sentences(&[0, 1, 0], &refs, &[0.0, 0.0], &got), 1);
        assert_eq!(lost_sentences(&[0, 1, 0], &refs, &[0.5, 0.0], &got), 0);
    }
}
