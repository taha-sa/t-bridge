//! mDNS: sunucu `_kopru._udp` ilan eder (TXT: id, fp, ad); istemci sürekli dinler.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::types::ServerInfo;

pub const SERVICE: &str = "_kopru._udp.local.";

pub struct Advertiser {
    daemon: ServiceDaemon,
}

impl Advertiser {
    pub fn start(id: &str, name: &str, fp: &str, port: u16) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let host = format!("kopru-{id}.local.");
        let props = [("id", id), ("fp", fp), ("n", name), ("v", "1")];
        let info = ServiceInfo::new(SERVICE, &format!("kopru-{id}"), &host, "", port, &props[..])?
            .enable_addr_auto();
        daemon.register(info)?;
        Ok(Self { daemon })
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

/// Keşfedilen sunucular (id → bilgi). Bulma kapatılınca daemon da kapanır.
pub struct Browser {
    daemon: ServiceDaemon,
    pub found: Arc<Mutex<HashMap<String, ServerInfo>>>,
}

impl Browser {
    /// `on_change` her değişiklikte güncel listeyle çağrılır (daemon iş parçacığından).
    pub fn start(on_change: impl Fn(Vec<ServerInfo>) + Send + 'static) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let rx = daemon.browse(SERVICE)?;
        let found: Arc<Mutex<HashMap<String, ServerInfo>>> = Default::default();
        let f2 = found.clone();
        std::thread::Builder::new().name("kopru-mdns".into()).spawn(move || {
            // fullname → id eşlemesi, kaldırma olayları için.
            let mut names: HashMap<String, String> = HashMap::new();
            while let Ok(ev) = rx.recv() {
                let changed = match ev {
                    ServiceEvent::ServiceResolved(info) => {
                        let (Some(id), Some(fp)) = (info.get_property_val_str("id"), info.get_property_val_str("fp")) else {
                            continue;
                        };
                        let name = info.get_property_val_str("n").unwrap_or("PC").to_string();
                        let mut addrs: Vec<String> =
                            info.get_addresses_v4().iter().map(|ip| format!("{ip}:{}", info.port)).collect();
                        addrs.sort();
                        let s = ServerInfo { id: id.to_string(), name, fingerprint: fp.to_string(), addrs, paired: false };
                        names.insert(info.get_fullname().to_string(), s.id.clone());
                        let mut g = f2.lock().unwrap();
                        let prev = g.insert(s.id.clone(), s.clone());
                        prev.as_ref() != Some(&s)
                    }
                    ServiceEvent::ServiceRemoved(_, full) => match names.remove(&full) {
                        Some(id) => f2.lock().unwrap().remove(&id).is_some(),
                        None => false,
                    },
                    ServiceEvent::SearchStopped(_) => break,
                    _ => false,
                };
                if changed {
                    let list: Vec<ServerInfo> = f2.lock().unwrap().values().cloned().collect();
                    on_change(list);
                }
            }
        })?;
        Ok(Self { daemon, found })
    }

    pub fn snapshot(&self) -> Vec<ServerInfo> {
        self.found.lock().unwrap().values().cloned().collect()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.daemon.stop_browse(SERVICE);
        let _ = self.daemon.shutdown();
    }
}

const VIRTUAL_IFACE_KEYWORDS: &[&str] = &[
    "vethernet",
    "wsl",
    "hyper-v",
    "docker",
    "vmware",
    "virtualbox",
    "vbox",
    "tailscale",
    "zerotier",
    "loopback",
    "bluetooth",
    "teredo",
    "isatap",
];

fn is_virtual_iface(name: &str) -> bool {
    let lower = name.to_lowercase();
    VIRTUAL_IFACE_KEYWORDS.iter().any(|k| lower.contains(k))
}

/// Özel IPv4 alt ağ önceliği: 192.168.* (0) > 10.* (1) > 172.16-31.* (2) > diğer (3).
fn subnet_rank(ip: std::net::Ipv4Addr) -> u8 {
    let [a, b, _, _] = ip.octets();
    if a == 192 && b == 168 {
        0
    } else if a == 10 {
        1
    } else if a == 172 && (16..=31).contains(&b) {
        2
    } else {
        3
    }
}

/// Arayüz adı + IPv4 çiftlerini süzüp sıralar: loopback ve link-local dışlanır;
/// sanal bağdaştırıcılar (WSL/Hyper-V/Docker/VPN vb.) sona atılır, gerçek özel ağlar
/// `192.168.*` > `10.*` > `172.16-31.*` sırasıyla öne alınır.
pub(crate) fn sort_local_ipv4s(entries: Vec<(String, std::net::Ipv4Addr)>) -> Vec<String> {
    let mut filtered: Vec<(bool, u8, [u8; 4], std::net::Ipv4Addr)> = entries
        .into_iter()
        .filter(|(_, ip)| !ip.is_loopback() && !ip.is_link_local())
        .map(|(name, ip)| (is_virtual_iface(&name), subnet_rank(ip), ip.octets(), ip))
        .collect();
    filtered.sort_by_key(|(is_virt, rank, octets, _)| (*is_virt, *rank, *octets));
    let mut out = Vec::with_capacity(filtered.len());
    for (_, _, _, ip) in filtered {
        let s = ip.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Bu makinenin yerel IPv4 adresleri (QR için). Loopback ve link-local hariç;
/// gerçek Wi-Fi/LAN özel ağ (192.168 > 10 > 172.16-31) adresleri öne, sanal bağdaştırıcılar sona alınır.
pub fn local_ipv4s() -> Vec<String> {
    let entries = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(ip) => Some((i.name, ip)),
            _ => None,
        })
        .collect();
    sort_local_ipv4s(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn wifi_lan_outranks_virtual_adapters() {
        let entries = vec![
            ("vEthernet (WSL)".into(), Ipv4Addr::new(172, 24, 160, 1)),
            ("vEthernet (Default Switch)".into(), Ipv4Addr::new(172, 19, 80, 1)),
            ("Docker0".into(), Ipv4Addr::new(172, 17, 0, 1)),
            ("Tailscale".into(), Ipv4Addr::new(100, 64, 0, 5)),
            ("Loopback Pseudo-Interface 1".into(), Ipv4Addr::new(127, 0, 0, 1)),
            ("Wi-Fi".into(), Ipv4Addr::new(169, 254, 1, 2)),
            ("Ethernet".into(), Ipv4Addr::new(10, 0, 0, 12)),
            ("Wi-Fi".into(), Ipv4Addr::new(192, 168, 1, 42)),
            ("VMware Network Adapter VMnet8".into(), Ipv4Addr::new(192, 168, 189, 1)),
            ("Wi-Fi".into(), Ipv4Addr::new(192, 168, 1, 42)),
        ];
        let sorted = sort_local_ipv4s(entries);
        assert_eq!(
            sorted,
            vec![
                "192.168.1.42",
                "10.0.0.12",
                "192.168.189.1",
                "172.17.0.1",
                "172.19.80.1",
                "172.24.160.1",
                "100.64.0.5",
            ]
        );
    }
}
