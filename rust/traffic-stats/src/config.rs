use crate::{
    common::{parse_json, run, MAX_JSON},
    names::{self, Rule},
    nft, proxy, store,
};
use anyhow::{ensure, Context, Result};
use indexmap::IndexSet;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Serialize)]
pub struct Config {
    pub enabled: bool,
    pub lan_devices: Vec<String>,
    pub wan_devices: Vec<String>,
    pub database: PathBuf,
    pub interval: i64,
    pub commit_interval: i64,
    pub retention: String,
    pub proxy_containers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_dir: Option<PathBuf>,
    #[serde(skip)]
    pub timezone: String,
    #[serde(skip)]
    pub rules: Vec<Rule>,
    #[serde(skip)]
    pub invalid_rules: Vec<String>,
}

fn package(name: &str) -> Result<Value> {
    let raw = match run(&[
        "ubus",
        "call",
        "uci",
        "get",
        &json!({"config":name}).to_string(),
    ]) {
        Ok(v) => v,
        Err(_) if !Path::new("/etc/config").join(name).try_exists()? => return Ok(json!({})),
        Err(e) => return Err(e),
    };
    let mut data = parse_json(&raw, MAX_JSON)?;
    ensure!(data["values"].is_object(), "Invalid UCI package response");
    Ok(data["values"].take())
}

fn option<'a>(section: &'a Value, key: &str, default: &'a str, capacity: usize) -> Result<&'a str> {
    let value = section
        .get(key)
        .map_or(Some(default), Value::as_str)
        .context("Invalid UCI string")?;
    ensure!(
        value.len() < capacity && !value.contains(['\r', '\n', '\0']),
        "Invalid UCI string option"
    );
    Ok(value)
}

fn number(section: &Value, key: &str, default: &str, min: i64, max: i64) -> Result<i64> {
    let raw = option(section, key, default, 32)?;
    let value = raw
        .trim_start_matches([' ', '\t', '\x0b', '\x0c'])
        .parse::<i64>()?;
    ensure!(
        (min..=max).contains(&value),
        "UCI numeric option is out of range"
    );
    Ok(value)
}

fn list(value: &Value, validate: fn(&str) -> bool) -> Result<Vec<String>> {
    let entries = if let Some(list) = value.as_array() {
        list.as_slice()
    } else {
        std::slice::from_ref(value)
    };
    let mut names = IndexSet::new();
    for item in entries {
        let s = item.as_str().context("Invalid UCI list")?;
        ensure!(validate(s), "Invalid UCI list entry");
        names.insert(s.to_owned());
    }
    Ok(names.into_iter().collect())
}

fn devices(main: &Value, key: &str, legacy: &str, default: &str) -> Result<Vec<String>> {
    let fallback = json!(default);
    let data = main
        .get(key)
        .or_else(|| main.get(legacy))
        .unwrap_or(&fallback);
    if data == "" {
        return Ok(vec![]);
    }
    list(data, nft::valid_interface)
}

fn parse(package: &Value, system: &Value) -> Result<Config> {
    let empty = json!({});
    let main = package.get("main").unwrap_or(&empty);
    ensure!(
        main.is_object(),
        "Invalid traffic statistics configuration section"
    );
    let enabled = match option(main, "enabled", "0", 16)? {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => anyhow::bail!("Invalid enabled setting"),
    };
    let lan_devices = devices(main, "lan_devices", "lan_device", "br-lan")?;
    let wan_devices = devices(main, "wan_devices", "wan_device", "")?;
    ensure!(
        !lan_devices.iter().any(|l| wan_devices.contains(l)),
        "LAN and WAN devices must not overlap"
    );
    ensure!(
        !enabled || (!lan_devices.is_empty() && !wan_devices.is_empty()),
        "Missing LAN or WAN device"
    );
    let interval = number(main, "interval", "5", 1, 3600)?;
    let commit_interval = number(main, "commit_interval", "60", interval, 86400)?;
    let retention = match main.get("retention") {
        None | Some(Value::Null) => ((number(main, "retention_days", "90", 1, 3650)? + 29) / 30)
            .min(120)
            .to_string(),
        Some(v) => store::retention(v.as_str().context("Invalid retention")?)?.to_string(),
    };
    let proxy_containers = list(
        main.get("proxy_containers").unwrap_or(&json!([])),
        proxy::valid_name,
    )?;
    let mut database = PathBuf::from(option(
        main,
        "database",
        "/etc/traffic-stats/traffic.db",
        4096,
    )?);
    ensure!(database.is_absolute(), "Invalid database path");
    let root = option(main, "storage_dir", "", 4096)?;
    let storage_dir = if root.is_empty() {
        None
    } else {
        let path = store::storage::directory(root)?;
        database = path.join("traffic.db");
        Some(path)
    };
    let section = system
        .as_object()
        .context("Invalid system configuration")?
        .values()
        .find(|s| s[".type"] == "system")
        .unwrap_or(&empty);
    let timezone = option(section, "timezone", "UTC0", 128)?.to_owned();
    ensure!(!timezone.is_empty(), "Invalid empty timezone");
    Ok(Config {
        enabled,
        lan_devices,
        wan_devices,
        interval,
        commit_interval,
        retention,
        database,
        storage_dir,
        timezone,
        proxy_containers,
        rules: vec![],
        invalid_rules: vec![],
    })
}

impl Config {
    pub fn names_file(&self) -> PathBuf {
        crate::common::parent(&self.database).join("devices.json")
    }
    pub fn load(include_names: bool) -> Result<Self> {
        let mut config = parse(&package("traffic-stats")?, &package("system")?)?;
        if include_names {
            (config.rules, config.invalid_rules) =
                names::rules(&names::read(&config.names_file())?.0);
        }
        Ok(config)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_lists_and_legacy_fallbacks_match_existing_uci() {
        let system =
            json!({"defaults":{".type":"other"},"s":{".type":"system","timezone":"KST-9"}});
        let config = parse(
            &json!({"main":{
                "lan_devices":["br-lan","lan2","br-lan"],"lan_device":"ignored",
                "wan_device":"pppoe-wan","enabled":"yes","retention_days":"61",
                "proxy_containers":["WARP","DNS","WARP"],"storage_dir":"/mnt/usage///"
            }}),
            &system,
        )
        .unwrap();
        assert_eq!(config.lan_devices, ["br-lan", "lan2"]);
        assert_eq!(config.wan_devices, ["pppoe-wan"]);
        assert_eq!(config.proxy_containers, ["WARP", "DNS"]);
        assert_eq!(config.database, Path::new("/mnt/usage/traffic.db"));
        assert_eq!(config.retention, "3");
        assert_eq!(config.timezone, "KST-9");
        let config = parse(&json!({}), &json!({})).unwrap();
        assert!(!config.enabled);
        assert_eq!((config.interval, config.commit_interval), (5, 60));
        assert_eq!(config.lan_devices, ["br-lan"]);
        assert!(config.wan_devices.is_empty());
        assert_eq!(config.timezone, "UTC0");
    }

    #[test]
    fn invalid_uci_must_not_activate_defaults() {
        for section in [
            json!({"lan_devices":["br-lan"],"wan_device":"br-lan"}),
            json!({"enabled":"1","wan_devices":[]}),
            json!({"lan_devices":["lan",5]}),
            json!({"lan_devices":"br-lan lan2"}),
            json!({"enabled":true}),
            json!({"commit_interval":"4"}),
            json!({"retention":"121mo"}),
            json!({"retention_days":"0"}),
            json!({"proxy_containers":["--help"]}),
            json!({"storage_dir":"/tmp/../tmp"}),
            json!({"database":"relative.db"}),
        ] {
            assert!(
                parse(&json!({"main":section}), &json!({})).is_err(),
                "{section}"
            );
        }
    }
}
