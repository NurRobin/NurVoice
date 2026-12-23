//! Jobs that meet a game which began during our own work, on a simulated
//! card: samples of 200 ms and a momentary value renewed every 500 ms.
//! Times are milliseconds since the start of the simulation.

use super::*;
use crate::{Gate, Policy};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Readings {
    History,
    Counter,
    Momentary,
}

struct Card<F> {
    start: Instant,
    /// Load of others at a time.
    others: F,
    runs: Vec<(u64, u64)>,
    readings: Readings,
    ring: Ring,
    gate: Gate,
    refreshed: u64,
    counted: Option<u64>,
}

impl<F: Fn(u64) -> u32> Card<F> {
    fn new(readings: Readings, others: F) -> Self {
        let ring = Ring::default();
        Self {
            start: Instant::now(),
            others,
            runs: Vec::new(),
            readings,
            gate: Gate::new(ring.own.clone()),
            ring,
            refreshed: 0,
            counted: None,
        }
    }

    fn at(&self, ms: u64) -> Instant {
        self.start + Duration::from_millis(ms)
    }

    fn average(&self, from: u64, to: u64) -> u32 {
        let load = |ms| match self.runs.iter().any(|r| (r.0..r.1).contains(&ms)) {
            true => 100,
            false => (self.others)(ms),
        };
        let parts = (from..to).step_by(20);
        parts.clone().map(load).sum::<u32>() / parts.count() as u32
    }

    fn refresh(&mut self, ms: u64) {
        let last = ms / 200;
        let mut samples: Vec<_> = (last.saturating_sub(70).max(1)..=last)
            .map(|i| (i * 200_000, self.average((i - 1) * 200, i * 200), false))
            .collect();
        self.ring.mark(&mut samples, self.at(ms), Duration::from_millis(ms));
        self.ring.append(&samples, Duration::from_secs(60), self.at(ms));
        self.refreshed = ms;
    }

    /// What the background sampler does meanwhile.
    fn pass(&mut self, until: u64) {
        while self.readings == Readings::History && self.refreshed + 12_000 < until {
            self.refresh(self.refreshed + 12_000);
        }
    }

    fn read(&mut self, ms: u64) -> GpuReading {
        let sample = |util_pct| GpuSample {
            util_pct,
            mem_used_mb: 0,
            mem_free_mb: 8192,
        };
        let renewed = ms / 500 * 500;
        let momentary = sample(self.average(renewed - 500, renewed));
        match self.readings {
            Readings::Momentary => GpuReading::Current(momentary),
            Readings::History => {
                self.pass(ms);
                self.refresh(ms);
                let history = self.ring.history(self.at(ms), Duration::from_millis(ms));
                GpuReading::History(momentary, history)
            }
            Readings::Counter => match self.counted {
                Some(last) if ms - last < 1000 => GpuReading::Priming,
                last => {
                    self.counted = Some(ms);
                    match last.map(|last| (last, ms - last)) {
                        None => GpuReading::Priming,
                        Some((_, 60_000..)) => GpuReading::Stale,
                        Some((last, span)) => {
                            GpuReading::Counter(sample(self.average(last, ms)), Duration::from_millis(span))
                        }
                    }
                }
            },
        }
    }

    /// When a job that arrives at `ms` starts, if it does before `until`.
    fn admit(&mut self, mut ms: u64, until: u64) -> Option<u64> {
        while ms < until {
            let reading = self.read(ms);
            self.gate.observe(self.at(ms), Policy::default(), &reading);
            let Some(next) = self.gate.next else { return Some(ms) };
            ms = (next - self.start).as_millis() as u64 + 1;
        }
        None
    }

    fn run(&mut self, from: u64, to: u64) {
        self.runs.push((from, to));
        self.ring.own.begin_at(self.at(from));
        self.pass(to);
        self.ring.own.end_at(self.at(to));
    }
}

/// Evenly distributed in 0..=60, new every 300 ms.
fn noise(game: u64, ms: u64) -> u32 {
    let mut x = ((game << 32) | (ms / 300)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    ((x ^ (x >> 32)) % 61) as u32
}

/// In how many of 100 games a job started, the next one always `gap` after
/// the last. Each game lasts two minutes and begins during a run.
fn invaded(readings: Readings, gap: u64, game: fn(u64, u64) -> u32) -> usize {
    let started = |seed: &u64| {
        let load = |ms| match ms {
            100_000..220_000 => game(*seed, ms),
            _ => 3,
        };
        let mut card = Card::new(readings, load);
        let first = card.admit(30_000 + seed * 7, 99_000).expect("the card is idle");
        let end = first.max(98_000) + 5_000;
        card.run(end - 5_000, end);
        card.admit(end + gap, 220_000).is_some()
    };
    (0..100).filter(started).count()
}

#[test]
fn a_game_that_began_during_our_work_is_rarely_mistaken_for_an_idle_card() {
    type Game = fn(u64, u64) -> u32;
    // Load, and the most games out of 100 with driver history and without.
    let games: [(&str, Game, usize, usize); 4] = [
        ("steady 90 %", |_, _| 90, 0, 0),
        (
            "90 %, 1 s of every 8 s 15 %",
            |s, ms| if (ms + s * 397) % 8000 < 1000 { 15 } else { 90 },
            0,
            0,
        ),
        ("30 to 90 %", |s, ms| 30 + noise(s, ms), 1, 1),
        ("20 to 80 %", |s, ms| 20 + noise(s, ms), 5, 15),
    ];
    for readings in [Readings::History, Readings::Counter, Readings::Momentary] {
        for (name, game, with, without) in games {
            for gap in [100, 1000, 13_000] {
                let count = invaded(readings, gap, game);
                println!("{readings:?}, {name}, next job after {gap} ms: {count} of 100");
                let limit = if readings == Readings::History { with } else { without };
                assert!(count <= limit, "{readings:?}, {name}, {gap} ms: {count} of 100");
            }
        }
    }
}

#[test]
fn on_an_idle_card_the_next_job_waits_at_most_a_moment() {
    for (readings, limit) in [
        (Readings::History, 1700),
        (Readings::Counter, 2300),
        (Readings::Momentary, 2100),
    ] {
        for (length, gap) in [(300, 0), (5000, 0), (300, 1000), (5000, 13_000)] {
            let wait = |phase: u64| {
                let mut card = Card::new(readings, |_| 5);
                let first = card.admit(70_000 + phase, 200_000).unwrap();
                let arrives = first + length + gap;
                card.run(first, first + length);
                card.admit(arrives, 200_000).unwrap() - arrives
            };
            let longest = (0..1000).step_by(37).map(wait).max().unwrap();
            println!("{readings:?}, run of {length} ms, {gap} ms ago: {longest} ms");
            assert!(longest <= limit, "{readings:?}, {length}, {gap}: {longest} ms");
            assert!(readings != Readings::History || gap < 2000 || longest == 0);
        }
    }
}

#[test]
fn a_dip_right_after_our_run_does_not_hide_a_game() {
    let mut card = Card::new(Readings::History, |ms| match ms {
        106_600..107_200 => 20,
        100_000.. => 90,
        _ => 3,
    });
    assert_eq!(card.admit(98_000, 98_500), Some(98_000));
    card.run(98_000, 105_000);
    assert_eq!(card.admit(105_300, 200_000), None);
}
