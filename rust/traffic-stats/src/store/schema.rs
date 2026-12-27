use crate::runtime;
use anyhow::{ensure, Result};
use rusqlite::{
    functions::{Aggregate, Context, FunctionFlags},
    Connection, OpenFlags, OptionalExtension, TransactionBehavior,
};
use std::{path::Path, time::Duration};

const APP_ID: i64 = 1414747219;
const VERSION: i64 = 4;
const DETAIL: &str = "(counter TEXT NOT NULL, bucket_start INTEGER NOT NULL, day TEXT NOT NULL,
    timezone TEXT NOT NULL, bytes INTEGER NOT NULL CHECK(typeof(bytes)='integer' AND bytes>=0),
    packets INTEGER NOT NULL CHECK(typeof(packets)='integer' AND packets>=0),
    flags INTEGER NOT NULL, coverage_ms INTEGER NOT NULL CHECK(coverage_ms>=0),
    PRIMARY KEY(counter,bucket_start,day,timezone))";

fn create(db: &Connection, schema: &str) -> Result<()> {
    // 完整计数器按十进制字符串保存, 保留 u64 的最高位. 历史增量使用 SQLite 的有符号整数.
    db.execute_batch(&format!("
        CREATE TABLE {schema}.usage_30min {DETAIL};
        CREATE TABLE {schema}.checkpoints (
            counter TEXT PRIMARY KEY, handle TEXT NOT NULL, bytes TEXT NOT NULL, packets TEXT NOT NULL,
            boot_id TEXT NOT NULL, generation TEXT NOT NULL, timezone TEXT NOT NULL,
            wall_ms INTEGER NOT NULL, mono_ms INTEGER NOT NULL);
        CREATE TABLE {schema}.usage_daily (
            counter TEXT NOT NULL, day TEXT NOT NULL, timezone TEXT NOT NULL,
            bytes INTEGER NOT NULL CHECK(typeof(bytes)='integer' AND bytes>=0),
            packets INTEGER NOT NULL CHECK(typeof(packets)='integer' AND packets>=0),
            flags INTEGER NOT NULL, PRIMARY KEY(counter,day,timezone));
        CREATE TABLE {schema}.devices (
            id TEXT PRIMARY KEY, mac TEXT NOT NULL, hostname TEXT NOT NULL,
            last_seen_ms INTEGER NOT NULL, label TEXT NOT NULL DEFAULT '');
        CREATE TABLE {schema}.events (
            id INTEGER PRIMARY KEY, wall_ms INTEGER NOT NULL, kind TEXT NOT NULL, counter TEXT NOT NULL,
            detail TEXT NOT NULL, UNIQUE(wall_ms,kind,counter,detail));"))?;
    Ok(())
}

struct Flags;
impl Aggregate<i64, i64> for Flags {
    fn init(&self, _: &mut Context<'_>) -> rusqlite::Result<i64> {
        Ok(0)
    }
    fn step(&self, ctx: &mut Context<'_>, value: &mut i64) -> rusqlite::Result<()> {
        *value |= ctx.get::<i64>(0)?;
        Ok(())
    }
    fn finalize(&self, _: &mut Context<'_>, value: Option<i64>) -> rusqlite::Result<i64> {
        Ok(value.unwrap_or(0))
    }
}

fn migrate(db: &Connection, version: i64, zone: &str) -> Result<()> {
    if version < 3 {
        db.execute_batch(&format!("CREATE TABLE usage_30min {DETAIL};"))?;
        if version == 2 {
            // 旧 10 分钟明细必须按每行保存的时区重分桶, 失败时同整个迁移一起回滚.
            db.create_scalar_function(
                "half_hour",
                2,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
                |ctx| {
                    let stamp: i64 = ctx.get(0)?;
                    let timezone: String = ctx.get(1)?;
                    let bucket = (|| -> Result<i64> {
                        if std::env::var("TZ").as_deref() != Ok(timezone.as_str()) {
                            runtime::set_timezone(&timezone)?;
                        }
                        let ms = stamp
                            .checked_mul(1000)
                            .ok_or_else(|| anyhow::anyhow!("History timestamp overflow"))?;
                        Ok(traffic_accounting::half_hour_at(ms)?.start)
                    })();
                    bucket.map_err(|e| rusqlite::Error::UserFunctionError(e.into_boxed_dyn_error()))
                },
            )?;
            let result = db.execute_batch(
                "INSERT INTO usage_30min
                SELECT counter,half_hour(bucket_start,timezone),day,timezone,
                    sum(bytes),sum(packets),flags_or(flags),sum(coverage_ms)
                FROM usage_10min GROUP BY counter,half_hour(bucket_start,timezone),day,timezone;
                DROP TABLE usage_10min;",
            );
            runtime::set_timezone(zone)?;
            db.remove_function("half_hour", 2)?;
            result?;
        }
        db.execute_batch(
            "DROP TABLE usage_hourly;
            CREATE INDEX detail_day ON usage_30min(day);
            CREATE INDEX detail_start ON usage_30min(bucket_start);",
        )?;
    }
    db.execute_batch("ALTER TABLE devices ADD COLUMN label TEXT NOT NULL DEFAULT '';")?;
    Ok(())
}

fn open(path: &Path, write: bool) -> Result<(Connection, i64)> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    ensure!(
        !path.as_os_str().is_empty() && path != Path::new(":memory:"),
        "Invalid database path"
    );
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(1))?;
    db.execute_batch("PRAGMA trusted_schema=OFF;")?;
    db.create_aggregate_function("flags_or", 1, FunctionFlags::SQLITE_UTF8, Flags)?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let app: i64 = db.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let empty = write
        && app == 0
        && version == 0
        && db.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })? == 0;
    ensure!(
        empty || ((1..=VERSION).contains(&version) && app == APP_ID),
        "Unsupported or unrelated database schema"
    );
    Ok((db, version))
}

pub fn readonly(path: &Path) -> Result<(Connection, i64)> {
    open(path, false)
}

pub fn writer(path: &Path, zone: &str) -> Result<Connection> {
    let (mut db, version) = open(path, true)?;
    if version < VERSION {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if version == 0 {
            create(&tx, "main")?;
            tx.execute_batch(
                "CREATE TABLE metadata (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
                CREATE INDEX daily_day ON usage_daily(day);
                CREATE INDEX event_time ON events(wall_ms);
                CREATE INDEX detail_day ON usage_30min(day);
                CREATE INDEX detail_start ON usage_30min(bucket_start);",
            )?;
            tx.pragma_update(None, "application_id", APP_ID)?;
        } else {
            migrate(&tx, version, zone)?;
        }
        tx.pragma_update(None, "user_version", VERSION)?;
        tx.commit()?;
    }
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
                      ATTACH DATABASE ':memory:' AS pending;",
    )?;
    create(&db, "pending")?;
    Ok(db)
}

pub fn metadata(db: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row("SELECT value FROM main.metadata WHERE key=?", [key], |r| {
            r.get(0)
        })
        .optional()?)
}
