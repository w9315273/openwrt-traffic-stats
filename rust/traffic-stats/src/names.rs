use crate::{
    common::{bounded, lock, parent, parse_json, replace, run},
    runtime,
};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Write},
    net::IpAddr,
    os::unix::fs::DirBuilderExt,
    path::Path,
};

const LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct Rule {
    pub section: String,
    pub name: String,
    pub mac: String,
    pub ip: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
}

pub fn valid_id(id: &str) -> bool {
    matches!(id.len(), 12 | 32)
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn valid_mac(mac: &str) -> bool {
    mac.len() == 17
        && mac.bytes().enumerate().all(|(i, c)| {
            if i % 3 == 2 {
                c == b':'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

impl Rule {
    fn parse(item: &Value, index: usize) -> Option<Self> {
        let record = item.as_object()?;
        let field = |key: &str| {
            record
                .get(key)
                .map_or(Some(""), Value::as_str)
                .map(str::trim)
        };
        let name = field("name")?;
        if name.is_empty()
            || name.chars().count() > 128
            || name.bytes().any(|c| c.is_ascii_control())
        {
            return None;
        }
        let mac = field("mac")?.to_ascii_lowercase();
        if !mac.is_empty() && !valid_mac(&mac) {
            return None;
        }
        let mut ip = field("ip")?.to_owned();
        if !ip.is_empty() {
            ip = ip.parse::<IpAddr>().ok()?.to_string();
        }
        if mac.is_empty() && ip.is_empty() {
            return None;
        }
        let id = match item.get("id") {
            None => String::new(),
            Some(value) => {
                let s = value.as_str()?;
                if s.len() != 32 || !valid_id(s) {
                    return None;
                }
                s.to_string()
            }
        };
        Some(Self {
            section: index.to_string(),
            name: name.to_owned(),
            mac,
            ip,
            id,
        })
    }
}

pub fn rules(entries: &[Value]) -> (Vec<Rule>, Vec<String>) {
    let mut used = HashSet::new();
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for (i, v) in entries.iter().enumerate() {
        match Rule::parse(v, i) {
            Some(rule) if rule.id.is_empty() || used.insert(rule.id.clone()) => valid.push(rule),
            _ => invalid.push(i.to_string()),
        }
    }
    (valid, invalid)
}

fn legacy(path: &Path) -> Result<Vec<Value>> {
    let candidates = [
        path.with_file_name("devices"),
        "/etc/config/traffic-stats-devices".into(),
        "/etc/config/traffic-stats".into(),
    ];
    let Some(input) = candidates.iter().find(|p| p.is_file()) else {
        return Ok(vec![]);
    };
    let source = fs::canonicalize(input)?;
    let result = run(&[
        "uci",
        "-q",
        "-c",
        parent(&source).to_str().context("Invalid directory")?,
        "export",
        source
            .file_name()
            .and_then(|p| p.to_str())
            .context("Invalid file name")?,
    ])?;
    let mut entries = Vec::new();
    let mut current = None;
    for line in std::str::from_utf8(&result)?.lines() {
        let fields = shell_words::split(line)?;
        let words: Vec<_> = fields.iter().map(String::as_str).collect();
        match words.as_slice() {
            ["config", kind, ..] => {
                current = if *kind == "device" {
                    entries.push(json!({}));
                    entries.last_mut()
                } else {
                    None
                };
            }
            [op, key, value] if matches!(*key, "name" | "mac" | "ip") => {
                if let Some(item) = current.as_deref_mut() {
                    match *op {
                        "option" => item[*key] = json!(value),
                        "list" => {
                            if !item[*key].is_array() {
                                item[*key] = json!([]);
                            }
                            if let Some(list) = item[*key].as_array_mut() {
                                list.push(json!(value));
                            }
                        }
                        _ => (),
                    }
                }
            }
            _ => (),
        }
    }
    Ok(entries)
}

pub fn read(path: &Path) -> Result<(Vec<Value>, String)> {
    let (entries, bytes) = match File::open(path) {
        Ok(file) => {
            let bytes = bounded(file, LIMIT)?;
            let Value::Array(entries) = parse_json(&bytes, LIMIT)? else {
                anyhow::bail!("Device names must be a JSON array")
            };
            (entries, bytes)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let entries = legacy(path)?;
            let bytes = serde_json::to_vec(&entries)?;
            (entries, bytes)
        }
        Err(e) => return Err(e.into()),
    };
    Ok((entries, format!("{:x}", Sha256::digest(&bytes))))
}

fn write(path: &Path, entries: &[Value]) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(entries)?;
    bytes.push(b'\n');
    ensure!(bytes.len() <= LIMIT, "Device file is too large");
    replace(path, true, |_, f| Ok(f.write_all(&bytes)?))
}

fn assign_ids(entries: &mut [Value]) -> Result<bool> {
    let mut changed = false;
    for rule in rules(entries).0 {
        if rule.id.is_empty() {
            entries[rule.section.parse::<usize>()?]["id"] =
                json!(runtime::uuid()?.replace('-', ""));
            changed = true;
        }
    }
    Ok(changed)
}

pub fn initialize(path: &Path, source: Option<&Path>) -> Result<Vec<Value>> {
    let _lock = lock(&path.with_file_name(".devices.lock"), true)?;
    let exists = path.try_exists()?;
    let mut entries = read(source.filter(|p| !exists && p.is_file()).unwrap_or(path))?.0;
    if assign_ids(&mut entries)? || !exists {
        write(path, &entries)?;
    }
    Ok(entries)
}

// 版本冲突与格式错误分开返回, 让前端知道何时需要重新加载编辑器.
pub fn save(
    path: &Path,
    action: &str,
    section: &str,
    values: &Value,
    revision: &str,
) -> Result<Option<usize>> {
    let dir = parent(path);
    if !dir.is_dir() {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    let _lock = lock(&dir.join(".devices.lock"), true)?;
    let (mut entries, current) = read(path)?;
    if revision != current {
        return Ok(None);
    }
    let i = if section.is_empty() {
        entries.len()
    } else {
        section.parse()?
    };
    if !section.is_empty() && i >= entries.len() {
        return Ok(None);
    }
    if action == "delete" {
        ensure!(i < entries.len(), "Missing rule index");
        entries.remove(i);
    } else {
        let rule = Rule::parse(values, i).context("Invalid naming rule")?;
        let mut entry = json!({"name":rule.name});
        if !rule.mac.is_empty() {
            entry["mac"] = json!(rule.mac);
        }
        if !rule.ip.is_empty() {
            entry["ip"] = json!(rule.ip);
        }
        if i < entries.len() {
            if let Some(old) = rules(&entries)
                .0
                .into_iter()
                .find(|r| r.section == i.to_string() && !r.id.is_empty())
            {
                entry["id"] = json!(old.id);
            }
            entries[i] = entry;
        } else {
            entries.push(entry);
        }
    }
    assign_ids(&mut entries)?;
    write(path, &entries)?;
    Ok(Some(i))
}

pub fn apply(devices: &mut [Value], rules: &[Rule]) {
    let by_id: HashMap<_, _> = rules
        .iter()
        .filter(|r| !r.id.is_empty())
        .map(|r| (r.id.as_str(), r))
        .collect();
    let mut legacy: Vec<_> = rules.iter().filter(|r| r.id.is_empty()).collect();
    legacy.sort_by_key(|r| (r.mac.is_empty(), r.ip.is_empty()));
    for device in devices {
        let Some(obj) = device.as_object_mut() else {
            continue;
        };
        let id = obj.get("id").and_then(Value::as_str).unwrap_or_default();
        let mut rule = by_id.get(id).copied();
        if id.len() != 32 && !legacy.is_empty() {
            let mac = obj.get("mac").and_then(Value::as_str).unwrap_or_default();
            let addresses: HashSet<_> = obj
                .get("addresses")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str()?.parse::<IpAddr>().ok())
                .map(|v| v.to_string())
                .collect();
            rule = legacy.iter().copied().find(|r| {
                (r.mac.is_empty() || r.mac.eq_ignore_ascii_case(mac))
                    && (r.ip.is_empty() || addresses.contains(&r.ip))
            });
        }
        let name = rule
            .map(|r| json!(r.name))
            .unwrap_or_else(|| obj.get("label").cloned().unwrap_or(json!("")));
        obj.insert("custom_name".into(), name);
        obj.insert(
            "name_rule".into(),
            json!(rule.map_or("", |r| r.section.as_str())),
        );
    }
}
