use default_net::interface::InterfaceType;
use hbb_common::{
    log,
    tokio::{self, time::sleep},
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const TRIGGER_COOLDOWN: Duration = Duration::from_secs(3);
const SLEEP_GAP_THRESHOLD: Duration = Duration::from_secs(15);
const EASYTIER_INSTANCE_PREFIX: &str = "rustdesknext-";

static NETWORK_GENERATION: AtomicU64 = AtomicU64::new(0);
static MONITOR_STARTED: AtomicBool = AtomicBool::new(false);
static SERVER_RECONNECT_ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct InterfaceSignature {
    name: String,
    ips: Vec<IpAddr>,
    gateway: Option<IpAddr>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct NetworkSnapshot {
    entries: Vec<InterfaceSignature>,
}

impl NetworkSnapshot {
    fn has_usable_network(&self) -> bool {
        !self.entries.is_empty()
    }
}

fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_link_local()
        && ip.octets()[..2] != [10, 231]
}

fn is_usable_ipv6(ip: Ipv6Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && (ip.segments()[0] & 0xffc0) != 0xfe80
}

fn is_ignored_interface_name(name: &str, friendly_name: Option<&str>) -> bool {
    name.to_ascii_lowercase().starts_with(EASYTIER_INSTANCE_PREFIX)
        || friendly_name
            .is_some_and(|f| f.to_ascii_lowercase().starts_with(EASYTIER_INSTANCE_PREFIX))
}

fn capture_network_snapshot() -> NetworkSnapshot {
    let mut entries = Vec::new();
    for iface in default_net::get_interfaces() {
        if !iface.is_up()
            || iface.is_loopback()
            || iface.if_type == InterfaceType::Loopback
            || is_ignored_interface_name(&iface.name, iface.friendly_name.as_deref())
        {
            continue;
        }
        let mut ips: Vec<IpAddr> = iface
            .ipv4
            .into_iter()
            .filter_map(|net| is_usable_ipv4(net.addr).then_some(IpAddr::V4(net.addr)))
            .chain(
                iface
                    .ipv6
                    .into_iter()
                    .filter_map(|net| is_usable_ipv6(net.addr).then_some(IpAddr::V6(net.addr))),
            )
            .collect();
        if ips.is_empty() {
            continue;
        }
        ips.sort();
        ips.dedup();
        let gateway = iface.gateway.map(|g| g.ip_addr).filter(|ip| match ip {
            IpAddr::V4(v4) => !v4.is_unspecified(),
            IpAddr::V6(v6) => !v6.is_unspecified(),
        });
        entries.push(InterfaceSignature {
            name: iface.name,
            ips,
            gateway,
        });
    }
    entries.sort();
    NetworkSnapshot { entries }
}

#[derive(Debug, Default)]
struct NetworkChangeDetector {
    committed: Option<NetworkSnapshot>,
    pending: Option<NetworkSnapshot>,
    last_trigger: Option<Instant>,
    last_poll: Option<Instant>,
}

impl NetworkChangeDetector {
    fn observe(&mut self, snapshot: NetworkSnapshot, now: Instant) -> bool {
        let woke_from_sleep = self
            .last_poll
            .is_some_and(|prev| now.saturating_duration_since(prev) >= SLEEP_GAP_THRESHOLD);
        self.last_poll = Some(now);

        if self.committed.is_none() {
            self.committed = Some(snapshot);
            return false;
        }

        let cooldown_ready = self
            .last_trigger
            .map_or(true, |prev| now.saturating_duration_since(prev) >= TRIGGER_COOLDOWN);

        if woke_from_sleep && snapshot.has_usable_network() {
            self.committed = Some(snapshot);
            self.pending = None;
            if cooldown_ready {
                self.last_trigger = Some(now);
                return true;
            }
            return false;
        }

        if !snapshot.has_usable_network() {
            // Commit the offline state immediately so recovery triggers even if the
            // same interface returns with the same IP address.
            self.committed = Some(snapshot);
            self.pending = None;
            return false;
        }

        if self.committed.as_ref() == Some(&snapshot) {
            self.pending = None;
            return false;
        }

        if self.pending.as_ref() != Some(&snapshot) {
            self.pending = Some(snapshot);
            return false;
        }

        if !cooldown_ready {
            return false;
        }

        self.committed = Some(snapshot);
        self.pending = None;
        self.last_trigger = Some(now);
        true
    }
}

pub(crate) fn generation() -> u64 {
    NETWORK_GENERATION.load(Ordering::Acquire)
}

pub(crate) fn start_server_monitor() {
    SERVER_RECONNECT_ENABLED.store(true, Ordering::Release);
    ensure_started();
}

pub(crate) fn ensure_started() {
    if MONITOR_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    tokio::spawn(async {
        let mut detector = NetworkChangeDetector::default();
        if let Ok(initial) = tokio::task::spawn_blocking(capture_network_snapshot).await {
            detector.observe(initial, Instant::now());
        }
        loop {
            sleep(POLL_INTERVAL).await;
            let Ok(snapshot) = tokio::task::spawn_blocking(capture_network_snapshot).await else {
                continue;
            };
            if detector.observe(snapshot, Instant::now()) {
                let gen = NETWORK_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
                log::info!("Network change or recovery detected (gen={gen}), triggering reconnect");
                crate::easytier_fallback::on_network_changed();
                if SERVER_RECONNECT_ENABLED.load(Ordering::Acquire) {
                    crate::RendezvousMediator::restart();
                    crate::test_nat_type();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(name: &str, ip: Ipv4Addr, gw: Option<Ipv4Addr>) -> NetworkSnapshot {
        NetworkSnapshot {
            entries: vec![InterfaceSignature {
                name: name.to_owned(),
                ips: vec![IpAddr::V4(ip)],
                gateway: gw.map(IpAddr::V4),
            }],
        }
    }

    #[test]
    fn triggers_after_stable_network_switch() {
        let mut detector = NetworkChangeDetector::default();
        let t0 = Instant::now();
        let wifi_a = snap("en0", Ipv4Addr::new(192, 168, 1, 10), Some(Ipv4Addr::new(192, 168, 1, 1)));
        let wifi_b = snap("en0", Ipv4Addr::new(10, 0, 0, 25), Some(Ipv4Addr::new(10, 0, 0, 1)));

        assert!(!detector.observe(wifi_a.clone(), t0));
        assert!(!detector.observe(wifi_a, t0 + Duration::from_secs(2)));
        // First observation of new network is debounced.
        assert!(!detector.observe(wifi_b.clone(), t0 + Duration::from_secs(4)));
        // Second consecutive observation confirms stability and triggers reconnect.
        assert!(detector.observe(wifi_b.clone(), t0 + Duration::from_secs(6)));
        // Staying on the same network does not re-trigger.
        assert!(!detector.observe(wifi_b, t0 + Duration::from_secs(8)));
    }

    #[test]
    fn triggers_when_same_ip_recovers_after_outage() {
        let mut detector = NetworkChangeDetector::default();
        let t0 = Instant::now();
        let lan = snap("eth0", Ipv4Addr::new(192, 168, 50, 8), Some(Ipv4Addr::new(192, 168, 50, 1)));
        let offline = NetworkSnapshot::default();

        assert!(!detector.observe(lan.clone(), t0));
        assert!(!detector.observe(offline, t0 + Duration::from_secs(2)));
        assert!(!detector.observe(lan.clone(), t0 + Duration::from_secs(6)));
        assert!(detector.observe(lan, t0 + Duration::from_secs(8)));
    }

    #[test]
    fn triggers_after_sleep_gap_even_with_same_ip() {
        let mut detector = NetworkChangeDetector::default();
        let t0 = Instant::now();
        let wifi = snap("en0", Ipv4Addr::new(192, 168, 1, 10), Some(Ipv4Addr::new(192, 168, 1, 1)));

        assert!(!detector.observe(wifi.clone(), t0));
        assert!(detector.observe(wifi, t0 + Duration::from_secs(20)));
    }

    #[test]
    fn ignores_easytier_overlay_and_link_local_addresses() {
        assert!(!is_usable_ipv4(Ipv4Addr::new(10, 231, 2, 182)));
        assert!(!is_usable_ipv4(Ipv4Addr::new(127, 231, 2, 182)));
        assert!(!is_usable_ipv4(Ipv4Addr::new(169, 254, 1, 2)));
        assert!(is_usable_ipv4(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(!is_usable_ipv6("fe80::1".parse().unwrap()));
        assert!(is_usable_ipv6("2001:db8::1".parse().unwrap()));
        assert!(is_ignored_interface_name("rustdesknext-abc", None));
        assert!(is_ignored_interface_name("Ethernet 3", Some("rustdesknext-abc")));
        assert!(!is_ignored_interface_name("en0", Some("Wi-Fi")));
    }
}
