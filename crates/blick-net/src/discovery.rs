//! Pure-Rust mDNS / Bonjour LAN discovery for nearby Macs advertising `_rfb._tcp.local.`.

use std::collections::BTreeMap;
use std::net::IpAddr;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::sync::mpsc;
use tracing::{debug, warn};

const RFB_SERVICE_TYPE: &str = "_rfb._tcp.local.";

/// A Mac discovered on the local network via mDNS / Bonjour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredMac {
    pub fullname: String,
    pub name: String,
    pub hostname: String,
    pub addresses: Vec<IpAddr>,
    pub port: u16,
}

impl DiscoveredMac {
    /// Best address to dial: prefers a clean IPv4 address, falling back to `.local` hostname or IPv6.
    pub fn preferred_address(&self) -> String {
        if let Some(v4) = self.addresses.iter().find(|ip| ip.is_ipv4()) {
            return v4.to_string();
        }
        let trimmed = self.hostname.trim_end_matches('.');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        self.addresses
            .first()
            .map(ToString::to_string)
            .unwrap_or_default()
    }
}

/// Live handle keeping the background mDNS browser alive.
pub struct LanDiscovery {
    daemon: Option<ServiceDaemon>,
}

impl LanDiscovery {
    /// Start browsing `_rfb._tcp.local.` on the local network and stream full sorted snapshots.
    pub fn start() -> Result<(Self, mpsc::UnboundedReceiver<Vec<DiscoveredMac>>), String> {
        let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS init failed: {e}"))?;
        let receiver = daemon
            .browse(RFB_SERVICE_TYPE)
            .map_err(|e| format!("mDNS browse failed: {e}"))?;

        let (tx, rx) = mpsc::unbounded_channel();

        std::thread::Builder::new()
            .name("blick-mdns".to_string())
            .spawn(move || {
                let mut known: BTreeMap<String, DiscoveredMac> = BTreeMap::new();
                while let Ok(event) = receiver.recv() {
                    let changed = match event {
                        ServiceEvent::ServiceResolved(info) => {
                            let fullname = info.get_fullname().to_string();
                            let friendly = fullname
                                .strip_suffix(&format!(".{RFB_SERVICE_TYPE}"))
                                .unwrap_or(&fullname)
                                .to_string();
                            let hostname = info.get_hostname().trim_end_matches('.').to_string();
                            let mut addresses: Vec<IpAddr> =
                                info.get_addresses().iter().copied().collect();
                            addresses.sort_by_key(|ip| if ip.is_ipv4() { 0 } else { 1 });

                            let mac = DiscoveredMac {
                                fullname: fullname.clone(),
                                name: friendly,
                                hostname,
                                addresses,
                                port: info.get_port(),
                            };
                            debug!(name = %mac.name, host = %mac.hostname, port = mac.port, "Discovered LAN Mac");
                            known.insert(fullname, mac);
                            true
                        }
                        ServiceEvent::ServiceRemoved(_ty, fullname) => {
                            known.remove(&fullname).is_some()
                        }
                        ServiceEvent::SearchStopped(_) => break,
                        _ => false,
                    };

                    if changed {
                        let mut snapshot: Vec<DiscoveredMac> = known.values().cloned().collect();
                        snapshot.sort_by_key(|a| a.name.to_lowercase());
                        if tx.send(snapshot).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("mDNS thread spawn failed: {e}"))?;

        Ok((Self { daemon: Some(daemon) }, rx))
    }
}

impl Drop for LanDiscovery {
    fn drop(&mut self) {
        if let Some(daemon) = self.daemon.take()
            && let Err(err) = daemon.shutdown()
        {
            warn!(%err, "mDNS daemon shutdown warning");
        }
    }
}
