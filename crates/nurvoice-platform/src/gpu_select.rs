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
//! - The total comes from the registry: `HardwareInformation.qwMemorySize`
//!   below the display adapter class key, next to `DriverDesc` (the name).
//!
//! The LUID in instance names is upper-case hex; it is compared as written.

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

/// Utilization in percent from `(instance, value)` pairs of `GPU Engine`:
/// per adapter and engine type summed over processes, per adapter the
/// busiest engine type, overall the busiest adapter, at most 100. No
/// instances means an idle GPU.
pub fn utilization(samples: &[(String, f64)]) -> u32 {
    let mut per: HashMap<(&str, &str), f64> = HashMap::new();
    for (name, v) in samples {
        let (Some(l), Some(e)) = (luid(name), engine_type(name)) else { continue };
        if v.is_finite() && *v > 0.0 {
            *per.entry((l, e)).or_default() += v;
        }
    }
    let busiest = per.values().fold(0.0_f64, |a, &b| a.max(b));
    busiest.round().clamp(0.0, 100.0) as u32
}

/// Dedicated memory in use, in bytes, on the adapter that uses the most.
pub fn dedicated_used(samples: &[(String, f64)]) -> u64 {
    samples.iter().filter(|(_, v)| v.is_finite() && *v > 0.0).map(|(_, v)| *v as u64).max().unwrap_or(0)
}

/// The adapter to report from the registry list (`DriverDesc`, memory
/// size): the one with the most dedicated memory, which is the discrete
/// card on a hybrid laptop and skips the basic render driver.
pub fn pick_adapter(adapters: &[(String, u64)]) -> Option<(String, u64)> {
    adapters.iter().filter(|(n, _)| !n.is_empty()).max_by_key(|(_, m)| *m).cloned()
}

/// Free dedicated memory in MiB. Without dedicated memory (integrated
/// graphics) the memory criterion does not apply: reported as unlimited.
pub fn free_mb(total_bytes: u64, used_bytes: u64) -> u64 {
    if total_bytes == 0 { u64::MAX } else { total_bytes.saturating_sub(used_bytes) >> 20 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DGPU: &str = "luid_0x00000000_0x0000EFF1_phys_0";
    const IGPU: &str = "luid_0x00000000_0x0000A2B4_phys_0";

    fn eng(pid: u32, l: &str, n: u32, t: &str, v: f64) -> (String, f64) {
        (format!("pid_{pid}_{l}_eng_{n}_engtype_{t}"), v)
    }

    #[test]
    fn parts_of_instance_names() {
        let n = "pid_1234_luid_0x00000000_0x0000EFF1_phys_0_eng_0_engtype_3D";
        assert_eq!(luid(n), Some("luid_0x00000000_0x0000EFF1"));
        assert_eq!(engine_type(n), Some("3D"));
        assert_eq!(luid("luid_0x00000000_0x0000EFF1_phys_0"), Some("luid_0x00000000_0x0000EFF1"));
        assert_eq!(engine_type("pid_1_luid_0x0_0x1_phys_0_eng_5_engtype_Compute_0"), Some("Compute_0"));
        assert_eq!(luid("pid_1_engtype_3D"), None);
        assert_eq!(engine_type("pid_1_luid_0x0_0x1_phys_0_eng_0"), None);
    }

    #[test]
    fn busiest_engine_summed_over_processes() {
        let s = vec![
            eng(10, DGPU, 0, "3D", 30.0),
            eng(11, DGPU, 0, "3D", 25.0),
            eng(12, DGPU, 5, "Compute_0", 40.0),
            eng(13, IGPU, 0, "3D", 20.0),
            eng(14, DGPU, 2, "VideoDecode", f64::NAN),
            ("garbage".into(), 99.0),
        ];
        assert_eq!(utilization(&s), 55);
        assert_eq!(utilization(&[eng(1, DGPU, 0, "3D", 70.0), eng(2, DGPU, 0, "3D", 60.0)]), 100);
        assert_eq!(utilization(&[]), 0, "no instances: nothing uses the GPU");
    }

    #[test]
    fn memory() {
        let mem = vec![(format!("{DGPU}_phys_0"), 2.5e9), (format!("{IGPU}_phys_0"), 3.0e8)];
        assert_eq!(dedicated_used(&mem), 2_500_000_000);
        assert_eq!(free_mb(8 << 30, 2 << 30), 6 << 10);
        assert_eq!(free_mb(0, 123), u64::MAX);
        assert_eq!(free_mb(1 << 30, 2 << 30), 0);
        let adapters = vec![
            ("Intel(R) UHD Graphics".to_string(), 128 << 20),
            ("NVIDIA RTX A1000 Laptop GPU".to_string(), 4 << 30),
            ("Microsoft Basic Render Driver".to_string(), 0),
            (String::new(), 1 << 40),
        ];
        assert_eq!(pick_adapter(&adapters), Some(("NVIDIA RTX A1000 Laptop GPU".to_string(), 4 << 30)));
        assert_eq!(pick_adapter(&[]), None);
    }
}
