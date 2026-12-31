use super::{
    schema::{metadata, readonly},
    text,
};
use crate::{nft::valid_counter, runtime};
use anyhow::{ensure, Result};
use rusqlite::{
    functions::{Aggregate, Context as SqlContext, FunctionFlags},
    params,
};
use serde_json::{json, Value};
use std::path::Path;

// 日用量可以分别落在 SQLite 整数范围内, 但同一月的和可能超过 i64.
// 以十进制文本返回精确总数, 与概览相同, 避免转换成浮点数.
struct CountSum;

impl Aggregate<u128, String> for CountSum {
    fn init(&self, _: &mut SqlContext<'_>) -> rusqlite::Result<u128> {
        Ok(0)
    }
    fn step(&self, ctx: &mut SqlContext<'_>, sum: &mut u128) -> rusqlite::Result<()> {
        *sum += u128::from(ctx.get::<u64>(0)?);
        Ok(())
    }
    fn finalize(&self, _: &mut SqlContext<'_>, sum: Option<u128>) -> rusqlite::Result<String> {
        Ok(sum.unwrap_or_default().to_string())
    }
}

pub fn query(
    path: &Path,
    resolution: &str,
    from: &str,
    to: &str,
    counter: Option<&str>,
    limit: usize,
    include_events: bool,
) -> Result<Value> {
    ensure!(
        runtime::date(from)? <= runtime::date(to)?
            && (1..=10000).contains(&limit)
            && counter.is_none_or(valid_counter)
            && matches!(resolution, "30min" | "day" | "month"),
        "Invalid history query"
    );
    let (mut db, version) = readonly(path)?;
    if resolution == "month" {
        db.create_aggregate_function("count_sum", 1, FunctionFlags::SQLITE_UTF8, CountSum)?;
    }
    let tx = db.transaction()?;
    let mut rows = vec![];
    let mut truncated = false;
    // 明细, 事件和最后提交时间共用一份已提交的读快照.
    if resolution != "30min" || version >= 3 {
        let sql = match resolution {
            "30min" => "SELECT counter,day,timezone,bytes,packets,flags,bucket_start,coverage_ms
                FROM usage_30min WHERE day>=?1 AND day<=?2 AND (?3 IS NULL OR counter=?3)
                ORDER BY bucket_start,counter,timezone LIMIT ?4",
            "month" => "SELECT counter,substr(day,1,7),timezone,count_sum(bytes),count_sum(packets),flags_or(flags)
                FROM usage_daily WHERE day>=?1 AND day<=?2 AND (?3 IS NULL OR counter=?3)
                GROUP BY counter,substr(day,1,7),timezone ORDER BY substr(day,1,7),counter,timezone LIMIT ?4",
            _ => "SELECT counter,day,timezone,bytes,packets,flags
                FROM usage_daily WHERE day>=?1 AND day<=?2 AND (?3 IS NULL OR counter=?3)
                ORDER BY day,counter,timezone LIMIT ?4",
        };
        let mut stmt = tx.prepare(sql)?;
        let mut result = stmt.query(params![from, to, counter, limit + 1])?;
        while let Some(r) = result.next()? {
            if rows.len() == limit {
                truncated = true;
                break;
            }
            let count = |column: usize| {
                if resolution == "month" {
                    r.get::<_, String>(column)
                } else {
                    r.get::<_, u64>(column).map(|n| n.to_string())
                }
            };
            let mut row = json!({
                "counter": r.get::<_, String>(0)?,
                "timezone": r.get::<_, String>(2)?,
                "bytes": count(3)?,
                "packets": count(4)?,
                "flags": r.get::<_, i64>(5)?
            });
            row[if resolution == "month" {
                "month"
            } else {
                "day"
            }] = json!(r.get::<_, String>(1)?);
            if resolution == "30min" {
                row["bucket_start"] = json!(r.get::<_, i64>(6)?);
                row["coverage_ms"] = json!(r.get::<_, u64>(7)?);
            }
            rows.push(row);
        }
    }
    let last = metadata(&tx, "last_commit_ms")?.unwrap_or(0);
    let mut data = json!({"resolution":resolution,"from":from,"to":to,"pending_included":false,
                          "truncated":truncated,"last_commit_ms":last});
    data["rows"] = Value::Array(rows);
    // LuCI 一次加载会查询多组用量, 无需为每组重复读取相同的全局事件.
    if include_events {
        let events = tx
            .prepare("SELECT wall_ms,kind,counter,detail FROM events ORDER BY id DESC LIMIT 100")?
            .query_map([], |r| {
                Ok(json!({
                    "wall_ms": r.get::<_, i64>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "counter": r.get::<_, String>(2)?,
                    "detail": r.get::<_, String>(3)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        data["events"] = Value::Array(events);
        data["events_scope"] = json!("latest");
    }
    tx.commit()?;
    Ok(data)
}

#[derive(Default)]
pub struct HistoryIndex {
    pub devices: Vec<Value>,
    pub truncated: bool,
    pub legacy: bool,
    pub current: bool,
}

pub fn history_index(path: &Path) -> Result<HistoryIndex> {
    let (db, version) = readonly(path)?;
    // 采集停用时也能选择旧口径. 仅按主键前缀探测, 不在概览轮询时扫描历史明细.
    let mut index = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM usage_daily WHERE counter IN ('total_up','total_down')),
                EXISTS(SELECT 1 FROM usage_daily WHERE counter IN ('wan_up','wan_down','lan_up','lan_down'))",
        [],
        |row| Ok(HistoryIndex { legacy: row.get(0)?, current: row.get(1)?, ..Default::default() }),
    )?;
    let local = metadata(&db, "local_device_id")?.map(|id| format!("{id:012x}"));
    let label = if version >= 4 { "label" } else { "''" };
    let mut stmt = db.prepare(&format!(
        "SELECT id,mac,hostname,last_seen_ms,{label} FROM devices
                            ORDER BY last_seen_ms DESC,id LIMIT 1001"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if index.devices.len() == 1000 {
            index.truncated = true;
            break;
        }
        let mac = text(row.get(1)?, 18)?;
        let mut device = json!({"id":text(row.get(0)?,33)?,"mac":mac,
            "hostname":text(row.get(2)?,256)?,"last_seen_ms":row.get::<_,i64>(3)?});
        if local
            .as_ref()
            .is_some_and(|id| mac.replace(':', "").eq_ignore_ascii_case(id))
        {
            device["local"] = json!(true);
        }
        let label = text(row.get(4)?, 513)?;
        if !label.is_empty() {
            device["label"] = json!(label);
        }
        index.devices.push(device);
    }
    Ok(index)
}
