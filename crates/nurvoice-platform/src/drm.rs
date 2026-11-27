//! The graphics cards Linux lists under /sys/class/drm, read without any
//! driver library: the daemon names an AMD or Intel card with it, the UI
//! uses it when the daemon does not answer.

use std::path::Path;

use nurvoice_base::ports::{GpuInfo, GpuVendor};

/// The card of this machine with the most dedicated memory, see [`drm_card`].
pub fn card() -> Option<GpuInfo> {
    let ids = PCI_IDS.iter().find_map(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    drm_card(Path::new("/sys/class/drm"), &ids)
}

/// Where distributions keep the PCI name list (hwdata, pciutils).
const PCI_IDS: &[&str] = &["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids", "/usr/share/pci.ids"];

/// The graphics card under `drm` (normally /sys/class/drm) with the most
/// dedicated memory: `cardN/device/` gives vendor, device and, for amdgpu,
/// `mem_info_vram_total`. Integrated Intel graphics report 0. The name comes
/// from `pci_ids` (the text of pci.ids) when it knows the device.
pub fn drm_card(drm: &Path, pci_ids: &str) -> Option<GpuInfo> {
    let hex = |p: &Path| -> Option<u16> {
        let s = std::fs::read_to_string(p).ok()?;
        u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
    };
    let mut cards: Vec<(GpuInfo, String)> = Vec::new();
    for e in std::fs::read_dir(drm).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // card0, card1 ...; card0-DP-1 are its outputs
        if !name.strip_prefix("card").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        let dev = e.path().join("device");
        let (Some(vendor_id), Some(device_id)) = (hex(&dev.join("vendor")), hex(&dev.join("device"))) else { continue };
        let driver = std::fs::read_link(dev.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let vram = std::fs::read_to_string(dev.join("mem_info_vram_total"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let vendor = GpuVendor::from_pci(vendor_id);
        let name = pci_name(pci_ids, vendor_id, device_id).unwrap_or_else(|| {
            match vendor {
                GpuVendor::Nvidia => "NVIDIA",
                GpuVendor::Amd => "AMD Radeon",
                GpuVendor::Intel => "Intel Graphics",
                GpuVendor::Other => "GPU",
            }
            .to_string()
        });
        cards.push((GpuInfo { name, vram_total_mb: vram / (1024 * 1024), vendor }, driver));
    }
    // a card without a driver bound does not render anything
    cards.retain(|(_, driver)| !driver.is_empty());
    cards.into_iter().map(|(c, _)| c).max_by_key(|c| c.vram_total_mb)
}

/// Device name from pci.ids: "1002 Advanced Micro Devices..." starts a
/// vendor, "\t13c0  Granite Ridge [Radeon Graphics]" one of its devices.
pub fn pci_name(pci_ids: &str, vendor: u16, device: u16) -> Option<String> {
    let (v, d) = (format!("{vendor:04x}"), format!("{device:04x}"));
    let mut in_vendor = false;
    for line in pci_ids.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            in_vendor = line.get(..4) == Some(v.as_str());
            continue;
        }
        if in_vendor && !line.starts_with("\t\t") && line.get(1..5) == Some(d.as_str()) {
            return Some(line[5..].trim().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDS: &str = "# comment\n10de  NVIDIA Corporation\n\t2482  GA104 [GeForce RTX 3070 Ti]\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t13c0  Granite Ridge [Radeon Graphics]\n\t\t1002 13c0  Sub device\n\t744c  Navi 31 [Radeon RX 7900 XT/7900 XTX]\n8086  Intel Corporation\n\t7d55  Meteor Lake-P [Intel Arc Graphics]\n";

    #[test]
    fn names_from_pci_ids() {
        assert_eq!(pci_name(IDS, 0x1002, 0x744c).as_deref(), Some("Navi 31 [Radeon RX 7900 XT/7900 XTX]"));
        assert_eq!(pci_name(IDS, 0x8086, 0x7d55).as_deref(), Some("Meteor Lake-P [Intel Arc Graphics]"));
        assert_eq!(pci_name(IDS, 0x8086, 0x13c0), None, "device of another vendor");
        assert_eq!(pci_name("", 0x1002, 0x744c), None);
    }

    fn card(root: &Path, n: &str, vendor: &str, device: &str, driver: Option<&str>, vram: Option<u64>) {
        let dev = root.join(n).join("device");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("vendor"), format!("{vendor}\n")).unwrap();
        std::fs::write(dev.join("device"), format!("{device}\n")).unwrap();
        if let Some(d) = driver {
            let target = root.join("drivers").join(d);
            std::fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(&target, dev.join("driver")).unwrap();
        }
        if let Some(v) = vram {
            std::fs::write(dev.join("mem_info_vram_total"), format!("{v}\n")).unwrap();
        }
    }

    #[test]
    fn the_card_with_most_memory_wins() {
        let d = std::env::temp_dir().join(format!("nv-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(drm_card(&d, IDS).is_none(), "no card");

        card(&d, "card0", "0x8086", "0x7d55", Some("i915"), None);
        std::fs::create_dir_all(d.join("card0-eDP-1")).unwrap();
        let c = drm_card(&d, IDS).unwrap();
        assert_eq!((c.name.as_str(), c.vram_total_mb, c.vendor), ("Meteor Lake-P [Intel Arc Graphics]", 0, GpuVendor::Intel));

        card(&d, "card1", "0x1002", "0x744c", Some("amdgpu"), Some(20 << 30));
        card(&d, "card2", "0x1002", "0x13c0", None, Some(64 << 30));
        let c = drm_card(&d, "").unwrap();
        assert_eq!((c.name.as_str(), c.vram_total_mb, c.vendor), ("AMD Radeon", 20 * 1024, GpuVendor::Amd), "card2 has no driver");
        std::fs::remove_dir_all(d).unwrap();
    }
}
