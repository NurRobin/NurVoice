//! Bonjour / mDNS on the home network: a node announces
//! [`BONJOUR_SERVICE`], a client finds it by its device id.
//!
//! Built on `mdns-sd` (pure Rust, its own thread, no async runtime). The
//! responder thread sleeps until an mDNS packet or a command arrives; its
//! periodic interface check (every 5 s by default) is switched off. After a
//! network change the owner calls [`Announcer::network_changed`], which
//! restarts the responder when the addresses to announce on changed;
//! [`Announcer::follow_network`] does that by itself on address
//! notifications ([`crate::ifwatch`], Linux).
//!
//! A node answers only on the interfaces a phone can reach it by
//! ([`InterfaceFilter`]): not on loopback, container and VM bridges, veth
//! pairs or VPN tunnels, and without link-local addresses where the
//! interface has a routable one. Each interface answers with its own
//! addresses only (`mdns-sd` does that per interface).
//!
//! A client orders what it found by [`rank_addr`]: addresses in one of its
//! own subnets first, loopback and link-local last.

use crate::NetError;
use mdns_sd::{IfKind, IfPredicate, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use nurvoice_proto::api::Roles;
use nurvoice_proto::endpoints::{
    BONJOUR_SERVICE, TXT_DEVICE, TXT_FINGERPRINT, TXT_PROTO, TXT_ROLES,
};
use nurvoice_proto::sync::DeviceId;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The full DNS-SD service type.
pub fn service_type() -> String {
    format!("{BONJOUR_SERVICE}.local.")
}

fn mdns_err(e: mdns_sd::Error) -> NetError {
    NetError::Config(format!("mDNS: {e}"))
}

/// What a node announces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement {
    pub device: DeviceId,
    /// Display name ("desk").
    pub name: String,
    pub roles: Roles,
    /// TCP port of the HTTPS listener.
    pub port: u16,
    /// [`crate::tls::NodeCert::fingerprint_short`].
    pub fingerprint_short: Option<String>,
}

/// Longest mDNS instance label in bytes (mdns-sd rejects anything longer).
const MAX_INSTANCE_BYTES: usize = 63;

/// "<name> <short id>", at most 63 bytes. The display name is cut on a char
/// boundary (and at 40 characters) so multi-byte names still fit.
fn instance_name(name: &str, short: &str) -> String {
    let budget = MAX_INSTANCE_BYTES - short.len() - 1;
    let mut used = 0;
    let label: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .take_while(|c| {
            used += c.len_utf8();
            used <= budget
        })
        .collect();
    if label.is_empty() {
        format!("NurVoice {short}")
    } else {
        format!("{label} {short}")
    }
}

impl Announcement {
    /// The service record; addresses are filled in from the interfaces.
    pub fn service_info(&self) -> Result<ServiceInfo, NetError> {
        let id = self.device.to_string();
        let short = &id[..8];
        let instance = instance_name(&self.name, short);
        let host = format!("nurvoice-{short}.local.");
        let mut txt = vec![
            (TXT_DEVICE.to_string(), id.clone()),
            (TXT_ROLES.to_string(), self.roles.to_csv()),
            (
                TXT_PROTO.to_string(),
                nurvoice_proto::PROTOCOL_VERSION.to_string(),
            ),
        ];
        if let Some(fp) = &self.fingerprint_short {
            txt.push((TXT_FINGERPRINT.to_string(), fp.clone()));
        }
        let info = ServiceInfo::new(
            &service_type(),
            &instance,
            &host,
            "",
            self.port,
            txt.as_slice(),
        )
        .map_err(mdns_err)?;
        Ok(info.enable_addr_auto())
    }
}

/// Interface name prefixes that never carry the home network: container
/// and VM bridges, veth pairs, VPN and overlay tunnels.
pub const VIRTUAL_PREFIXES: &[&str] = &[
    "docker",
    "br-",
    "veth",
    "virbr",
    "vnet",
    "vmnet",
    "vboxnet",
    "tun",
    "tap",
    "wg",
    "wt",
    "tailscale",
    "zt",
    "nb-",
    "incusbr",
    "lxdbr",
    "lxcbr",
    "podman",
    "cni",
    "flannel",
    "cali",
    "vxlan",
    "utun",
    "awdl",
    "llw",
    "anpi",
    "ipsec",
    "ppp",
];

/// Which interfaces a node announces itself on (`[node] bonjour_interfaces`
/// and `bonjour_ignore`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InterfaceFilter {
    /// Only these interfaces; empty: every interface that looks like a home
    /// network. A name ending in `*` matches by prefix ("en*").
    pub only: Vec<String>,
    /// Never these, on top of [`VIRTUAL_PREFIXES`] (same patterns).
    pub ignore: Vec<String>,
}

/// What the system says about an interface, beside its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IfaceKind {
    /// A network card (Wi-Fi, Ethernet), or a bond or VLAN on one.
    Physical,
    /// A bridge with a network card among its ports (the LAN bridge of a VM host).
    LanBridge,
    /// A bridge of containers or VMs only, a tunnel, a WireGuard interface,
    /// a veth pair.
    Virtual,
    /// Not known (no sysfs): the name decides.
    Unknown,
}

/// One address of one interface, as the filter sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IfaceAddr {
    pub name: String,
    pub ip: IpAddr,
    /// Point-to-point (VPN tunnels).
    pub p2p: bool,
    pub kind: IfaceKind,
}

fn pattern_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

/// IPv4 169.254/16 or IPv6 fe80::/10.
pub fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

impl InterfaceFilter {
    /// Listener addresses on the home network. Expand wildcard binds on the
    /// same interfaces we would announce over Bonjour.
    pub fn lan_addrs(&self, tls: &[SocketAddr]) -> Vec<String> {
        let host = host_addrs();
        let picked = self.select(&host);
        let mut out = Vec::new();
        for a in tls {
            if a.ip().is_unspecified() {
                for ip in picked.iter().map(|a| a.ip) {
                    if !is_link_local(ip) && (ip.is_ipv4() == a.is_ipv4() || a.is_ipv6()) {
                        out.push(SocketAddr::new(ip, a.port()).to_string());
                    }
                }
            } else if !a.ip().is_loopback() {
                out.push(a.to_string());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Whether the interface (by name and kind) may carry the announcement.
    /// Named in `only`, it may, whatever it looks like.
    pub fn interface_allowed(&self, name: &str, kind: IfaceKind, p2p: bool) -> bool {
        if !self.only.is_empty() {
            return self.only.iter().any(|p| pattern_matches(p, name));
        }
        if self.ignore.iter().any(|p| pattern_matches(p, name)) {
            return false;
        }
        if VIRTUAL_PREFIXES.iter().any(|p| name.starts_with(p)) {
            return false;
        }
        !p2p && kind != IfaceKind::Virtual
    }

    /// The addresses to announce out of all of this host's: loopback never,
    /// link-local only on an interface without a routable address.
    pub fn select<'a>(&self, all: &'a [IfaceAddr]) -> Vec<&'a IfaceAddr> {
        let allowed: Vec<&IfaceAddr> = all
            .iter()
            .filter(|a| !a.ip.is_loopback() && !a.ip.is_unspecified())
            .filter(|a| self.interface_allowed(&a.name, a.kind, a.p2p))
            .collect();
        let routable: HashSet<&str> = allowed
            .iter()
            .filter(|a| !is_link_local(a.ip))
            .map(|a| a.name.as_str())
            .collect();
        allowed
            .into_iter()
            .filter(|a| !is_link_local(a.ip) || !routable.contains(a.name.as_str()))
            .collect()
    }
}

/// The kind of interface `name`, from Linux sysfs.
#[cfg(target_os = "linux")]
pub fn iface_kind(name: &str) -> IfaceKind {
    let net = std::path::Path::new("/sys/class/net");
    let dir = net.join(name);
    if !dir.exists() {
        return IfaceKind::Unknown;
    }
    let devtype = std::fs::read_to_string(dir.join("uevent"))
        .ok()
        .and_then(|u| {
            u.lines()
                .find_map(|l| l.strip_prefix("DEVTYPE=").map(str::to_string))
        })
        .unwrap_or_default();
    let card = |d: &std::path::Path| d.join("device").exists() || d.join("bonding").exists();
    if dir.join("tun_flags").exists() || devtype == "wireguard" {
        return IfaceKind::Virtual;
    }
    if dir.join("bridge").exists() {
        let lan = std::fs::read_dir(dir.join("brif"))
            .map(|ports| ports.flatten().any(|p| card(&net.join(p.file_name()))))
            .unwrap_or(false);
        return if lan {
            IfaceKind::LanBridge
        } else {
            IfaceKind::Virtual
        };
    }
    if card(&dir) || devtype == "vlan" {
        return IfaceKind::Physical;
    }
    // veth, dummy, the macvlan of a container and the like
    IfaceKind::Virtual
}

#[cfg(not(target_os = "linux"))]
pub fn iface_kind(_name: &str) -> IfaceKind {
    IfaceKind::Unknown
}

/// This host's interface addresses with their kind.
pub fn host_addrs() -> Vec<IfaceAddr> {
    let list = if_addrs::get_if_addrs().unwrap_or_default();
    let mut kinds: HashMap<String, IfaceKind> = HashMap::new();
    list.iter()
        .map(|i| {
            let kind = *kinds
                .entry(i.name.clone())
                .or_insert_with(|| iface_kind(&i.name));
            IfaceAddr {
                name: i.name.clone(),
                ip: i.ip(),
                p2p: i.is_p2p(),
                kind,
            }
        })
        .collect()
}

/// Keeps a node announced while it lives.
pub struct Announcer {
    daemon: ServiceDaemon,
    info: ServiceInfo,
    filter: InterfaceFilter,
    /// What the responder was started on.
    on: BTreeSet<(String, IpAddr)>,
}

impl std::fmt::Debug for Announcer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Announcer")
            .field("service", &self.info.get_fullname())
            .finish()
    }
}

/// The (interface, address) pairs `filter` lets through now.
fn chosen_addrs(filter: &InterfaceFilter) -> BTreeSet<(String, IpAddr)> {
    filter
        .select(&host_addrs())
        .into_iter()
        .map(|a| (a.name.clone(), a.ip))
        .collect()
}

/// A responder that answers only on `chosen` (every interface but loopback
/// when empty).
fn quiet_daemon(chosen: &BTreeSet<(String, IpAddr)>) -> Result<ServiceDaemon, NetError> {
    let d = ServiceDaemon::new().map_err(mdns_err)?;
    // 0 = no periodic interface polling; see the module docs.
    d.set_ip_check_interval(0).map_err(mdns_err)?;
    let chosen: HashSet<(String, IpAddr)> = chosen.iter().cloned().collect();
    if chosen.is_empty() {
        log::warn!(
            "Bonjour: no interface looks like a home network; announcing on every one but \
             loopback ([node] bonjour_interfaces chooses)"
        );
        d.disable_interface(vec![IfKind::LoopbackV4, IfKind::LoopbackV6])
            .map_err(mdns_err)?;
        return Ok(d);
    }
    let mut shown: Vec<String> = chosen.iter().map(|(n, ip)| format!("{n} {ip}")).collect();
    shown.sort();
    log::info!("Bonjour: announcing on {}", shown.join(", "));
    let chosen = Arc::new(chosen);
    d.disable_interface(IfKind::Predicate(IfPredicate::new(move |i| {
        !chosen.contains(&(i.name.clone(), i.ip()))
    })))
    .map_err(mdns_err)?;
    Ok(d)
}

impl Announcer {
    pub fn start(a: &Announcement, filter: InterfaceFilter) -> Result<Self, NetError> {
        let info = a.service_info()?;
        let on = chosen_addrs(&filter);
        let daemon = quiet_daemon(&on)?;
        if let Err(e) = daemon.register(info.clone()) {
            // Do not leave the daemon thread running behind a failed start.
            log::warn!("mDNS registration failed: {e}");
            let _ = daemon.shutdown();
            return Err(mdns_err(e));
        }
        Ok(Announcer {
            daemon,
            info,
            filter,
            on,
        })
    }

    /// Re-announces on the interfaces present now, if the addresses to
    /// announce on are not the ones the responder runs on. True when it
    /// restarted.
    pub fn network_changed(&mut self) -> Result<bool, NetError> {
        let now = chosen_addrs(&self.filter);
        if now == self.on {
            return Ok(false);
        }
        let daemon = quiet_daemon(&now)?;
        if let Err(e) = daemon.register(self.info.clone()) {
            log::warn!("mDNS re-registration failed: {e}");
            let _ = daemon.shutdown();
            return Err(mdns_err(e));
        }
        let old = std::mem::replace(&mut self.daemon, daemon);
        let _ = old.unregister(self.info.get_fullname());
        let _ = old.shutdown();
        self.on = now;
        Ok(true)
    }

    /// The addresses the responder runs on.
    pub fn announced_on(&self) -> &BTreeSet<(String, IpAddr)> {
        &self.on
    }

    /// Keeps the announcement on the current addresses by itself: after
    /// each settled burst of address notifications it calls
    /// [`Self::network_changed`]. Where the system has no notifications
    /// ([`crate::ifwatch::watch`] fails) it stays on the addresses it
    /// started with, as before.
    pub fn follow_network(self) -> Following {
        self.follow_network_then(|| {})
    }

    /// [`Self::follow_network`], calling `after` each time it announced
    /// again (for whoever shows the addresses).
    pub fn follow_network_then(self, after: impl Fn() + Send + Sync + 'static) -> Following {
        let me = Arc::new(Mutex::new(self));
        let weak = Arc::downgrade(&me);
        let watch = crate::ifwatch::watch(move || {
            let Some(me) = weak.upgrade() else { return };
            let mut a = me.lock().unwrap_or_else(|e| e.into_inner());
            match a.network_changed() {
                Ok(true) => {
                    log::info!("Bonjour: the network changed, announced again");
                    drop(a);
                    after();
                }
                Ok(false) => {}
                Err(e) => log::warn!("Bonjour: announcing after a network change: {e}"),
            }
        });
        let watch = match watch {
            Ok(w) => Some(w),
            Err(e) => {
                log::debug!(
                    "Bonjour: no address notifications ({e}); announcing on what is there now"
                );
                None
            }
        };
        Following {
            _watch: watch,
            announcer: me,
        }
    }
}

/// An [`Announcer`] that follows network changes; dropping it stops the
/// watch and the announcement.
pub struct Following {
    // declared first so it drops first: the watch thread has ended before
    // the announcer unregisters
    _watch: Option<crate::ifwatch::AddrWatch>,
    announcer: Arc<Mutex<Announcer>>,
}

impl Following {
    pub fn announcer(&self) -> std::sync::MutexGuard<'_, Announcer> {
        self.announcer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether address notifications are heard on this system.
    pub fn watching(&self) -> bool {
        self._watch.is_some()
    }
}

impl std::fmt::Debug for Following {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Following")
            .field("watching", &self._watch.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for Announcer {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(self.info.get_fullname());
        let _ = self.daemon.shutdown();
    }
}

/// A node seen on the home network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub device: DeviceId,
    pub instance: String,
    pub roles: Roles,
    pub proto: u32,
    pub fingerprint_short: Option<String>,
    /// Usable addresses (IPv4 first; IPv6 link-local left out, it needs a
    /// scope a URL cannot carry portably).
    pub addrs: Vec<SocketAddr>,
}

impl Found {
    pub fn from_resolved(r: &ResolvedService) -> Option<Found> {
        let device = DeviceId::parse(r.get_property_val_str(TXT_DEVICE)?).ok()?;
        let mut addrs: Vec<SocketAddr> = r
            .get_addresses()
            .iter()
            .map(|a| a.to_ip_addr())
            .filter(|ip| match ip {
                IpAddr::V4(_) => true,
                IpAddr::V6(v6) => !v6.is_unicast_link_local(),
            })
            .map(|ip| SocketAddr::new(ip, r.get_port()))
            .collect();
        addrs.sort_by_key(|a| (a.is_ipv6(), *a));
        Some(Found {
            device,
            instance: mdns_sd::instance_name_unescaped(r.get_fullname()),
            roles: Roles::from_csv(r.get_property_val_str(TXT_ROLES).unwrap_or("")),
            proto: r
                .get_property_val_str(TXT_PROTO)
                .and_then(|p| p.parse().ok())
                .unwrap_or(0),
            fingerprint_short: r.get_property_val_str(TXT_FINGERPRINT).map(str::to_string),
            addrs,
        })
    }

    /// `https://ip:port` for each address, in order.
    pub fn urls(&self) -> Vec<String> {
        self.addrs.iter().map(|a| format!("https://{a}")).collect()
    }

    /// Whether the announced fingerprint prefix fits the pinned certificate
    /// (a node that announces none is not ruled out here; pinning decides).
    pub fn matches_pin(&self, pin: &[u8; 32]) -> bool {
        match &self.fingerprint_short {
            Some(fp) => {
                nurvoice_proto::pairing::fingerprint_hex(pin).starts_with(&fp.to_ascii_lowercase())
            }
            None => true,
        }
    }
}

/// A network this device is in: one of its addresses with the prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalNet {
    pub ip: IpAddr,
    pub prefix: u8,
}

impl LocalNet {
    fn bits(ip: IpAddr) -> (u128, u8) {
        match ip {
            IpAddr::V4(v4) => (u32::from(v4) as u128, 32),
            IpAddr::V6(v6) => (u128::from(v6), 128),
        }
    }

    /// Whether `ip` lies in this network.
    pub fn contains(&self, ip: IpAddr) -> bool {
        if self.ip.is_ipv4() != ip.is_ipv4() {
            return false;
        }
        let (a, width) = Self::bits(self.ip);
        let (b, _) = Self::bits(ip);
        let prefix = self.prefix.min(width) as u32;
        if prefix == 0 {
            return true;
        }
        let shift = width as u32 - prefix;
        (a >> shift) == (b >> shift)
    }

    /// The network as text, `10.42.0.0/24`: the key a remembered home
    /// address is kept under.
    pub fn key(&self) -> String {
        let (a, width) = Self::bits(self.ip);
        let prefix = self.prefix.min(width) as u32;
        let mask = if prefix == 0 {
            0
        } else {
            (!0u128 >> (128 - width as u32)) & !((1u128 << (width as u32 - prefix)) - 1)
        };
        let net = a & mask;
        match self.ip {
            IpAddr::V4(_) => format!("{}/{prefix}", std::net::Ipv4Addr::from(net as u32)),
            IpAddr::V6(_) => format!("{}/{prefix}", std::net::Ipv6Addr::from(net)),
        }
    }
}

/// The networks of this device's interfaces, without loopback and
/// link-local ones.
pub fn local_nets() -> Vec<LocalNet> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback() && !is_link_local(i.ip()))
        .map(|i| LocalNet {
            ip: i.ip(),
            prefix: match &i.addr {
                if_addrs::IfAddr::V4(a) => a.prefixlen,
                if_addrs::IfAddr::V6(a) => a.prefixlen,
            },
        })
        .collect()
}

/// How good an address of a found node is to try, lower first: one in a
/// network of this device (the home Wi-Fi), then any other routable one,
/// then a private range this device is not in (a container bridge of the
/// PC), then loopback and link-local, which only work in odd setups.
pub fn rank_addr(ip: IpAddr, nets: &[LocalNet]) -> u8 {
    if ip.is_loopback() || ip.is_unspecified() || is_link_local(ip) {
        return 3;
    }
    if nets.iter().any(|n| n.contains(ip)) {
        return 0;
    }
    let private = match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
        IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
    };
    if private { 2 } else { 1 }
}

/// Browses for `timeout` (blocking) and returns every node found. With
/// `want`, returns as soon as that device has been resolved.
pub fn browse(timeout: Duration, want: Option<DeviceId>) -> Result<Vec<Found>, NetError> {
    let daemon = ServiceDaemon::new().map_err(mdns_err)?;
    let rx = daemon.browse(&service_type()).map_err(mdns_err)?;
    let deadline = Instant::now() + timeout;
    let mut found: Vec<Found> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(r)) => {
                if let Some(f) = Found::from_resolved(&r) {
                    let hit = want == Some(f.device);
                    match found.iter_mut().find(|x| x.device == f.device) {
                        Some(x) => *x = f,
                        None => found.push(f),
                    }
                    if hit {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(&service_type());
    let _ = daemon.shutdown();
    Ok(found)
}

/// [`browse`] on the blocking thread pool.
pub async fn browse_async(
    timeout: Duration,
    want: Option<DeviceId>,
) -> Result<Vec<Found>, NetError> {
    tokio::task::spawn_blocking(move || browse(timeout, want))
        .await
        .map_err(|e| NetError::Config(format!("mDNS browse task: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_unicode_names_stay_within_63_bytes_and_register() {
        let id = DeviceId::new();
        let short = id.to_string()[..8].to_string();
        let names = [
            "中".repeat(40),
            "Ünïcödé-Gerätename-mit-Umlauten-äöüß-und-mehr-Text".to_string(),
            "🎙️".repeat(40),
            "a".repeat(100),
        ];
        for name in names {
            let a = Announcement {
                device: id,
                name,
                roles: Roles::COLLECTION,
                port: 7473,
                fingerprint_short: None,
            };
            let instance = instance_name(&a.name, &short);
            assert!(instance.len() <= 63, "{} bytes: {instance}", instance.len());
            assert!(instance.ends_with(&format!(" {short}")));
            let info = a.service_info().expect("service info within the limit");
            let daemon = ServiceDaemon::new().unwrap();
            let reg = daemon.register(info);
            let _ = daemon.shutdown();
            reg.expect("mdns-sd accepts the instance name");
        }
    }

    #[test]
    fn announcement_round_trips_through_a_resolved_record() {
        let a = Announcement {
            device: DeviceId::new(),
            name: "desk".into(),
            roles: Roles::COLLECTION | Roles::COMPUTE,
            port: 7473,
            fingerprint_short: Some("a1b2c3d4".into()),
        };
        let info = a.service_info().unwrap();
        assert_eq!(info.get_type(), "_nurvoice._tcp.local.");
        // A fixed address stands in for what the daemon fills in from the interfaces.
        let info = ServiceInfo::new(
            info.get_type(),
            &mdns_sd::instance_name_unescaped(info.get_fullname()),
            info.get_hostname(),
            "192.0.2.20,fe80::1,fd00::20",
            a.port,
            info.get_properties().iter().cloned().collect::<Vec<_>>(),
        )
        .unwrap();
        let f = Found::from_resolved(&info.as_resolved_service()).unwrap();
        assert_eq!(f.device, a.device);
        assert_eq!(f.roles, a.roles);
        assert_eq!(f.proto, nurvoice_proto::PROTOCOL_VERSION);
        assert!(f.instance.starts_with("desk "));
        assert_eq!(
            f.urls(),
            vec![
                "https://192.0.2.20:7473".to_string(),
                "https://[fd00::20]:7473".to_string()
            ]
        );
        let mut pin = [0u8; 32];
        pin[..4].copy_from_slice(&[0xa1, 0xb2, 0xc3, 0xd4]);
        assert!(f.matches_pin(&pin));
        assert!(!f.matches_pin(&[0u8; 32]));
    }

    fn addr(name: &str, ip: &str, kind: IfaceKind) -> IfaceAddr {
        IfaceAddr {
            name: name.into(),
            ip: ip.parse().unwrap(),
            p2p: false,
            kind,
        }
    }

    /// The interfaces of a PC with Docker, Incus, NetBird and Wi-Fi.
    fn busy_host() -> Vec<IfaceAddr> {
        use IfaceKind::*;
        let mut wt = addr("wt0", "100.64.0.1", Unknown);
        wt.p2p = true;
        vec![
            addr("lo", "127.0.0.1", Unknown),
            addr("lo", "::1", Unknown),
            addr("wlan0", "10.42.0.27", Physical),
            addr("wlan0", "2001:db8:1::27", Physical),
            addr("wlan0", "fe80::1", Physical),
            addr("docker0", "172.17.0.1", Virtual),
            addr("br-4057435d5dff", "172.28.0.1", Virtual),
            addr("veth12ab", "fe80::2", Virtual),
            addr("incusbr0", "10.0.21.1", Virtual),
            // a bridge of an own project: only sysfs tells it apart
            addr("lab0", "10.246.0.1", Virtual),
            wt,
            addr("eth1", "fe80::3", Physical),
        ]
    }

    fn chosen(f: &InterfaceFilter, all: &[IfaceAddr]) -> Vec<String> {
        f.select(all)
            .iter()
            .map(|a| format!("{} {}", a.name, a.ip))
            .collect()
    }

    #[test]
    fn only_home_network_addresses_are_announced() {
        assert_eq!(
            chosen(&InterfaceFilter::default(), &busy_host()),
            vec![
                "wlan0 10.42.0.27",
                "wlan0 2001:db8:1::27",
                // link-local stays where the interface has nothing else
                "eth1 fe80::3",
            ]
        );
    }

    #[test]
    fn names_decide_without_sysfs_and_the_config_overrides() {
        let mut host = busy_host();
        for a in &mut host {
            a.kind = IfaceKind::Unknown;
        }
        // without sysfs the own bridge passes by name; ignore takes it out
        assert!(
            chosen(&InterfaceFilter::default(), &host).contains(&"lab0 10.246.0.1".to_string())
        );
        let ignore = InterfaceFilter {
            only: vec![],
            ignore: vec!["lab*".into()],
        };
        assert!(!chosen(&ignore, &host).iter().any(|a| a.starts_with("lab0")));
        // `only` names the interfaces, even one that looks virtual
        let only = InterfaceFilter {
            only: vec!["wlan0".into(), "docker0".into()],
            ignore: vec![],
        };
        assert_eq!(
            chosen(&only, &host),
            vec![
                "wlan0 10.42.0.27",
                "wlan0 2001:db8:1::27",
                "docker0 172.17.0.1"
            ]
        );
        let lan_bridge = [addr("br0", "192.0.2.5", IfaceKind::LanBridge)];
        assert_eq!(
            chosen(&InterfaceFilter::default(), &lan_bridge),
            vec!["br0 192.0.2.5"]
        );
    }

    #[test]
    fn addresses_rank_by_the_phones_own_networks() {
        let nets = [
            LocalNet {
                ip: "10.42.0.50".parse().unwrap(),
                prefix: 24,
            },
            LocalNet {
                ip: "2001:db8:1::50".parse().unwrap(),
                prefix: 64,
            },
        ];
        let rank = |s: &str| rank_addr(s.parse().unwrap(), &nets);
        assert_eq!(rank("10.42.0.27"), 0);
        assert_eq!(rank("2001:db8:1::27"), 0);
        assert_eq!(rank("203.0.113.7"), 1);
        assert_eq!(rank("172.17.0.1"), 2);
        assert_eq!(rank("10.43.0.1"), 2);
        assert_eq!(rank("fd00::1"), 2);
        assert_eq!(rank("127.0.0.1"), 3);
        assert_eq!(rank("fe80::1"), 3);
        assert_eq!(nets[0].key(), "10.42.0.0/24");
        assert_eq!(nets[1].key(), "2001:db8:1::/64");
        assert!(!nets[0].contains("10.42.1.1".parse().unwrap()));
        assert!(!nets[0].contains("::1".parse().unwrap()));
    }

    #[test]
    fn record_without_device_id_is_ignored() {
        let info = ServiceInfo::new(
            &service_type(),
            "x",
            "x.local.",
            "192.0.2.2",
            1,
            None::<std::collections::HashMap<String, String>>,
        )
        .unwrap();
        assert!(Found::from_resolved(&info.as_resolved_service()).is_none());
    }
}
