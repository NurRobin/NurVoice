//! Turning Windows performance counters into one GPU reading, for the PDH
//! fallback of the GPU probe (cards without NVML).
//!
//! Counter sets, read with English names (`PdhAddEnglishCounterW`) so a
//! German Windows finds them too:
//!
//! - `\GPU Engine(*)\Utilization Percentage`: one instance per process and
//!   engine, named `pid_1234_luid_0x00000000_0x0000EFF1_phys_0_eng_0_engtype_3D`.
//!   Task Manager shows per adapter the busiest engine type, each summed over
//!   all processes. While no process uses the GPU there are no instances.
//! - `\GPU Adapter Memory(*)\Dedicated Usage`: bytes of dedicated memory in
//!   use, one instance per adapter (`luid_0x…_0x…_phys_0`).
//! - DXGI supplies the name, LUID and dedicated memory of the same adapter.
//!
//! Match hex digits case-insensitively.

use std::collections::HashMap;

/// The `luid_0x…_0x…` part of an instance name.
pub fn luid(instance: &str) -> Option<&str> {
    let start = instance.find("luid_0x")?;
    let rest = &instance[start..];
    // luid_0x<high>_0x<low>: the second "_0x" starts the low part
    let end = rest.match_indices("_0x").nth(1).map(|(i, _)| i + 3)?;
    let tail = &rest[end..];
    let hex = tail.bytes().take_while(u8::is_ascii_hexdigit).count();
    (hex > 0).then(|| &rest[..end + hex])
}

/// The engine type after `engtype_` (`3D`, `Compute_0`, `VideoDecode`, …).
pub fn engine_type(instance: &str) -> Option<&str> {
    let i = instance.find("engtype_")?;
    let t = &instance[i + "engtype_".len()..];
    (!t.is_empty()).then_some(t)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Adapter {
    pub name: String,
    pub luid: String,
    pub total_bytes: u64,
}

/// Prefer the NVIDIA device selected by NVML. Otherwise use the hardware
/// adapter with the most dedicated memory. Never combine different GPUs.
pub fn pick_adapter(adapters: Vec<Adapter>, nvidia: Option<&str>) -> Option<Adapter> {
    let adapters = adapters.into_iter().filter(|a| !a.name.is_empty());
    if let Some(name) = nvidia {
        // A name alone cannot identify one of two identical boards. Let the
        // caller query its NVML device directly instead of guessing a LUID.
        let mut matches = adapters.filter(|a| a.name.eq_ignore_ascii_case(name));
        let first = matches.next()?;
        return matches.next().is_none().then_some(first);
    }
    adapters.max_by_key(|a| a.total_bytes)
}

impl Adapter {
    fn matches(&self, name: &str) -> bool {
        luid(name).is_some_and(|id| id.eq_ignore_ascii_case(&self.luid))
    }

    /// The busiest engine type, summed over processes on this adapter.
    pub fn utilization(&self, samples: &[(String, f64)]) -> u32 {
        let mut per: HashMap<&str, f64> = HashMap::new();
        for (name, v) in samples {
            if self.matches(name)
                && v.is_finite()
                && *v > 0.0
                && let Some(e) = engine_type(name)
            {
                *per.entry(e).or_default() += v;
            }
        }
        let busiest = per.values().fold(0.0_f64, |a, &b| a.max(b));
        busiest.round().clamp(0.0, 100.0) as u32
    }

    pub fn dedicated_used(&self, samples: &[(String, f64)]) -> Option<u64> {
        samples
            .iter()
            .filter(|(name, v)| self.matches(name) && v.is_finite() && *v >= 0.0)
            .map(|(_, v)| *v as u64)
            .max()
    }
}

/// Free dedicated memory in MiB. Without dedicated memory (integrated
/// graphics) the memory criterion does not apply: reported as unlimited.
pub fn free_mb(total_bytes: u64, used_bytes: u64) -> u64 {
    if total_bytes == 0 {
        u64::MAX
    } else {
        total_bytes.saturating_sub(used_bytes) >> 20
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DGPU: &str = "luid_0x00000000_0x0000EFF1_phys_0";
    const IGPU: &str = "luid_0x00000000_0x0000A2B4_phys_0";

    fn discrete() -> Adapter {
        Adapter {
            name: "NVIDIA".into(),
            luid: luid(DGPU).unwrap().to_lowercase(),
            total_bytes: 4 << 30,
        }
    }

    fn eng(pid: u32, l: &str, n: u32, t: &str, v: f64) -> (String, f64) {
        (format!("pid_{pid}_{l}_eng_{n}_engtype_{t}"), v)
    }

    #[test]
    fn parts_of_instance_names() {
        let n = "pid_1234_luid_0x00000000_0x0000EFF1_phys_0_eng_0_engtype_3D";
        assert_eq!(luid(n), Some("luid_0x00000000_0x0000EFF1"));
        assert_eq!(engine_type(n), Some("3D"));
        assert_eq!(
            luid("luid_0x00000000_0x0000EFF1_phys_0"),
            Some("luid_0x00000000_0x0000EFF1")
        );
        assert_eq!(
            engine_type("pid_1_luid_0x0_0x1_phys_0_eng_5_engtype_Compute_0"),
            Some("Compute_0")
        );
        assert_eq!(luid("pid_1_engtype_3D"), None);
        assert_eq!(engine_type("pid_1_luid_0x0_0x1_phys_0_eng_0"), None);
    }

    #[test]
    fn busiest_engine_summed_over_processes() {
        let s = vec![
            eng(10, DGPU, 0, "3D", 30.0),
            eng(11, DGPU, 0, "3D", 25.0),
            eng(12, DGPU, 5, "Compute_0", 40.0),
            eng(13, IGPU, 0, "VideoDecode", 100.0),
            eng(14, DGPU, 2, "VideoDecode", f64::NAN),
            ("garbage".into(), 99.0),
        ];
        assert_eq!(discrete().utilization(&s), 55);
        assert_eq!(
            discrete().utilization(&[eng(1, DGPU, 0, "3D", 70.0), eng(2, DGPU, 0, "3D", 60.0)]),
            100
        );
        assert_eq!(discrete().utilization(&[]), 0, "no instances: nothing uses the GPU");
    }

    #[test]
    fn identical_nvidia_names_fall_back_to_nvml_in_either_order() {
        let a = discrete();
        let b = Adapter {
            luid: IGPU.into(),
            total_bytes: a.total_bytes * 2,
            ..a.clone()
        };
        for cards in [vec![a.clone(), b.clone()], vec![b, a.clone()]] {
            assert_eq!(pick_adapter(cards, Some(&a.name)), None);
        }
        assert_eq!(pick_adapter(vec![a.clone()], Some(&a.name)), Some(a));
    }

    #[test]
    fn memory() {
        let mem = vec![(format!("{DGPU}_phys_0"), 2.5e9), (format!("{IGPU}_phys_0"), 4.0e9)];
        assert_eq!(discrete().dedicated_used(&mem), Some(2_500_000_000));
        assert_eq!(discrete().dedicated_used(&mem[1..]), None);
        assert_eq!(free_mb(8 << 30, 2 << 30), 6 << 10);
        assert_eq!(free_mb(0, 123), u64::MAX);
        assert_eq!(free_mb(1 << 30, 2 << 30), 0);
        let integrated = Adapter {
            name: "Intel".into(),
            luid: IGPU.into(),
            total_bytes: 128 << 20,
        };
        let adapters = vec![integrated, discrete()];
        assert_eq!(pick_adapter(adapters.clone(), None), Some(discrete()));
        assert_eq!(pick_adapter(adapters, Some("missing")), None);
    }
}
