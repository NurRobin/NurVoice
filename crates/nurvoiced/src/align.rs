//! Two microphones in one gespräch: the PC's and the phone's, recorded by
//! different clocks. The phone's track says when it started (its
//! `offset_ms` against the gespräch); the cross-correlation of the two
//! loudness curves finds where it really sits, and the phone track is
//! then laid over the PC microphone for the transcription.
//!
//! Convention: an offset of `d` ms means `other[t]` belongs at
//! `reference[t + d]` (the phone started `d` ms after the PC; negative:
//! before).

use nurvoice_base::audio::RATE;

/// Loudness frames of 10 ms.
const FRAME: usize = RATE as usize / 100;

/// Below this normalized correlation the curves do not match well enough
/// to trust the peak; the start times decide.
const MIN_CORRELATION: f32 = 0.3;

/// Window of the fine search on the raw samples around the coarse peak.
const FINE_WINDOW_SAMPLES: usize = 4 * RATE as usize;

fn envelope(s: &[f32]) -> Vec<f32> {
    s.chunks(FRAME).map(|c| (c.iter().map(|x| x * x).sum::<f32>() / c.len() as f32).sqrt()).collect()
}

/// Normalized correlation of `r[i + lag]` with `o[i]` over their overlap.
fn correlation(r: &[f32], o: &[f32], lag: i64) -> Option<f32> {
    let start = (-lag).max(0) as usize;
    let end = o.len().min((r.len() as i64 - lag).max(0) as usize);
    if end <= start + 10 {
        return None;
    }
    let n = (end - start) as f32;
    let pairs = (start..end).map(|i| (r[(i as i64 + lag) as usize], o[i]));
    let (mr, mo) = pairs.clone().fold((0.0, 0.0), |(a, b), (x, y)| (a + x, b + y));
    let (mr, mo) = (mr / n, mo / n);
    let (mut sxy, mut sxx, mut syy) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in pairs {
        let (dx, dy) = (x - mr, y - mo);
        sxy += dx * dy;
        sxx += dx * dx;
        syy += dy * dy;
    }
    (sxx > 0.0 && syy > 0.0).then(|| sxy / (sxx.sqrt() * syy.sqrt()))
}

/// Largest `offset_ms` taken from another device: the recording's length,
/// at least this much. A track that claims more is laid by its sound.
pub const MAX_OFFSET_MS: i64 = 6 * 3600 * 1000;

/// How far a laid-over track may reach past the reference's end.
const MAX_OVERHANG_SAMPLES: usize = 10 * 60 * RATE as usize;

/// The `offset_ms` of a track from another device as this one keeps it:
/// within ± the recording's length (at least [`MAX_OFFSET_MS`]), else 0.
pub fn accepted_offset(offset_ms: i64, duration_ms: u64) -> i64 {
    let bound = i64::try_from(duration_ms).unwrap_or(i64::MAX).max(MAX_OFFSET_MS);
    if offset_ms.checked_abs().is_some_and(|a| a <= bound) {
        offset_ms
    } else {
        log::warn!("a synced track claims to start {offset_ms} ms into its recording; taken as 0");
        0
    }
}

/// Where `other` sits in `reference`, searched within `search_ms` around
/// `guess_ms`; None when the curves do not match (silence, another room).
pub fn offset_ms(reference: &[f32], other: &[f32], guess_ms: i64, search_ms: i64) -> Option<i64> {
    let (r, o) = (envelope(reference), envelope(other));
    let (g, w) = (guess_ms / 10, search_ms.clamp(10, MAX_OFFSET_MS) / 10);
    // only lags where the two overlap at all
    let lo = g.saturating_sub(w).max(-(o.len() as i64));
    let hi = g.saturating_add(w).min(r.len() as i64);
    let mut best: Option<(i64, f32)> = None;
    for lag in lo..=hi {
        if let Some(c) = correlation(&r, &o, lag)
            && best.is_none_or(|(_, b)| c > b)
        {
            best = Some((lag, c));
        }
    }
    let (lag, c) = best?;
    if c < MIN_CORRELATION {
        return None;
    }
    // to the sample within the frame: raw samples around the peak
    let coarse = lag * FRAME as i64;
    let f = FRAME as i64;
    let t0 = (f - coarse).max(0) as usize;
    let avail_r = (reference.len() as i64 - (t0 as i64 + coarse + f)).max(0) as usize;
    let len = FINE_WINDOW_SAMPLES.min(other.len().saturating_sub(t0)).min(avail_r);
    let mut fine = coarse;
    if len > FRAME * 4 {
        let o = &other[t0..t0 + len];
        let oo: f32 = o.iter().map(|x| x * x).sum();
        let mut best_fine = f32::MIN;
        for d in -f..=f {
            let rs = (t0 as i64 + coarse + d) as usize;
            let r = &reference[rs..rs + len];
            let (rr, ro) = r.iter().zip(o).fold((0.0f32, 0.0f32), |(a, b), (x, y)| (a + x * x, b + x * y));
            if rr > 0.0 && oo > 0.0 {
                let c = ro / (rr.sqrt() * oo.sqrt());
                if c > best_fine {
                    best_fine = c;
                    fine = coarse + d;
                }
            }
        }
    }
    Some(fine * 1000 / RATE as i64)
}

/// `other` laid over `reference` at `offset_ms`, on the reference's
/// timeline (the other tracks of the gespräch stay in step): where both
/// have sound they are averaged, elsewhere each counts alone. What `other`
/// recorded before the reference started is left out; what it recorded
/// after the reference ended is added, up to ten minutes; a track that
/// would reach further is left out and the reference stays as it is.
pub fn overlay(reference: &[f32], other: &[f32], offset_ms: i64) -> Vec<f32> {
    let off = offset_ms.saturating_mul(RATE as i64) / 1000;
    let end = (reference.len() as i64).max((other.len() as i64).saturating_add(off)).max(0);
    if end > reference.len().saturating_add(MAX_OVERHANG_SAMPLES) as i64 {
        log::warn!("a phone track at {offset_ms} ms would reach far past the microphone; left out");
        return reference.to_vec();
    }
    let end = end as usize;
    let mut out = vec![0.0f32; end];
    let mut count = vec![0u8; end];
    for (i, s) in reference.iter().enumerate() {
        out[i] += s;
        count[i] += 1;
    }
    for (i, s) in other.iter().enumerate() {
        let k = i as i64 + off;
        if k >= 0 {
            out[k as usize] += s;
            count[k as usize] += 1;
        }
    }
    for (o, c) in out.iter_mut().zip(count) {
        if c > 1 {
            *o /= c as f32;
        }
    }
    out
}

/// Search window around the phone's own start time.
pub const SEARCH_MS: i64 = 3000;

/// The tracks of a gespräch with every phone track laid over the
/// microphone (`offsets`: each track's `offset_ms`, in the same order).
/// Without a microphone track the first phone track takes its place.
pub fn lay_phone_over(
    tracks: Vec<(nurvoice_base::audio::Source, Vec<f32>)>,
    offsets: &[i64],
) -> Vec<(nurvoice_base::audio::Source, Vec<f32>)> {
    use nurvoice_base::audio::Source;
    let is_phone = |s: &Source| matches!(s, Source::Phone { .. });
    if !tracks.iter().any(|(s, _)| is_phone(s)) {
        return tracks;
    }
    let offset = |i: usize| offsets.get(i).copied().unwrap_or(0);
    let mut rest = Vec::new();
    let mut phones = Vec::new();
    for (i, t) in tracks.into_iter().enumerate() {
        if is_phone(&t.0) {
            phones.push((offset(i), t));
        } else {
            rest.push((offset(i), t));
        }
    }
    let mic = rest.iter().position(|(_, (s, _))| matches!(s, Source::Mic { .. }));
    let (base_off, mut mic) = match mic {
        Some(i) => rest.remove(i),
        None => phones.remove(0),
    };
    for (off, (_, phone)) in phones {
        let guess = off.saturating_sub(base_off);
        let found = offset_ms(&mic.1, &phone, guess, SEARCH_MS);
        let at = found.unwrap_or(guess);
        log::info!(
            "phone track laid over the microphone at {at} ms ({})",
            if found.is_some() { "found by the sound" } else { "by its start time, the sound did not match" }
        );
        mic.1 = overlay(&mic.1, &phone, at);
    }
    std::iter::once(mic).chain(rest.into_iter().map(|(_, t)| t)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Speech-like bursts: noise in syllables of irregular length.
    fn speech(secs: f32, seed: u32) -> Vec<f32> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        let n = (secs * RATE as f32) as usize;
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let on = (0.08 + 0.25 * rnd().abs()) * RATE as f32;
            let off = (0.05 + 0.3 * rnd().abs()) * RATE as f32;
            let amp = 0.2 + 0.5 * rnd().abs();
            out.extend((0..on as usize).map(|_| rnd() * amp));
            out.extend((0..off as usize).map(|_| rnd() * 0.005));
        }
        out.truncate(n);
        out
    }

    #[test]
    fn finds_the_phone_against_the_pc_despite_a_wrong_start_time() {
        let room = speech(20.0, 7);
        // the phone started 2.345 s later and hears the room more quietly
        let start = (2.345 * RATE as f32) as usize;
        let phone: Vec<f32> = room[start..].iter().map(|s| s * 0.4).collect();
        // its clock said 2.0 s
        let got = offset_ms(&room, &phone, 2000, 1500).unwrap();
        assert!((got - 2345).abs() <= 2, "offset {got} ms");
        // started before the PC: the PC misses the first second
        let pc = room[16_000..].to_vec();
        let got = offset_ms(&pc, &room, -800, 1500).unwrap();
        assert!((got + 1000).abs() <= 2, "offset {got} ms");
    }

    #[test]
    fn unrelated_sound_gives_no_offset() {
        assert_eq!(offset_ms(&speech(10.0, 1), &speech(10.0, 99), 0, 1000), None);
        assert_eq!(offset_ms(&vec![0.0; 16_000], &vec![0.0; 16_000], 0, 500), None, "silence");
    }

    #[test]
    fn overlay_averages_the_overlap_on_the_reference_timeline() {
        let a = vec![1.0f32; 16_000];
        let b = vec![0.0f32; 16_000];
        let m = overlay(&a, &b, 500);
        assert_eq!(m.len(), 24_000);
        assert_eq!((m[0], m[8_000], m[20_000]), (1.0, 0.5, 0.0));
        let m = overlay(&a, &b, -500);
        assert_eq!(m.len(), 16_000, "what the phone heard before the PC started is left out");
        assert_eq!((m[0], m[7_999], m[8_000]), (0.5, 0.5, 1.0));
    }

    #[test]
    fn a_foreign_offset_is_bounded_and_never_overflows() {
        assert_eq!(accepted_offset(1200, 60_000), 1200);
        assert_eq!(accepted_offset(-MAX_OFFSET_MS, 0), -MAX_OFFSET_MS, "six hours are always allowed");
        assert_eq!(accepted_offset(MAX_OFFSET_MS + 1, 0), 0);
        assert_eq!(accepted_offset(9 * 3600 * 1000, 10 * 3600 * 1000), 9 * 3600 * 1000, "within a long recording");
        assert_eq!(accepted_offset(i64::MIN, u64::MAX), 0);
        assert_eq!(accepted_offset(i64::MAX, 0), 0);

        let a = speech(3.0, 5);
        for off in [i64::MIN, i64::MIN + 1, i64::MAX, MAX_OFFSET_MS, -MAX_OFFSET_MS] {
            assert_eq!(offset_ms(&a, &a, off, SEARCH_MS), None, "{off}");
            assert_eq!(offset_ms(&a, &a, 0, off), offset_ms(&a, &a, 0, MAX_OFFSET_MS.min(off.max(10))), "search {off}");
            let m = overlay(&a, &a, off);
            assert!(m.len() <= a.len() + MAX_OVERHANG_SAMPLES, "{off}: {} samples", m.len());
        }
        // far past the end: the reference alone, not hours of silence
        assert_eq!(overlay(&a, &a, 3600 * 1000), a);
        // a little past the end still counts
        assert_eq!(overlay(&a, &a, 2000).len(), a.len() + 2 * RATE as usize);
        use nurvoice_base::audio::Source;
        let tracks = vec![(Source::Mic { target: None }, a.clone()), (Source::Phone { device: None }, a.clone())];
        assert_eq!(lay_phone_over(tracks, &[i64::MIN, i64::MAX])[0].1, a);
    }

    #[test]
    fn the_phone_goes_onto_the_microphone_and_the_other_side_stays() {
        use nurvoice_base::audio::Source;
        let room = speech(12.0, 3);
        let start = RATE as usize;
        let phone: Vec<f32> = room[start..].iter().map(|s| s * 0.5).collect();
        let desktop = vec![0.01f32; room.len()];
        let tracks = vec![
            (Source::Mic { target: None }, room.clone()),
            (Source::Desktop { sink: None }, desktop.clone()),
            (Source::Phone { device: Some("iphone".into()) }, phone),
        ];
        // the phone's clock said 1.2 s after the gespräch started
        let out = lay_phone_over(tracks, &[0, 0, 1200]);
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0].0, Source::Mic { .. }) && matches!(out[1].0, Source::Desktop { .. }));
        assert_eq!(out[0].1.len(), room.len());
        // laid at the right place the two agree: the average is 0.75 of the room
        let k = 5 * RATE as usize;
        assert!((out[0].1[k] - room[k] * 0.75).abs() < 1e-4, "{} vs {}", out[0].1[k], room[k] * 0.75);
        assert_eq!(out[1].1, desktop);
        let plain = vec![(Source::Mic { target: None }, room.clone())];
        assert_eq!(lay_phone_over(plain, &[0])[0].1, room, "without a phone nothing changes");
    }
}
