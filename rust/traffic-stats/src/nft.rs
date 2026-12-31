use crate::{
    common::{parse_json, read_json, run, MAX_JSON},
    discovery::Inventory,
    names::valid_id,
    proxy::{self, Endpoints},
    runtime::valid_uuid,
};
use anyhow::{bail, ensure, Context, Result};
use indexmap::{IndexMap, IndexSet};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
};
use traffic_accounting::{Counter, Current};

const TABLE: &str = "traffic_stats";
const OWNER: &str = "traffic-stats:v1:";
const BASE: [&str; 4] = ["total_up", "total_down", "unknown_up", "unknown_down"];
pub const LAN: [&str; 2] = ["lan_up", "lan_down"];
const CHAINS: [&str; 3] = ["forward", "upload", "download"];
const LOCAL: [&str; 2] = ["input", "output"];
const CLASSIFY: [&str; 2] = ["lan_upload", "lan_download"];
const MAPS: [&str; 4] = ["up4", "up6", "down4", "down6"];
const INVALID: &str = "Incompatible nftables statistics table";
const FOREIGN:&str="Existing inet traffic_stats table is not managed by this version. Inspect and migrate it explicitly.";

pub struct State {
    pub current: Current,
    pub flowtables: bool,
    pub signature: [u8; 32],
    local_chains: bool,
    interface_maps: bool,
}

pub fn valid_interface(v: &str) -> bool {
    (1..=15).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

pub fn validate_interfaces(lans: &[String], wans: &[String]) -> Result<()> {
    ensure!(
        !lans.is_empty()
            && !wans.is_empty()
            && lans.iter().chain(wans).all(|s| valid_interface(s))
            && !lans.iter().any(|s| wans.contains(s)),
        "Configure non-overlapping LAN and WAN network device lists"
    );
    Ok(())
}

pub fn device_counter(name: &str) -> Option<(&str, &str)> {
    let (id, dir) = name.strip_prefix("d_")?.split_once('_')?;
    (valid_id(id) && matches!(dir, "up" | "down")).then_some((id, dir))
}

pub fn valid_counter(name: &str) -> bool {
    nft_counter(name) || crate::wan::TOTALS.contains(&name)
}

fn nft_counter(name: &str) -> bool {
    BASE.contains(&name) || LAN.contains(&name) || device_counter(name).is_some()
}

fn valid_chain(name: &str) -> bool {
    CHAINS.contains(&name) || LOCAL.contains(&name) || CLASSIFY.contains(&name)
}

pub fn read(fixture: Option<&Path>, table_only: bool) -> Result<State> {
    let document = if let Some(path) = fixture {
        read_json(path)?
    } else {
        let raw = if table_only {
            run(&["nft", "-j", "-a", "list", "table", "inet", TABLE])?
        } else {
            run(&["nft", "-j", "-a", "-t", "list", "ruleset"])?
        };
        parse_json(&raw, MAX_JSON)?
    };
    parse(document)
}

fn is_table(kind: &str, item: &Value) -> bool {
    kind == "table" && item["family"] == "inet" && item["name"] == TABLE
}

pub fn parse(mut document: Value) -> Result<State> {
    let entries = document
        .get_mut("nftables")
        .and_then(Value::as_array_mut)
        .context("Expected an nftables JSON ruleset")?;
    let mut current = Current {
        exists: false,
        owned: false,
        generation: String::new(),
        counters: IndexMap::new(),
    };
    let mut flowtables = false;
    for entry in entries.iter() {
        ensure!(entry.is_object(), INVALID);
        flowtables |= !entry["flowtable"].is_null();
        let table = &entry["table"];
        if !is_table("table", table) {
            continue;
        }
        ensure!(!current.exists, INVALID);
        current.exists = true;
        if let Some(id) = table["comment"]
            .as_str()
            .and_then(|s| s.strip_prefix(OWNER))
            .filter(|s| valid_uuid(s))
        {
            current.owned = true;
            current.generation = id.to_owned();
        }
    }
    if !current.owned {
        return Ok(State {
            current,
            flowtables,
            signature: [0; 32],
            local_chains: false,
            interface_maps: true,
        });
    }

    let mut chains = BTreeSet::new();
    let mut maps = BTreeSet::new();
    let mut schema = None;
    let mut objects = Vec::new();
    let mut rules = BTreeMap::<String, Vec<Vec<u8>>>::new();
    for entry in entries {
        for (kind, item) in entry.as_object_mut().context(INVALID)? {
            let table = is_table(kind, item);
            if !table && (item["family"] != "inet" || item["table"] != TABLE) {
                continue;
            }
            let name = item["name"].as_str().unwrap_or_default();
            match kind.as_str() {
                "table" if table => (),
                "counter" => {
                    ensure!(
                        nft_counter(name) && !current.counters.contains_key(name),
                        INVALID
                    );
                    let counter = Counter {
                        name: None,
                        handle: item
                            .get("handle")
                            .map_or(Some(0), Value::as_u64)
                            .context(INVALID)?,
                        bytes: item["bytes"].as_u64().context(INVALID)?,
                        packets: item["packets"].as_u64().context(INVALID)?,
                    };
                    current.counters.insert(name.to_owned(), counter);
                    let def = item.as_object_mut().context(INVALID)?;
                    def.remove("bytes");
                    def.remove("packets");
                }
                "chain" => {
                    ensure!(
                        valid_chain(name) && chains.insert(name.to_string()),
                        INVALID
                    );
                    if name == "forward" || LOCAL.contains(&name) {
                        ensure!(
                            item["type"] == "filter"
                                && item["hook"] == name
                                && item["policy"] == "accept"
                                && item["prio"] == 10,
                            INVALID
                        );
                    } else {
                        ensure!(
                            ["hook", "type", "policy"]
                                .iter()
                                .all(|&k| item[k].is_null()),
                            INVALID
                        );
                    }
                }
                "map" => {
                    ensure!(
                        MAPS.contains(&name) && maps.insert(name.to_string()),
                        INVALID
                    );
                    let ty = if name.ends_with('6') {
                        "ipv6_addr"
                    } else {
                        "ipv4_addr"
                    };
                    let interface = item["type"] == json!(["ifname", ty]);
                    ensure!(
                        item["map"] == "counter"
                            && (interface || item["type"] == ty)
                            && item["flags"].is_null()
                            && item["timeout"].is_null()
                            && schema.is_none_or(|s| s == interface),
                        INVALID
                    );
                    schema = Some(interface);
                    if item.get("elem").is_none() {
                        item["elem"] = json!([]);
                    }
                    let entries = item["elem"].as_array_mut().context(INVALID)?;
                    for entry in entries.iter_mut() {
                        entry.sort_all_objects();
                    }
                    entries.sort_by_cached_key(|v| v.to_string());
                }
                "rule" => {
                    let chain = item["chain"].as_str().context(INVALID)?;
                    ensure!(valid_chain(chain), INVALID);
                }
                _ => bail!(INVALID),
            }
            // 内核返回的对象和映射项顺序不稳定. 链内规则的执行顺序必须纳入签名.
            item.sort_all_objects();
            if kind == "rule" {
                rules
                    .entry(item["chain"].as_str().context(INVALID)?.to_owned())
                    .or_default()
                    .push(serde_json::to_vec(item)?);
            } else {
                objects.push((kind.clone(), serde_json::to_vec(item)?));
            }
        }
    }
    let has_lan = chains.contains(CLASSIFY[0]);
    ensure!(
        CHAINS.iter().all(|&n| chains.contains(n))
            && LOCAL
                .iter()
                .all(|&n| chains.contains(n) == chains.contains(LOCAL[0]))
            && (!has_lan || chains.contains(LOCAL[0]))
            && CLASSIFY.iter().all(|&n| chains.contains(n) == has_lan)
            && LAN
                .iter()
                .all(|&n| current.counters.contains_key(n) == has_lan)
            && maps.len() == 4
            && BASE.iter().all(|&n| current.counters.contains_key(n)),
        INVALID
    );
    for name in current.counters.keys() {
        if let Some((id, dir)) = device_counter(name) {
            let other = if dir == "up" { "down" } else { "up" };
            ensure!(
                current.counters.contains_key(&format!("d_{id}_{other}")),
                INVALID
            );
        }
    }
    objects.sort();
    let mut hash = Sha256::new();
    for (name, data) in objects {
        hash.update(name.as_bytes());
        hash.update(data);
    }
    for (name, chain) in rules {
        hash.update(name.as_bytes());
        for data in chain {
            hash.update(data);
        }
    }
    Ok(State {
        current,
        flowtables,
        signature: hash.finalize().into(),
        local_chains: chains.contains(LOCAL[0]),
        interface_maps: schema.context(INVALID)?,
    })
}

fn interfaces(names: &[String]) -> String {
    let list = names
        .iter()
        .map(|v| format!("\"{v}\""))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() == 1 {
        list
    } else {
        format!("{{ {list} }}")
    }
}

// 本机所有地址都要排除, 包括 WAN 地址上的服务. 同时容纳使用公网前缀的内网.
// 区间集合不允许交叠, 先按网络起点和前缀长度排序, 去掉已被大网段覆盖的地址.
fn exclusions(inventory: &Inventory, v4: bool) -> String {
    let reserved = if v4 {
        "0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.168.0.0/16 224.0.0.0/3"
    } else {
        "::/128 ::1/128 fc00::/7 fe80::/10 ff00::/8"
    };
    let bits = if v4 { 32 } else { 128 };
    let fixed = reserved.split_whitespace().map(|net| {
        let (addr, prefix) = net.split_once('/').unwrap();
        (
            addr.parse::<IpAddr>().unwrap(),
            prefix.parse::<u8>().unwrap(),
        )
    });
    let mut ranges = BTreeSet::new();
    for (ip, prefix) in fixed.chain(inventory.networks.iter().copied()) {
        if ip.is_ipv4() != v4 || prefix == 0 || prefix > bits {
            continue;
        }
        let number = match ip {
            IpAddr::V4(ip) => u128::from(u32::from(ip)),
            IpAddr::V6(ip) => u128::from(ip),
        };
        let host = (1u128 << (bits - prefix)) - 1;
        ranges.insert((number & !host, prefix, number | host));
    }
    let mut list = Vec::new();
    let mut end = None;
    for (start, prefix, last) in ranges {
        if end.is_some_and(|n| start <= n) {
            continue;
        }
        end = Some(last);
        let ip = if v4 {
            IpAddr::V4(Ipv4Addr::from(start as u32))
        } else {
            IpAddr::V6(Ipv6Addr::from(start))
        };
        list.push(if prefix == bits {
            ip.to_string()
        } else {
            format!("{ip}/{prefix}")
        });
    }
    format!("{{ {} }}", list.join(", "))
}

impl State {
    pub fn check_owner(&self) -> Result<()> {
        ensure!(!self.current.exists || self.current.owned, FOREIGN);
        Ok(())
    }

    pub fn plan(
        &self,
        inventory: &Inventory,
        lans: &[String],
        wans: &[String],
        generation: &str,
        proxy: &Endpoints,
    ) -> Result<String> {
        self.check_owner()?;
        validate_interfaces(lans, wans)?;
        let current = &self.current;
        ensure!(
            current.exists || valid_uuid(generation),
            "Invalid counter generation"
        );
        let lan = interfaces(lans);
        let wan = interfaces(wans);
        let local = inventory.local();
        ensure!(
            inventory.devices.values().filter(|d| d.local).count() <= 1,
            "Multiple local devices"
        );
        let mut lines = Vec::new();
        if !current.exists {
            lines.push(format!(
                "create table inet {TABLE} {{ comment \"{OWNER}{generation}\"; }}"
            ));
            lines.push(format!("add chain inet {TABLE} forward {{ type filter hook forward priority 10; policy accept; }}"));
            lines.push(format!("add chain inet {TABLE} upload"));
            lines.push(format!("add chain inet {TABLE} download"));
        } else {
            for name in CHAINS {
                lines.push(format!("flush chain inet {TABLE} {name}"));
            }
        }
        if self.local_chains {
            for name in LOCAL {
                lines.push(format!("flush chain inet {TABLE} {name}"));
            }
        } else {
            for name in LOCAL {
                lines.push(format!("add chain inet {TABLE} {name} {{ type filter hook {name} priority 10; policy accept; }}"));
            }
        }
        for name in CLASSIFY {
            let op = if current.counters.contains_key(LAN[0]) {
                "flush"
            } else {
                "add"
            };
            lines.push(format!("{op} chain inet {TABLE} {name}"));
        }
        // 旧映射在同一笔事务里切换到按接口索引, 不重建已有具名计数器.
        if current.exists && !self.interface_maps {
            for name in MAPS {
                lines.push(format!("delete map inet {TABLE} {name}"));
            }
        }
        for name in MAPS {
            if !current.exists || !self.interface_maps {
                let ty = if name.ends_with('6') {
                    "ipv6_addr"
                } else {
                    "ipv4_addr"
                };
                lines.push(format!(
                    "add map inet {TABLE} {name} {{ type ifname . {ty} : counter; }}"
                ));
            } else {
                lines.push(format!("flush map inet {TABLE} {name}"));
            }
        }
        let mut add_counter = |name: &str| {
            if !current.counters.contains_key(name) {
                lines.push(format!("add counter inet {TABLE} {name}"));
            }
        };
        for name in BASE.into_iter().chain(LAN) {
            add_counter(name);
        }
        for (id, device) in &inventory.devices {
            ensure!(valid_id(id) && *id == device.id, "Invalid device identity");
            add_counter(&format!("d_{id}_up"));
            add_counter(&format!("d_{id}_down"));
        }
        for ((interface, address), binding) in &inventory.bindings {
            ensure!(lans.contains(interface), "Invalid address binding");
            let Some(id) = &binding.device_id else {
                continue;
            };
            ensure!(inventory.devices.contains_key(id), "Unknown device");
            let ver = if address.is_ipv4() { 4 } else { 6 };
            for dir in ["up", "down"] {
                lines.push(format!("add element inet {TABLE} {dir}{ver} {{ \"{interface}\" . {address} : \"d_{id}_{dir}\" }}"));
            }
        }
        ensure!(
            proxy.ips.iter().copied().all(proxy::valid_address),
            "Invalid proxy IP"
        );
        for (v4, family) in [(true, "ip"), (false, "ip6")] {
            let ips = proxy
                .ips
                .iter()
                .filter(|v| v.is_ipv4() == v4)
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            if ips.is_empty() {
                continue;
            }
            let targets = format!("{{ {} }}", ips.join(", "));
            let prefix = format!("add rule inet {TABLE} forward");
            // 只认客户端发起的代理连接. 容器主动访问其他 LAN 时不能给目标设备再记一笔.
            lines.extend([
                format!("{prefix} {family} saddr {targets} {family} daddr {targets} return"),
                format!("{prefix} iifname {lan} oifname != {wan} {family} daddr {targets} ct direction original goto upload"),
                format!("{prefix} oifname {lan} iifname != {wan} {family} saddr {targets} ct direction reply goto download"),
                format!("{prefix} {family} saddr {targets} return"),
                format!("{prefix} {family} daddr {targets} return"),
            ]);
        }
        for listener in &proxy.listeners {
            let (addr, protocol, port) =
                (listener.address, listener.protocol.as_str(), listener.port);
            ensure!(
                matches!(protocol, "tcp" | "udp") && port != 0,
                "Invalid proxy listener"
            );
            let (family, proto) = if addr.is_ipv4() {
                ("ip", "ipv4")
            } else {
                ("ip6", "ipv6")
            };
            for (chain, dir, iface, field, pfield, direction) in [
                ("input", "up", "iifname", "daddr", "dport", "original"),
                ("output", "down", "oifname", "saddr", "sport", "reply"),
            ] {
                let host = if addr.is_unspecified() {
                    format!("meta nfproto {proto}")
                } else {
                    format!("{family} {field} {addr}")
                };
                lines.push(format!("add rule inet {TABLE} {chain} {iface} {lan} {host} {protocol} {pfield} {port} ct direction {direction} goto {dir}load"));
            }
        }
        if let Some(device) = local {
            let id = &device.id;
            lines.push(format!("add rule inet {TABLE} input iifname {wan} counter name total_down counter name d_{id}_down"));
            lines.push(format!("add rule inet {TABLE} output oifname {wan} counter name total_up counter name d_{id}_up"));
        }
        // 在常规防火墙过滤后只观察 LAN 侧. 显式代理端点优先, 容器外侧和跨 LAN 转发不重复入账.
        lines.extend([
            format!("add rule inet {TABLE} forward iifname {lan} oifname {lan} return"),
            format!("add rule inet {TABLE} forward iifname {lan} goto lan_upload"),
            format!("add rule inet {TABLE} forward oifname {lan} goto lan_download"),
            format!("add rule inet {TABLE} input iifname {lan} goto lan_upload"),
            format!("add rule inet {TABLE} output oifname {lan} goto lan_download"),
        ]);
        // REDIRECT 后报文目的地已是本机. 用原始连接的远端判断内外网, 反向发起的端口转发同样适用.
        for (v4, family) in [(true, "ip"), (false, "ip6")] {
            let internal = exclusions(inventory, v4);
            for (chain, direction, field) in [
                ("upload", "original", "daddr"),
                ("upload", "reply", "saddr"),
                ("download", "reply", "daddr"),
                ("download", "original", "saddr"),
            ] {
                lines.push(format!("add rule inet {TABLE} lan_{chain} ct direction {direction} ct original {family} {field} != {internal} goto {chain}"));
            }
        }
        // total_* 延续旧表的全量对账关系, 只作内核一致性检查. lan_* 不含本机 WAN 收发.
        lines.extend([
            format!("add rule inet {TABLE} upload counter name total_up counter name lan_up"),
            format!("add rule inet {TABLE} upload counter name iifname . ip saddr map @up4 return"),
            format!(
                "add rule inet {TABLE} upload counter name iifname . ip6 saddr map @up6 return"
            ),
            format!("add rule inet {TABLE} upload counter name unknown_up return"),
            format!("add rule inet {TABLE} download counter name total_down counter name lan_down"),
            format!(
                "add rule inet {TABLE} download counter name oifname . ip daddr map @down4 return"
            ),
            format!(
                "add rule inet {TABLE} download counter name oifname . ip6 daddr map @down6 return"
            ),
            format!("add rule inet {TABLE} download counter name unknown_down return"),
        ]);
        Ok(lines.join("\n") + "\n")
    }
}
fn counter(current: &Current, name: &str) -> Value {
    let (bytes, packets) = current
        .counters
        .get(name)
        .map_or((0, 0), |v| (v.bytes, v.packets));
    json!({"bytes":bytes.to_string(),"packets":packets.to_string()})
}

fn reconcile(current: &Current, dir: &str) -> Value {
    let mut result = json!({"bytes_match":null,"packets_match":null,"sum_overflow":false});
    let (Some(total), Some(unknown)) = (
        current.counters.get(&format!("total_{dir}")),
        current.counters.get(&format!("unknown_{dir}")),
    ) else {
        return result;
    };
    let mut bytes = Some(unknown.bytes);
    let mut packets = Some(unknown.packets);
    for (name, counter) in &current.counters {
        if device_counter(name).is_some_and(|(_, d)| d == dir) {
            bytes = bytes.and_then(|n| n.checked_add(counter.bytes));
            packets = packets.and_then(|n| n.checked_add(counter.packets));
        }
    }
    result["bytes_match"] = json!(bytes.map(|n| n == total.bytes));
    result["packets_match"] = json!(packets.map(|n| n == total.packets));
    result["sum_overflow"] = json!(bytes.is_none() || packets.is_none());
    result
}

pub fn report(current: &Current, flowtables: bool, inventory: Option<&Inventory>) -> Value {
    let mut conflicts = Vec::new();
    let mut by_id = HashMap::<&str, (BTreeSet<&str>, IndexSet<String>)>::new();
    let identities: Vec<_> = if let Some(inv) = inventory {
        for ((iface, addr), binding) in &inv.bindings {
            if let Some(id) = &binding.device_id {
                let (interfaces, addresses) = by_id.entry(id).or_default();
                interfaces.insert(iface);
                addresses.insert(addr.to_string());
            } else {
                conflicts.push(addr.to_string());
            }
        }
        inv.devices.keys().map(String::as_str).collect()
    } else {
        current
            .counters
            .keys()
            .filter_map(|name| device_counter(name))
            .filter_map(|(id, dir)| (dir == "up").then_some(id))
            .collect()
    };
    let mut devices = Vec::with_capacity(identities.len());
    for id in identities {
        let d = inventory.and_then(|inv| inv.devices.get(id));
        let mut mac = d.map(|d| d.mac.clone()).unwrap_or_default();
        if mac.is_empty() && id.len() == 12 {
            mac = (0..6)
                .map(|i| &id[2 * i..2 * i + 2])
                .collect::<Vec<_>>()
                .join(":");
        }
        let (interfaces, addresses) = by_id.remove(id).unwrap_or_default();
        let mut item = json!({"id":id,"mac":mac,"hostname":d.map_or("",|d|d.hostname.as_str()),
            "discovered":inventory.map(|_|d.is_some()),"interfaces":interfaces,"addresses":addresses,
            "up":counter(current,&format!("d_{id}_up")),"down":counter(current,&format!("d_{id}_down"))});
        if let Some(device) = d {
            if device.local {
                item["local"] = json!(true);
            }
            if !device.label.is_empty() {
                item["label"] = json!(device.label);
            }
        }
        devices.push(item);
    }
    let mut result = json!({"table_exists":current.exists,"table_owned":current.owned,"generation":current.generation,
        "flowtables_present":flowtables,"snapshot_atomic":false,"discovery_available":inventory.is_some(),
        "reconciliation":{"up":reconcile(current,"up"),"down":reconcile(current,"down")},
        "devices":devices,"conflicting_addresses":conflicts});
    for name in BASE.into_iter().chain(LAN) {
        if current.counters.contains_key(LAN[0]) {
            if name.starts_with("total_") {
                continue;
            }
        } else if LAN.contains(&name) {
            continue;
        }
        result[name] = counter(current, name);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_prefixes_collapse_overlaps_but_public_router_addresses_remain_single_hosts() {
        let mut inv = Inventory::default();
        for (ip, prefix) in [
            ("192.168.2.1", 24),
            ("203.0.113.1", 32),
            ("203.0.113.2", 32),
            ("2001:db8:2::1", 64),
            ("2001:db8:2::2", 128),
            ("2001:db8:1::1", 128),
            ("fd00::1", 64),
            ("2001:db8::1", 0),
        ] {
            inv.networks.insert((ip.parse().unwrap(), prefix));
        }
        let v4 = exclusions(&inv, true);
        assert!(v4.contains("192.168.0.0/16"));
        assert!(!v4.contains("192.168.2."));
        assert!(v4.contains("203.0.113.1, 203.0.113.2,"));
        let v6 = exclusions(&inv, false);
        assert!(v6.contains("2001:db8:1::1, 2001:db8:2::/64,"));
        assert!(!v6.contains("fd00:") && !v6.contains("2001:db8:2::2"));
    }

    #[test]
    fn docker_exceptions_precede_lan_exclusions_and_require_client_initiation() {
        let state = parse(json!({"nftables":[]})).unwrap();
        let endpoints = Endpoints {
            ips: ["172.30.0.2".parse().unwrap()].into_iter().collect(),
            listeners: vec![proxy::Listener {
                address: "0.0.0.0".parse().unwrap(),
                protocol: "udp".into(),
                port: 19020,
            }],
        };
        let plan = state
            .plan(
                &Inventory::default(),
                &["lan".into()],
                &["wan".into()],
                "12345678-1234-1234-1234-123456789abc",
                &endpoints,
            )
            .unwrap();
        let pos = |s: &str| plan.find(s).unwrap();
        assert!(
            pos("daddr { 172.30.0.2 } ct direction original goto upload") < pos("goto lan_upload")
        );
        assert!(
            pos("saddr { 172.30.0.2 } ct direction reply goto download") < pos("goto lan_download")
        );
        assert!(
            pos("udp dport 19020 ct direction original goto upload")
                < pos("input iifname \"lan\" goto lan_upload")
        );
        assert!(
            pos("udp sport 19020 ct direction reply goto download")
                < pos("output oifname \"lan\" goto lan_download")
        );
        assert!(
            pos("iifname \"lan\" oifname \"lan\" return")
                < pos("forward iifname \"lan\" goto lan_upload")
        );
        assert_eq!(plan.matches("counter name lan_up").count(), 1);
        assert_eq!(plan.matches("counter name lan_down").count(), 1);
    }
}
