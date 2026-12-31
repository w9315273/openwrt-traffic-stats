use crate::names::{valid_mac, Rule};
use anyhow::{ensure, Result};
use indexmap::IndexMap;
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{self, BufRead, BufReader, Read},
    net::IpAddr,
    path::Path,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub mac: String,
    pub hostname: String,
    pub label: String,
    pub local: bool,
}

#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq, Debug)]
enum Source {
    Lease,
    Neighbor,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    // 同级来源发生冲突时保留此地址, 但不把流量分配给任一候选设备.
    pub device_id: Option<String>,
    source: Source,
}

#[derive(Debug, Default, Clone)]
pub struct Inventory {
    pub devices: IndexMap<String, Device>,
    pub bindings: IndexMap<(String, IpAddr), Binding>,
    // LAN 前缀和所有接口的本机地址用于识别重定向之前的通信对象.
    pub networks: BTreeSet<(IpAddr, u8)>,
}

pub fn normalize_mac(mac: &str) -> Option<(String, String)> {
    if !valid_mac(mac) || u8::from_str_radix(&mac[..2], 16).ok()? & 1 != 0 {
        return None;
    }
    let mac = mac.to_ascii_lowercase();
    let id = mac.replace(':', "");
    (id != "000000000000").then_some((mac, id))
}

fn usable(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(ip) => !matches!(ip.octets()[0], 0 | 127 | 224..=255),
        IpAddr::V6(ip) => {
            !ip.is_unspecified()
                && !ip.is_loopback()
                && !ip.is_multicast()
                && !ip.is_unicast_link_local()
                && ip.to_ipv4_mapped().is_none()
        }
    }
}

fn lines(input: impl Read, mut visit: impl FnMut(&str)) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        let n = (&mut reader).take(4096).read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(());
        }
        if n >= 4095 && !buf.ends_with(b"\n") {
            reader.skip_until(b'\n')?;
        } else if !buf.contains(&0) {
            visit(&String::from_utf8_lossy(&buf));
        }
    }
}

impl Inventory {
    fn add(
        &mut self,
        addr: IpAddr,
        mac: &str,
        hostname: Option<&str>,
        source: Source,
        lan: Option<&str>,
    ) {
        let Some((mac, id)) = normalize_mac(mac) else {
            return;
        };
        if !usable(addr) {
            return;
        }
        let device = self.devices.entry(id.clone()).or_insert_with(|| Device {
            id: id.clone(),
            mac,
            ..Default::default()
        });
        if let Some(name) = hostname.filter(|n| *n != "*" && n.len() < 256) {
            device.hostname = name.to_owned();
        }
        // 多 LAN 下租约没有接口, 只用于补齐主机名.
        let Some(lan) = lan else { return };
        let binding = self
            .bindings
            .entry((lan.to_owned(), addr))
            .or_insert_with(|| Binding {
                device_id: Some(id.clone()),
                source,
            });
        if source > binding.source {
            *binding = Binding {
                source,
                device_id: Some(id),
            };
        } else if source == binding.source && binding.device_id.as_ref() != Some(&id) {
            binding.device_id = None;
        }
    }

    pub fn leases(&mut self, input: impl Read, now: i64, lan: Option<&str>) -> io::Result<()> {
        lines(input, |line| {
            let mut fields = line.split_whitespace();
            let (Some(exp), Some(mac), Some(ip), Some(host)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return;
            };
            if exp.len() > 20 || !exp.bytes().all(|c| c.is_ascii_digit()) {
                return;
            }
            let Ok(expires) = exp.parse::<u64>() else {
                return;
            };
            if expires != 0 && now >= 0 && expires <= now as u64 {
                return;
            }
            if let Ok(v4) = ip.parse() {
                self.add(IpAddr::V4(v4), mac, Some(host), Source::Lease, lan);
            }
        })
    }

    pub(crate) fn neighbor(&mut self, lan: &str, ip: IpAddr, mac: &str, state: u16) {
        if state & 0xde != 0 && state & 0x21 == 0 {
            self.add(ip, mac, None, Source::Neighbor, Some(lan));
        }
    }

    fn neighbors_file(&mut self, input: impl Read, lans: &[String]) -> io::Result<()> {
        const STATES: [&str; 8] = [
            "INCOMPLETE",
            "REACHABLE",
            "STALE",
            "DELAY",
            "PROBE",
            "FAILED",
            "NOARP",
            "PERMANENT",
        ];
        lines(input, |line| {
            let mut fields = line.split_whitespace();
            let Some(addr) = fields.next().and_then(|s| s.parse().ok()) else {
                return;
            };
            let mut mac = "";
            let mut lan = if lans.len() == 1 {
                lans[0].as_str()
            } else {
                ""
            };
            let mut state = 0u16;
            while let Some(word) = fields.next() {
                match word {
                    "dev" => lan = fields.next().unwrap_or_default(),
                    "lladdr" => mac = fields.next().unwrap_or_default(),
                    _ => {
                        if let Some(i) = STATES.iter().position(|&s| s == word) {
                            state |= 1 << i;
                        }
                    }
                }
            }
            if lans.iter().any(|l| l == lan) {
                self.neighbor(lan, addr, mac, state);
            }
        })
    }

    pub fn local(&self) -> Option<&Device> {
        self.devices.values().find(|device| device.local)
    }

    pub(crate) fn add_local(&mut self, lan: &str, mac: &str, host: &str, ips: Vec<IpAddr>) {
        let Some((mut mac, mut id)) = normalize_mac(mac) else {
            return;
        };
        if let Some(device) = self.local() {
            mac = device.mac.clone();
            id = device.id.clone();
        }
        let hostname = if host.is_empty() || host.len() >= 256 {
            "OpenWrt"
        } else {
            host
        };
        self.devices.insert(
            id.clone(),
            Device {
                id,
                mac: mac.clone(),
                hostname: hostname.to_string(),
                local: true,
                ..Default::default()
            },
        );
        for ip in ips {
            self.add(ip, &mac, Some(hostname), Source::Local, Some(lan));
        }
    }

    pub fn discover(
        lans: &[String],
        leases: Option<&Path>,
        neighbors: Option<&Path>,
        local: Option<Device>,
        now: i64,
    ) -> Result<(Self, bool)> {
        let mut inventory = Self::default();
        if let Some(local) = local {
            inventory.devices.insert(local.id.clone(), local);
        }
        let mut available = true;
        match File::open(leases.unwrap_or(Path::new("/tmp/dhcp.leases"))) {
            Ok(file) => inventory.leases(
                file,
                now,
                if lans.len() == 1 {
                    Some(&lans[0])
                } else {
                    None
                },
            )?,
            Err(e) if e.kind() == io::ErrorKind::NotFound && leases.is_none() => available = false,
            Err(e) => return Err(e.into()),
        }
        if let Some(path) = neighbors {
            inventory.neighbors_file(File::open(path)?, lans)?;
        } else {
            for lan in lans {
                if let Err(error) = crate::netlink::load(&mut inventory, lan) {
                    if !matches!(error.raw_os_error(), Some(libc::ENODEV | libc::ENXIO)) {
                        return Err(error.into());
                    }
                }
            }
            inventory.networks = crate::netlink::networks(lans)?;
        }
        Ok((inventory, available))
    }

    pub fn assign(self, rules: &[Rule]) -> Result<Self> {
        if rules.is_empty() {
            return Ok(self);
        }
        let mut selectors = HashMap::new();
        for (i, rule) in rules.iter().enumerate() {
            ensure!(!rule.id.is_empty(), "Missing rule identity");
            selectors
                .entry((rule.mac.as_str(), rule.ip.as_str()))
                .or_insert(i);
        }
        let mut result = Self {
            networks: self.networks,
            ..Self::default()
        };
        let mut by_device = HashMap::<String, Vec<_>>::new();
        for (key, binding) in self.bindings {
            match binding.device_id.clone() {
                Some(id) => by_device.entry(id).or_default().push((key, binding)),
                None => {
                    result.bindings.insert(key, binding);
                }
            }
        }
        for device in self.devices.into_values() {
            let mac = device.mac.as_str();
            let mac_rule = selectors.get(&(mac, "")).copied();
            let mut register = |rule_index: Option<usize>| {
                let rule = rule_index.map(|i| &rules[i]);
                let id = rule.map_or(&device.id, |r| &r.id);
                match result.devices.get_mut(id) {
                    Some(old) if !device.local => {
                        if old.mac != device.mac && !old.local {
                            old.mac.clear();
                        }
                    }
                    _ => {
                        let mut updated = device.clone();
                        updated.id = id.clone();
                        if let Some(r) = rule {
                            updated.label = r.name.clone();
                        }
                        result.devices.insert(id.clone(), updated);
                    }
                }
                id.clone()
            };
            let Some(entries) = by_device.remove(&device.id) else {
                register(mac_rule);
                continue;
            };
            let mut matches: Vec<_> = entries
                .iter()
                .map(|((_, addr), _)| {
                    let ip = addr.to_string();
                    selectors
                        .get(&(mac, ip.as_str()))
                        .copied()
                        .or(mac_rule)
                        .or_else(|| selectors.get(&("", ip.as_str())).copied())
                })
                .collect();
            if device.local {
                // 本机 WAN 计数只有一个归属, 对全部 LAN 采用同一条最高优先级规则.
                let owner = matches
                    .iter()
                    .flatten()
                    .copied()
                    .min_by_key(|&i| (rules[i].mac.is_empty(), rules[i].ip.is_empty(), i));
                matches.fill(owner);
            }
            for ((key, mut binding), rule) in entries.into_iter().zip(matches) {
                binding.device_id = Some(register(rule));
                result.bindings.insert(key, binding);
            }
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::names;
    use serde_json::json;

    #[test]
    fn lease_boundaries_and_conflict_priority() {
        let mut inv = Inventory::default();
        let mac = "02:00:00:00:00:02";
        let other = "02:00:00:00:00:03";
        let lines=format!("0 {mac} 192.0.2.1 {}\n1 {mac} 192.0.2.4 expired\n0 {mac} 192.0.2.2 pc\n0 {other} 192.0.2.2 guest\n","a".repeat(10000));
        inv.leases(lines.as_bytes(), 1, Some("lan")).unwrap();
        let addr = "192.0.2.2".parse().unwrap();
        let key = ("lan".to_owned(), addr);
        assert_eq!(inv.bindings.len(), 1);
        assert!(inv.bindings[&key].device_id.is_none());
        inv.neighbor("lan", addr, mac, 2);
        assert_eq!(
            inv.bindings[&key].device_id.as_deref(),
            Some("020000000002")
        );
        inv.neighbor("lan", addr, other, 4);
        assert!(inv.bindings[&key].device_id.is_none());
        inv.add_local("lan", other, "router", vec![addr]);
        assert_eq!(
            inv.bindings[&key].device_id.as_deref(),
            Some("020000000003")
        );
    }

    #[test]
    fn selectors_keep_combined_mac_ip_priority_and_stable_ids() {
        let mac = "02:00:00:00:00:02";
        let a = "192.0.2.2".parse().unwrap();
        let b = "192.0.2.3".parse().unwrap();
        let rules = names::rules(&[
            json!({"name":"ip","ip":"192.0.2.2","id":"1".repeat(32)}),
            json!({"name":"mac","mac":mac,"id":"2".repeat(32)}),
            json!({"name":"both","mac":mac,"ip":"192.0.2.2","id":"3".repeat(32)}),
            json!({"name":"ignored","mac":mac,"ip":"192.0.2.2","id":"4".repeat(32)}),
        ])
        .0;
        let mut base = Inventory::default();
        base.neighbor("lan", a, mac, 2);
        base.neighbor("lan", b, mac, 2);
        let inv = base.clone().assign(&rules).unwrap();
        assert_eq!(
            inv.bindings[&("lan".to_owned(), a)]
                .device_id
                .as_ref()
                .unwrap(),
            &rules[2].id
        );
        assert_eq!(
            inv.bindings[&("lan".to_owned(), b)]
                .device_id
                .as_ref()
                .unwrap(),
            &rules[1].id
        );
        let mut changed = Inventory::default();
        changed.neighbor("lan", a, "02:00:00:00:00:07", 2);
        assert!(changed
            .assign(&rules)
            .unwrap()
            .devices
            .contains_key(&rules[0].id));
        base.add_local("lan", mac, "router", vec![a, b]);
        let inv = base.assign(&rules).unwrap();
        assert_eq!(inv.devices.len(), 1);
        assert_eq!(inv.local().unwrap().id, rules[2].id);
    }

    #[test]
    fn only_admit_usable_unicast_endpoints() {
        for mac in [
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:00:00:00:00:00",
            "020000000001",
        ] {
            assert!(normalize_mac(mac).is_none());
        }
        for addr in [
            "0.1.2.3",
            "127.0.0.1",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::9",
            "ff02::1",
            "::ffff:192.0.2.1",
        ] {
            assert!(!usable(addr.parse().unwrap()));
        }
    }
}
