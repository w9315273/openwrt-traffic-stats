//! Docker 查询只请求归集和展示需要的字段, 不读取环境变量等容器私有配置.
use crate::common::{parse_json, run, MAX_JSON};
use anyhow::{ensure, Context, Result};
use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, net::IpAddr};

const DOCKER: [&str; 3] = ["/usr/bin/docker", "-H", "unix:///var/run/docker.sock"];
const FIELDS: &str = concat!(
    r#"{"name":{{json .Name}},"image":{{json .Config.Image}},"#,
    r#""state":{{json .State.Status}},"running":{{json .State.Running}},"#,
    r#""mode":{{json .HostConfig.NetworkMode}},"#,
    r#""networks":{{json .NetworkSettings.Networks}},"ports":{{json .NetworkSettings.Ports}}}"#
);

#[derive(Clone, Debug, Serialize, Eq, PartialEq, Ord, PartialOrd)]
pub struct Listener {
    pub address: IpAddr,
    pub protocol: String,
    pub port: u16,
}

#[derive(Deserialize)]
struct Record {
    name: String,
    image: String,
    state: String,
    mode: String,
    running: Option<bool>,
    #[serde(default)]
    networks: Value,
    #[serde(default)]
    ports: Value,
}

#[derive(Serialize)]
pub struct Container {
    pub name: String,
    pub image: String,
    pub state: String,
    pub addresses: IndexSet<IpAddr>,
    #[serde(skip)]
    pub listeners: BTreeSet<Listener>,
}

#[derive(Serialize, Default)]
pub struct Containers {
    pub containers: Vec<Container>,
    pub excluded_names: BTreeSet<String>,
}

#[derive(Default, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub ips: IndexSet<IpAddr>,
    pub listeners: Vec<Listener>,
}

pub fn valid_name(name: &str) -> bool {
    name.len() <= 255
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

pub fn valid_address(ip: IpAddr) -> bool {
    !(ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_loopback()
        || match ip {
            IpAddr::V4(v) => v.is_link_local(),
            IpAddr::V6(v) => v.is_unicast_link_local(),
        })
}

fn parse_port(port: &str) -> Result<u16> {
    ensure!(port.bytes().all(|c| c.is_ascii_digit()), "Invalid port");
    let n = port.parse()?;
    ensure!(n != 0, "Invalid port");
    Ok(n)
}

fn listeners(ports: &Value) -> Result<BTreeSet<Listener>> {
    let mut result = BTreeSet::new();
    if ports.is_null() {
        return Ok(result);
    }
    for (key, bindings) in ports
        .as_object()
        .context("Invalid Docker published ports")?
    {
        let (port, protocol) = key
            .split_once('/')
            .context("Invalid Docker container port")?;
        parse_port(port)?;
        ensure!(
            !protocol.is_empty() && protocol.bytes().all(|c| c.is_ascii_lowercase()),
            "Invalid protocol"
        );
        if !matches!(protocol, "tcp" | "udp") || bindings.is_null() {
            continue;
        }
        for binding in bindings
            .as_array()
            .context("Invalid Docker port bindings")?
        {
            let host = binding
                .get("HostIp")
                .map_or(Some(""), Value::as_str)
                .context("Invalid HostIp")?;
            let port = binding["HostPort"].as_str().context("Invalid HostPort")?;
            ensure!(port.len() <= 5, "Invalid HostPort");
            result.insert(Listener {
                address: if host.is_empty() { "0.0.0.0" } else { host }.parse()?,
                protocol: protocol.to_string(),
                port: parse_port(port)?,
            });
        }
    }
    Ok(result)
}

fn ids() -> Result<IndexSet<String>> {
    let raw = run(&[
        &DOCKER[..],
        &["container", "ls", "--all", "--quiet", "--no-trunc"],
    ]
    .concat())?;
    let mut values = IndexSet::new();
    for id in std::str::from_utf8(&raw)?.split_ascii_whitespace() {
        ensure!(
            id.len() == 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "Invalid Docker container ID"
        );
        values.insert(id.to_owned());
    }
    Ok(values)
}

fn inspect(identities: &IndexSet<String>) -> Result<Vec<Record>> {
    let names: Vec<_> = identities.iter().map(String::as_str).collect();
    let mut result = Vec::new();
    for chunk in names.chunks(128) {
        let args = [
            &DOCKER[..],
            &["container", "inspect", "--format", FIELDS],
            chunk,
        ]
        .concat();
        let raw = run(&args)?;
        let lines: Vec<_> = std::str::from_utf8(&raw)?.lines().collect();
        ensure!(
            lines.len() == chunk.len(),
            "Incomplete Docker container inspection"
        );
        for line in lines {
            result.push(serde_json::from_value(parse_json(
                line.as_bytes(),
                MAX_JSON,
            )?)?);
        }
    }
    Ok(result)
}

fn collect(records: Vec<Record>) -> Result<Containers> {
    let mut result = Containers::default();
    for record in records {
        let name = record
            .name
            .strip_prefix('/')
            .unwrap_or(&record.name)
            .to_owned();
        ensure!(valid_name(&name), "Invalid proxy container name");
        if matches!(record.mode.as_str(), "host" | "none") || record.mode.starts_with("container:")
        {
            result.excluded_names.insert(name);
            continue;
        }
        let mut container = Container {
            name,
            image: record.image,
            state: record.state,
            addresses: IndexSet::new(),
            listeners: BTreeSet::new(),
        };
        if record.running.context("Invalid Docker container state")? {
            if !record.networks.is_null() {
                for network in record
                    .networks
                    .as_object()
                    .context("Invalid Docker networks")?
                    .values()
                {
                    ensure!(network.is_object(), "Invalid Docker endpoint");
                    for field in ["IPAddress", "GlobalIPv6Address"] {
                        let addr = &network[field];
                        if addr.is_null() || addr == "" {
                            continue;
                        }
                        let ip = addr
                            .as_str()
                            .context("Invalid proxy container IP")?
                            .parse()?;
                        ensure!(valid_address(ip), "Invalid proxy container IP");
                        container.addresses.insert(ip);
                    }
                }
            }
            container.listeners = listeners(&record.ports)?;
        }
        result.containers.push(container);
    }
    result.containers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(result)
}

pub fn containers() -> Result<Containers> {
    let first = ids()?;
    let records = match inspect(&first) {
        Ok(v) => v,
        Err(e) => {
            // 枚举与 inspect 之间容器可能退出, 只在列表改变时重试一次.
            let refreshed = ids()?;
            if refreshed == first {
                return Err(e);
            }
            inspect(&refreshed)?
        }
    };
    collect(records)
}

pub fn selected(names: &[String]) -> Result<Endpoints> {
    if names.is_empty() {
        return Ok(Endpoints::default());
    }
    let mut ips = IndexSet::new();
    let mut published = BTreeSet::new();
    for c in containers()?.containers {
        if names.contains(&c.name) {
            ips.extend(c.addresses);
            published.extend(c.listeners);
        }
    }
    let mut listeners: Vec<_> = published.into_iter().collect();
    listeners.sort_by_cached_key(|l| (l.address.to_string(), l.protocol.clone(), l.port));
    Ok(Endpoints { ips, listeners })
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn record(mode: &str) -> Record {
        serde_json::from_value(json!({"name":"/web","image":"example","mode":mode,
            "state":"running","running":true,
            "networks":{"a":{"IPAddress":"192.0.2.2","GlobalIPv6Address":"2001:0DB8::1"},
                        "b":{"IPAddress":"192.0.2.2"}},
            "ports":{"80/tcp":[{"HostIp":"","HostPort":"8080"},{"HostIp":"::","HostPort":"8080"}],
                     "999/udp":null,"80/sctp":[{"HostIp":"","HostPort":"1234"}]}
        }))
        .unwrap()
    }
    #[test]
    fn only_running_routable_containers_have_listeners() {
        for mode in ["host", "none", "container:other"] {
            let result = collect(vec![record(mode)]).unwrap();
            assert!(result.containers.is_empty());
            assert!(result.excluded_names.contains("web"));
        }
        let mut paused = record("bridge");
        paused.running = Some(false);
        let result = collect(vec![paused]).unwrap();
        assert!(result.containers[0].listeners.is_empty());
        assert!(result.containers[0].addresses.is_empty());
        let result = collect(vec![record("bridge")]).unwrap();
        let container = &result.containers[0];
        assert_eq!(container.addresses.len(), 2);
        assert_eq!(container.listeners.len(), 2);
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("listeners"));
        assert!(!FIELDS.contains("Env"));
    }

    #[test]
    fn malformed_bindings_never_reach_rules() {
        for bad in [
            json!({"80/tcp":[{"HostPort":"0"}]}),
            json!({"80/tcp":[{"HostPort":"65536"}]}),
            json!({"80/tcp":[{"HostIp":"fe80::1%eth0","HostPort":"8080"}]}),
            json!({"not-a-port":null}),
        ] {
            assert!(listeners(&bad).is_err());
        }
        for addr in [
            "0.0.0.0",
            "::1",
            "::",
            "fe80::abcd",
            "127.0.0.3",
            "224.0.0.2",
            "ff02::1",
            "169.254.4.1",
        ] {
            assert!(!valid_address(addr.parse().unwrap()));
        }
    }
}
