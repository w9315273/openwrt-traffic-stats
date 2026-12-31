use crate::{
    common::{bounded, parse_json, run},
    config::Config,
    names, nft, proxy, runtime, store,
};
use anyhow::{ensure, Context, Result};
use chrono::Datelike;
use serde_json::{json, Value};
use std::{collections::BTreeSet, ffi::CString, fs, io, path::Path};
use traffic_accounting::half_hour_at;

pub const MAX_REQUEST: usize = 64 * 1024;
const MAX_RESPONSE: usize = 240 * 1024;

pub fn schema() -> Value {
    json!({"status":{},"containers":{},
        "history":{"resolution":"","from":"","to":"","counter":"","limit":0,"include_events":true},
        "service":{"action":""},"name_list":{},
        "name_save":{"action":"","section":"","name":"","mac":"","ip":"","revision":""}})
}

fn success(data: Value) -> Value {
    json!({"ok":true,"data":data})
}
fn failure(code: &str, message: &str) -> Value {
    json!({"ok":false,"error":code,"message":message})
}
fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

fn interface(name: &str) -> Value {
    let present =
        CString::new(name).is_ok_and(|s| unsafe { libc::if_nametoindex(s.as_ptr()) } != 0);
    let carrier = if present {
        fs::read_to_string(Path::new("/sys/class/net").join(name).join("carrier"))
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            })
    } else {
        None
    };
    json!({"name":name,"present":present,"carrier":carrier})
}

fn status(config: &Config, snapshot: &Path) -> Value {
    let mut data = match runtime::read(snapshot) {
        Ok(mut data) => {
            data["available"] = json!(true);
            data
        }
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            json!({"running":false,"stale":true,"reason":"runtime_missing","available":false})
        }
        Err(_) => {
            json!({"running":false,"stale":true,"reason":"runtime_unreadable","available":false,
            "runtime_error":"The collector runtime status could not be read."})
        }
    };
    data["configuration"] = json!(config);
    data["timezone"] = json!(config.timezone);
    data["local_date"] = json!(runtime::set_timezone(&config.timezone)
        .and_then(|_| runtime::day(runtime::wall_ms()))
        .ok());
    let interfaces = |names: &[String]| names.iter().map(|s| interface(s)).collect::<Vec<_>>();
    data["interfaces"] =
        json!({"lan":interfaces(&config.lan_devices),"wan":interfaces(&config.wan_devices)});
    let mut index = if config.database.is_file() {
        store::history_index(&config.database).unwrap_or_else(|_| {
            data["history_error"] = json!("Saved device metadata could not be read.");
            Default::default()
        })
    } else {
        Default::default()
    };
    if let Some(devices) = data.get_mut("devices").and_then(Value::as_array_mut) {
        names::apply(devices, &config.rules);
    }
    names::apply(&mut index.devices, &config.rules);
    data["known_devices"] = Value::Array(index.devices);
    data["known_devices_truncated"] = json!(index.truncated);
    data["history_totals"] = match (index.legacy, index.current) {
        (true, false) => json!(["total", "wan", "lan"]),
        (true, true) => json!(["wan", "lan", "total"]),
        (false, _) => json!(["wan", "lan"]),
    };
    data["invalid_name_rules"] = json!(config.invalid_rules);
    success(data)
}

fn timeline(data: &mut Value, day: chrono::NaiveDate, default_zone: &str) -> Result<()> {
    let mut zones = BTreeSet::new();
    for row in data["rows"].as_array().context("Missing history rows")? {
        zones.insert(
            row["timezone"]
                .as_str()
                .context("Invalid timezone")?
                .to_owned(),
        );
    }
    if zones.is_empty() {
        zones.insert(default_zone.to_owned());
    }
    let next = day.succ_opt().context("Invalid date")?;
    ensure!(next.year() <= 9999, "Invalid calendar day");
    let mut slots = Vec::new();
    let label = |t: libc::tm| format!("{:02}:{:02}", t.tm_hour, t.tm_min);
    // 一次 rpcd 调用只处理一条请求, 历史时区不会泄漏到采集器或下一次查询.
    for zone in zones.iter().take(8) {
        runtime::set_timezone(zone)?;
        let mut stamp = runtime::midnight(day)?;
        let end = runtime::midnight(next)?;
        ensure!(
            (1..=90000).contains(&(end - stamp)),
            "Unsupported local calendar day"
        );
        while stamp < end {
            let t = runtime::local(stamp)?;
            let minutes = t.tm_gmtoff.unsigned_abs() / 60;
            let offset = format!(
                "{}{:02}{:02}",
                if t.tm_gmtoff < 0 { '-' } else { '+' },
                minutes / 60,
                minutes % 60
            );
            let boundary = (half_hour_at(stamp * 1000)?.end_ms / 1000).min(end);
            ensure!(boundary > stamp, "Invalid local time boundary");
            slots.push(
                json!({"start":stamp,"end":boundary,"timezone":zone,"label":label(t),
                "offset":offset,"end_label":label(runtime::local(boundary)?),"group_start":stamp}),
            );
            stamp = boundary;
        }
    }
    slots.sort_by(|a, b| {
        a["start"]
            .as_i64()
            .cmp(&b["start"].as_i64())
            .then_with(|| a["timezone"].as_str().cmp(&b["timezone"].as_str()))
    });
    data["slots"] = Value::Array(slots);
    data["multiple_timezones"] = json!(zones.len() > 1);
    data["timeline_truncated"] = json!(zones.len() > 8);
    Ok(())
}

fn field<'a>(request: &'a Value, name: &str, default: &'a str) -> Option<&'a str> {
    request
        .get(name)
        .map_or(Some(default), Value::as_str)
        .filter(|s| !s.contains('\0'))
}

fn history(config: &Config, request: &Value) -> Value {
    let bad_dates = || invalid("Invalid history dates, resolution or counter.");
    let (Some(from), Some(to), Some(res), Some(counter)) = (
        field(request, "from", ""),
        field(request, "to", ""),
        field(request, "resolution", "day"),
        field(request, "counter", ""),
    ) else {
        return bad_dates();
    };
    let (Ok(first), Ok(last)) = (runtime::date(from), runtime::date(to)) else {
        return bad_dates();
    };
    if last < first || (!counter.is_empty() && !nft::valid_counter(counter)) {
        return bad_dates();
    }
    let max = match res {
        "30min" => 1,
        "day" => 366,
        "month" => 3660,
        _ => return invalid("Unsupported history resolution."),
    };
    if (last - first).num_days() >= max {
        return failure(
            "range_too_large",
            "Reduce the date range or choose a coarser resolution.",
        );
    }
    let Some(limit) = request
        .get("limit")
        .map_or(Some(1000), Value::as_u64)
        .filter(|v| (1..=1000).contains(v))
    else {
        return invalid("History limit must be an integer from 1 to 1000.");
    };
    let Some(include_events) = request
        .get("include_events")
        .map_or(Some(true), Value::as_bool)
    else {
        return invalid("include_events must be a boolean.");
    };
    match fs::metadata(&config.database) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return failure(
                "not_initialized",
                "No history database has been created yet.",
            )
        }
        Err(_) => {
            return failure(
                "history_unavailable",
                "The history database is not accessible.",
            )
        }
        Ok(meta) if !meta.is_file() => {
            return failure(
                "history_unavailable",
                "The history database is not a regular file.",
            )
        }
        _ => (),
    }
    let response = store::query(
        &config.database,
        res,
        from,
        to,
        (!counter.is_empty()).then_some(counter),
        limit as usize,
        include_events,
    )
    .and_then(|mut data| {
        if res == "30min" {
            timeline(&mut data, first, &config.timezone)?;
        }
        Ok(data)
    });
    match response {
        Ok(data) => success(data),
        Err(_) => failure("history_unavailable", "Saved history could not be read."),
    }
}

fn service(request: &Value, enabled: bool, script: &str) -> Value {
    let Some(action @ ("start" | "stop" | "restart")) = request["action"].as_str() else {
        return invalid("Unsupported service action.");
    };
    if action != "stop" && !enabled {
        return failure(
            "service_disabled",
            "Enable the collector in its configuration first.",
        );
    }
    if run(&[script, action]).is_err() {
        return failure(
            "service_failed",
            "The service action failed. Check the system log.",
        );
    }
    success(json!({"action":action,"accepted":true}))
}

fn save(config: &Config, request: &Value) -> Value {
    let bad = || invalid("Invalid device naming request.");
    let (Some(action @ ("save" | "delete")), Some(section)) =
        (request["action"].as_str(), field(request, "section", ""))
    else {
        return bad();
    };
    if (action == "delete" && section.is_empty())
        || section.len() > 10
        || !section.bytes().all(|c| c.is_ascii_digit())
    {
        return bad();
    }
    let mut entry = json!({});
    for key in ["name", "mac", "ip"] {
        let Some(s) = field(request, key, "") else {
            return bad();
        };
        entry[key] = json!(s);
    }
    if action == "save" && names::rules(std::slice::from_ref(&entry)).0.is_empty() {
        return invalid("Invalid device name, MAC or IP address.");
    }
    let revision = request["revision"].as_str().unwrap_or_default();
    match names::save(&config.names_file(), action, section, &entry, revision) {
        Ok(Some(i)) => success(json!({"section":i.to_string()})),
        Ok(None) => failure(
            "name_conflict",
            "This rule has changed. Close and reopen the editor.",
        ),
        Err(_) => failure(
            "name_save_failed",
            "Device names could not be saved. Check the storage directory and permissions.",
        ),
    }
}
pub fn call(method: &str, stream: impl io::Read, snapshot: &Path, script: &str) -> Value {
    const BAD_REQUEST: &str = "Expected a bounded JSON object with supported parameters.";
    let Ok(request) =
        bounded(stream, MAX_REQUEST).and_then(|bytes| parse_json(&bytes, MAX_REQUEST))
    else {
        return invalid(BAD_REQUEST);
    };
    let Some(object) = request.as_object() else {
        return invalid(BAD_REQUEST);
    };
    let methods = schema();
    let allowed = &methods[method];
    for (key, value) in object {
        let valid = if key == "ubus_rpc_session" {
            value.as_str().is_some_and(|s| !s.contains('\0'))
        } else {
            allowed.get(key).is_some()
        };
        if !valid {
            return invalid(BAD_REQUEST);
        }
    }
    if allowed.is_null() {
        return failure("unknown_method", "Unsupported RPC method.");
    }
    if method == "containers" {
        return match proxy::containers() {
            Ok(list) => success(json!(list)),
            Err(_) => failure(
                "docker_unavailable",
                "Cannot read local Docker containers. Check the Docker service and CLI.",
            ),
        };
    }
    // 配置损坏时也允许用户停止服务, 其余操作必须使用当前的有效配置.
    if method == "service" && request["action"] == "stop" {
        return service(&request, false, script);
    }
    let Ok(config) = Config::load(matches!(method, "status" | "history")) else {
        return failure(
            "invalid_configuration",
            "The traffic statistics configuration is invalid.",
        );
    };
    match method {
        "status" => status(&config, snapshot),
        "history" => history(&config, &request),
        "name_list" => match names::read(&config.names_file()) {
            Ok((entries, revision)) => {
                success(json!({"rules":names::rules(&entries).0,"revision":revision}))
            }
            Err(_) => failure(
                "name_read_failed",
                "Device names could not be read. Check the storage directory and JSON file.",
            ),
        },
        "name_save" => save(&config, &request),
        _ => service(&request, config.enabled, script),
    }
}

pub fn encode(reply: &Value) -> String {
    use std::fmt::Write;
    let json = reply.to_string();
    if json.len() <= MAX_RESPONSE {
        if json.is_ascii() && !json.as_bytes().contains(&0x7f) {
            return json;
        }
        // 与原 rpcd 接口保持相同的转义和字节上限, 超限时只返回一个完整的错误对象.
        let mut out = String::with_capacity(json.len());
        for unit in json.encode_utf16() {
            if unit < 127 {
                out.push(unit as u8 as char);
            } else {
                let _ = write!(&mut out, "\\u{unit:04x}");
            }
            if out.len() > MAX_RESPONSE {
                break;
            }
        }
        if out.len() <= MAX_RESPONSE {
            return out;
        }
    }
    failure("response_too_large", "Reduce the query range or row limit.").to_string()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_limit_includes_ascii_escapes_and_surrogate_pairs() {
        let sample = json!(["类型", "\u{7f}", "🌐"]);
        let wire = encode(&sample);
        assert!(wire.is_ascii());
        assert!(wire.contains(r#"\u007f"#));
        assert!(wire.contains(r#"\ud83c\udf10"#));
        assert_eq!(serde_json::from_str::<Value>(&wire).unwrap(), sample);
        let oversized = json!({"s":"名".repeat(MAX_RESPONSE / 6)});
        let failure: Value = serde_json::from_str(&encode(&oversized)).unwrap();
        assert_eq!(failure["error"], "response_too_large");
    }
}
