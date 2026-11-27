//! Which capture device a `mic` (or desktop `sink`) setting means, for the
//! backends that list devices themselves (cpal on Windows and macOS).

/// A device as the backend lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Stable id (cpal's `DeviceId` as text); the value the UI stores.
    pub id: String,
    pub name: String,
}

/// Index of the device `wanted` names: the id, else the exact name, else the
/// name ignoring case (hand-written configs). None when nothing matches;
/// the caller reports that instead of falling back to the default device.
pub fn pick(wanted: &str, devices: &[Listed]) -> Option<usize> {
    let wanted = wanted.trim();
    devices
        .iter()
        .position(|d| d.id == wanted)
        .or_else(|| devices.iter().position(|d| d.name == wanted))
        .or_else(|| devices.iter().position(|d| d.name.eq_ignore_ascii_case(wanted)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(id: &str, name: &str) -> Listed {
        Listed { id: id.into(), name: name.into() }
    }

    #[test]
    fn id_before_name_and_no_fallback() {
        let devs = [l("wasapi:{0.0.1.00000000}.{a}", "Headset (Jabra)"), l("wasapi:{0.0.1.00000000}.{b}", "Mikrofon")];
        assert_eq!(pick("wasapi:{0.0.1.00000000}.{b}", &devs), Some(1));
        assert_eq!(pick("Headset (Jabra)", &devs), Some(0));
        assert_eq!(pick(" mikrofon ", &devs), Some(1));
        assert_eq!(pick("USB", &devs), None);
        // an id that looks like another device's name still means the id
        let tricky = [l("x", "y"), l("y", "z")];
        assert_eq!(pick("y", &tricky), Some(1));
    }
}
