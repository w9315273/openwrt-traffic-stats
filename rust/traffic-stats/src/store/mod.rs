//! 单写入者先暂存采样, 定时在同一事务中提交用量和检查点.
mod history;
mod schema;
pub mod storage;

use crate::{
    discovery::{normalize_mac, Device, Inventory},
    names::Rule,
    nft::{device_counter, valid_counter},
    runtime, wan,
};
use anyhow::{ensure, Context, Result};
use chrono::{Datelike, Months};
pub use history::{history_index, query};
use indexmap::IndexMap;
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};
use traffic_accounting::{Batch, Checkpoint};

const FIELDS: &str = "counter,handle,bytes,packets,boot_id,generation,timezone,wall_ms,mono_ms";
const DAILY: &str = "ON CONFLICT(counter,day,timezone) DO UPDATE SET
    bytes=usage_daily.bytes+excluded.bytes, packets=usage_daily.packets+excluded.packets,
    flags=usage_daily.flags|excluded.flags";
const DETAIL: &str = "ON CONFLICT(counter,bucket_start,day,timezone) DO UPDATE SET
    bytes=usage_30min.bytes+excluded.bytes, packets=usage_30min.packets+excluded.packets,
    flags=usage_30min.flags|excluded.flags";
const COVERAGE: &str = ", coverage_ms=usage_30min.coverage_ms+excluded.coverage_ms";
const DEVICE: &str = "ON CONFLICT(id) DO UPDATE SET mac=excluded.mac,
    hostname=CASE WHEN excluded.hostname='' THEN devices.hostname ELSE excluded.hostname END,
    last_seen_ms=excluded.last_seen_ms, label=excluded.label";

pub fn retention(value: &str) -> Result<u32> {
    let value = value.trim();
    if value == "0" {
        return Ok(0);
    }
    let n = value.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = value.split_at(n);
    ensure!(!number.starts_with('0'), "Invalid retention");
    let count: u32 = number.parse()?;
    let months = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "mo" | "个月" | "月" => count,
        "y" | "年" => count.checked_mul(12).context("Invalid retention")?,
        _ => anyhow::bail!("Invalid retention unit"),
    };
    ensure!((1..=120).contains(&months), "Invalid retention");
    Ok(months)
}

fn text(value: String, capacity: usize) -> Result<String> {
    ensure!(
        value.len() < capacity && !value.contains('\0'),
        "Invalid text field"
    );
    Ok(value)
}

fn local_identity(d: &Device) -> Result<i64> {
    let (mac, id) = normalize_mac(&d.mac).context("Invalid local device identity")?;
    ensure!(
        mac == d.mac && (d.id == id || (d.id.len() == 32 && crate::names::valid_id(&d.id))),
        "Invalid local device identity"
    );
    Ok(i64::from_str_radix(&id, 16)?)
}

fn checkpoint(row: &Row<'_>) -> Result<Checkpoint> {
    let number = |col: usize| -> Result<u64> {
        let value: String = row.get(col)?;
        ensure!(
            value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit()),
            "Invalid persisted checkpoint"
        );
        Ok(value.parse()?)
    };
    Ok(Checkpoint {
        counter: text(row.get(0)?, 40)?,
        handle: number(1)?,
        bytes: number(2)?,
        packets: number(3)?,
        boot_id: text(row.get(4)?, 37)?,
        generation: text(row.get(5)?, 37)?,
        timezone: text(row.get(6)?, 128)?,
        wall_ms: row.get(7)?,
        mono_ms: row.get(8)?,
    })
}

pub struct Store {
    db: Connection,
    months: u32,
    pub dirty: bool,
    pub last_commit_ms: i64,
    local_id: Option<i64>,
    owners: HashMap<String, String>,
    labels: HashMap<String, String>,
    month_cache: Option<(String, HashMap<String, u128>)>,
    retired_links: Vec<String>,
}

impl Store {
    pub fn open(path: &Path, months: u32, zone: &str) -> Result<Self> {
        let db = schema::writer(path, zone)?;
        let last_commit_ms = schema::metadata(&db, "last_commit_ms")?.unwrap_or(0);
        Ok(Self {
            db,
            months,
            dirty: false,
            last_commit_ms,
            local_id: None,
            owners: HashMap::new(),
            labels: HashMap::new(),
            month_cache: None,
            retired_links: Vec::new(),
        })
    }

    pub fn load_local(&self) -> Result<Option<Device>> {
        let Some(value) = schema::metadata(&self.db, "local_device_id")? else {
            return Ok(None);
        };
        ensure!((1..(1i64 << 48)).contains(&value), "Invalid local identity");
        let id = format!("{value:012x}");
        let mac = (0..6)
            .map(|i| &id[2 * i..2 * i + 2])
            .collect::<Vec<_>>()
            .join(":");
        let hostname = self
            .db
            .query_row(
                "SELECT hostname FROM main.devices WHERE mac=? ORDER BY last_seen_ms DESC LIMIT 1",
                [&mac],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default();
        let device = Device {
            id,
            mac,
            local: true,
            hostname: text(hostname, 256)?,
            ..Default::default()
        };
        local_identity(&device)?;
        Ok(Some(device))
    }

    pub fn checkpoints(&self) -> Result<IndexMap<String, Checkpoint>> {
        let mut stmt = self.db.prepare(&format!(
            "SELECT {FIELDS} FROM main.checkpoints ORDER BY counter"
        ))?;
        let mut rows = stmt.query([])?;
        let mut result = IndexMap::new();
        while let Some(row) = rows.next()? {
            let cp = checkpoint(row)?;
            result.insert(cp.counter.clone(), cp);
        }
        Ok(result)
    }

    pub fn resume(&mut self, wans: &[String]) -> Result<IndexMap<String, Checkpoint>> {
        let mut previous = self.checkpoints()?;
        // 主动取消选择与临时掉线不同. 重新选中时不补记未监测期间的流量.
        previous.retain(|name, _| {
            if wan::checkpoint(name).is_some_and(|(dev, _)| !wans.iter().any(|v| v == dev)) {
                self.retired_links.push(name.clone());
                return false;
            }
            true
        });
        Ok(previous)
    }

    pub fn month_usage(&mut self, day: &str) -> Result<Value> {
        runtime::date(day)?;
        let start = format!("{}-01", &day[..7]);
        // 持久层只在本进程成功提交后变化, 临时增量需在每轮采样后重新纳入概览.
        let add = |schema: &str, values: &mut HashMap<String, u128>| -> Result<()> {
            let mut stmt = self.db.prepare_cached(&format!(
                "SELECT counter,bytes FROM {schema}.usage_daily WHERE day>=? AND day<=?"
            ))?;
            let mut rows = stmt.query([start.as_str(), day])?;
            while let Some(row) = rows.next()? {
                *values.entry(row.get(0)?).or_default() += u128::from(row.get::<_, u64>(1)?);
            }
            Ok(())
        };
        if self
            .month_cache
            .as_ref()
            .is_none_or(|(date, _)| date != day)
        {
            let mut committed = HashMap::new();
            add("main", &mut committed)?;
            self.month_cache = Some((day.to_owned(), committed));
        }
        let mut counters = self
            .month_cache
            .as_ref()
            .context("Missing month cache")?
            .1
            .clone();
        add("pending", &mut counters)?;
        let values: HashMap<_, _> = counters
            .into_iter()
            .map(|(k, n)| (k, n.to_string()))
            .collect();
        Ok(json!({"month":&day[..7],"counters":values}))
    }

    pub fn sync_rules(&mut self, rules: &[Rule]) -> Result<()> {
        let mut owners = HashMap::new();
        let mut labels = HashMap::new();
        for r in rules {
            labels.insert(r.id.clone(), r.name.clone());
            if !r.mac.is_empty() && r.ip.is_empty() {
                owners
                    .entry(r.mac.replace(':', ""))
                    .or_insert_with(|| r.id.clone());
            }
        }
        if owners == self.owners && labels == self.labels {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for schema in ["main", "pending"] {
            for (mac, owner) in &owners {
                if self.owners.get(mac) != Some(owner) {
                    adopt(&tx, schema, mac, owner, &labels[owner])?;
                }
            }
            for (owner, label) in &labels {
                if self.labels.get(owner) != Some(label) {
                    tx.execute(
                        &format!("UPDATE {schema}.devices SET label=?1 WHERE id=?2 AND label<>?1"),
                        [label, owner],
                    )?;
                }
            }
        }
        tx.commit()?;
        self.owners = owners;
        self.labels = labels;
        self.month_cache = None;
        Ok(())
    }

    pub fn stage(&mut self, batch: &Batch, inventory: &Inventory) -> Result<()> {
        let mut changed = false;
        let mut duplicates = HashSet::new();
        let mut coverage = HashMap::new();
        let mut local = self.local_id;
        // 暂存事务不获取主库写锁. 即使其他程序占用主库, 采样也能继续累积.
        let tx = self.db.transaction()?;
        {
            let mut old = tx.prepare_cached(&format!(
                "SELECT {FIELDS} FROM pending.checkpoints WHERE counter=?1
                UNION ALL SELECT {FIELDS} FROM main.checkpoints WHERE counter=?1 LIMIT 1"
            ))?;
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO pending.checkpoints VALUES(?,?,?,?,?,?,?,?,?)",
            )?;
            for (name, cp) in &batch.checkpoints {
                ensure!(
                    *name == cp.counter
                        && (valid_counter(name) || wan::checkpoint(name).is_some())
                        && cp.mono_ms >= 0,
                    "Invalid checkpoint"
                );
                for (s, n) in [
                    (&cp.counter, 40),
                    (&cp.boot_id, 37),
                    (&cp.generation, 37),
                    (&cp.timezone, 128),
                ] {
                    ensure!(
                        !s.is_empty() && s.len() < n && !s.contains('\0'),
                        "Invalid checkpoint field"
                    );
                }
                if let Some(row) = old.query([name])?.next()? {
                    let mut prev = checkpoint(row)?;
                    if prev == *cp {
                        duplicates.insert(name);
                        continue;
                    }
                    prev.wall_ms = 0;
                    ensure!(
                        prev.boot_id != cp.boot_id || cp.mono_ms > prev.mono_ms || prev == *cp,
                        "Sample checkpoint is older than the current baseline"
                    );
                }
                insert.execute(params![
                    name,
                    cp.handle.to_string(),
                    cp.bytes.to_string(),
                    cp.packets.to_string(),
                    cp.boot_id,
                    cp.generation,
                    cp.timezone,
                    cp.wall_ms,
                    cp.mono_ms
                ])?;
                changed = true;
            }
            let mut detail = tx.prepare_cached(&format!(
                "INSERT INTO pending.usage_30min VALUES(?,?,?,?,?,?,?,?) {DETAIL}{COVERAGE}"
            ))?;
            let mut daily = tx.prepare_cached(&format!(
                "INSERT INTO pending.usage_daily VALUES(?,?,?,?,?,?) {DAILY}"
            ))?;
            for row in &batch.rows {
                ensure!(
                    batch.checkpoints.contains_key(&row.counter)
                        && row.coverage_ms >= 0
                        && !row.timezone.is_empty()
                        && row.timezone.len() < 128
                        && !row.timezone.contains('\0'),
                    "Invalid detailed history row"
                );
                runtime::date(&row.day)?;
                if duplicates.contains(&row.counter) {
                    continue;
                }
                let mut counter = row.counter.clone();
                let mut ms = row.coverage_ms;
                let mut shared = false;
                if let Some((_, total)) = wan::checkpoint(&row.counter) {
                    counter = total.to_owned();
                    shared = true;
                } else if let Some((id, dir)) = device_counter(&row.counter) {
                    if let Some(owner) = self.owners.get(id) {
                        counter = format!("d_{owner}_{dir}");
                    }
                    shared = !self.owners.is_empty()
                        && (counter != row.counter || self.labels.contains_key(id));
                }
                if shared {
                    // 多 WAN 或归并到同一 UUID 的计数器可覆盖同一时段, 字节相加, 时长只计一次.
                    let prev = coverage
                        .entry((counter.clone(), row.bucket_start, &row.day, &row.timezone))
                        .or_insert(0);
                    ms = (ms - *prev).max(0);
                    *prev = (*prev).max(row.coverage_ms);
                }
                detail.execute(params![
                    counter,
                    row.bucket_start,
                    row.day,
                    row.timezone,
                    row.bytes,
                    row.packets,
                    row.flags,
                    ms
                ])?;
                daily.execute(params![
                    counter,
                    row.day,
                    row.timezone,
                    row.bytes,
                    row.packets,
                    row.flags
                ])?;
            }
            let mut device = tx.prepare_cached(&format!(
                "INSERT INTO pending.devices VALUES(?,?,?,?,?) {DEVICE}"
            ))?;
            let mut seen_local = false;
            for d in inventory.devices.values() {
                if d.local {
                    ensure!(!seen_local, "Multiple local devices");
                    local = Some(local_identity(d)?);
                    seen_local = true;
                }
                device.execute(params![
                    d.id,
                    d.mac,
                    d.hostname,
                    batch.sample_wall_ms,
                    d.label
                ])?;
                changed = true;
            }
            let mut event = tx.prepare_cached(
                "INSERT OR IGNORE INTO pending.events(wall_ms,kind,counter,detail) VALUES(?,?,?,?)",
            )?;
            for e in &batch.events {
                let kind = serde_json::to_value(&e.kind)?;
                event.execute(params![
                    e.wall_ms,
                    kind.as_str().context("Invalid event")?,
                    e.counter,
                    e.detail
                ])?;
                changed = true;
            }
        }
        tx.commit()?;
        self.local_id = local;
        self.dirty |= changed;
        Ok(())
    }
    pub fn flush(&mut self, now: i64, prune: bool) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for name in &self.retired_links {
            tx.execute("DELETE FROM main.checkpoints WHERE counter=?", [name])?;
        }
        tx.execute_batch(&format!("
            INSERT INTO main.usage_daily SELECT * FROM pending.usage_daily WHERE 1 {DAILY};
            INSERT INTO main.usage_30min SELECT * FROM pending.usage_30min WHERE 1 {DETAIL}{COVERAGE};
            INSERT OR REPLACE INTO main.checkpoints SELECT * FROM pending.checkpoints;
            INSERT INTO main.devices SELECT * FROM pending.devices WHERE 1 {DEVICE};
            INSERT OR IGNORE INTO main.events(wall_ms,kind,counter,detail)
                SELECT wall_ms,kind,counter,detail FROM pending.events ORDER BY id;"))?;
        if prune && self.months != 0 {
            let cutoff = runtime::date(&runtime::day(now)?)?
                .with_day(1)
                .and_then(|d| d.checked_sub_months(Months::new(self.months - 1)))
                .context("Invalid retention cutoff")?;
            let stamp = runtime::midnight(cutoff)?
                .checked_mul(1000)
                .context("Invalid retention timestamp")?;
            tx.execute(
                "DELETE FROM main.usage_30min WHERE day<?",
                [cutoff.to_string()],
            )?;
            tx.execute(
                "DELETE FROM main.usage_daily WHERE day<?",
                [cutoff.to_string()],
            )?;
            tx.execute("DELETE FROM main.events WHERE wall_ms<?", [stamp])?;
            tx.execute(
                "DELETE FROM main.devices WHERE last_seen_ms < ? AND id !=
                printf('%012x',coalesce((SELECT value FROM metadata WHERE key='local_device_id'),0))
                AND id != ? AND NOT EXISTS (SELECT 1 FROM main.usage_daily
                WHERE counter IN ('d_'||devices.id||'_up','d_'||devices.id||'_down'))",
                params![stamp, format!("{:012x}", self.local_id.unwrap_or(0))],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO main.metadata VALUES('last_commit_ms',?)",
            [now],
        )?;
        if let Some(id) = self.local_id {
            tx.execute(
                "INSERT OR REPLACE INTO main.metadata VALUES('local_device_id',?)",
                [id],
            )?;
        }
        // 清空暂存和推进持久检查点同属该事务, COMMIT 失败后仍能原样重试.
        tx.execute_batch("DELETE FROM pending.usage_30min; DELETE FROM pending.usage_daily;
            DELETE FROM pending.checkpoints; DELETE FROM pending.devices; DELETE FROM pending.events;")?;
        tx.commit()?;
        self.dirty = false;
        self.last_commit_ms = now;
        self.month_cache = None;
        self.local_id = None;
        self.retired_links.clear();
        Ok(())
    }
}

fn adopt(db: &Connection, schema: &str, mac: &str, owner: &str, label: &str) -> Result<()> {
    // 只归并旧物理设备的用量与展示信息, 不移动原内核检查点和已有 UUID 的账本.
    for dir in ["up", "down"] {
        let source = format!("d_{mac}_{dir}");
        let target = format!("d_{owner}_{dir}");
        db.execute(
            &format!(
                "INSERT INTO {schema}.usage_daily SELECT ?,day,timezone,bytes,packets,flags
            FROM {schema}.usage_daily WHERE counter=? {DAILY}"
            ),
            [&target, &source],
        )?;
        db.execute(&format!("INSERT INTO {schema}.usage_30min SELECT ?,bucket_start,day,timezone,bytes,packets,flags,coverage_ms
            FROM {schema}.usage_30min WHERE counter=? {DETAIL}, coverage_ms=max(usage_30min.coverage_ms,excluded.coverage_ms)"),
            [&target,&source])?;
        for table in ["usage_daily", "usage_30min"] {
            db.execute(
                &format!("DELETE FROM {schema}.{table} WHERE counter=?"),
                [&source],
            )?;
        }
    }
    db.execute(&format!("INSERT INTO {schema}.devices SELECT ?,mac,hostname,last_seen_ms,? FROM {schema}.devices
            WHERE id=? {DEVICE} WHERE excluded.last_seen_ms>devices.last_seen_ms"),[owner,label,mac])?;
    db.execute(&format!("DELETE FROM {schema}.devices WHERE id=?"), [mac])?;
    Ok(())
}

#[cfg(test)]
mod tests;
