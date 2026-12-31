use super::*;
use traffic_accounting::{Detail, Event, EventKind};

struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("traffic-test-{}", runtime::uuid().unwrap()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> std::path::PathBuf {
        self.0.join("traffic.db")
    }
    fn open(&self, months: u32) -> Store {
        Store::open(&self.file(), months, "UTC0").unwrap()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn batch(name: &str, n: i64, bytes: u64, ms: i64) -> Batch {
    let mut checkpoints = IndexMap::new();
    let wall = 1793836800000 + n;
    checkpoints.insert(
        name.into(),
        Checkpoint {
            counter: name.into(),
            bytes,
            packets: 1,
            handle: u64::MAX,
            boot_id: "01234567-1234-1234-1234-123456789abc".into(),
            generation: "01234567-1234-1234-1234-123456789abd".into(),
            wall_ms: wall,
            mono_ms: n,
            timezone: "UTC0".into(),
        },
    );
    let row = Detail {
        counter: name.into(),
        day: "2026-11-05".into(),
        timezone: "UTC0".into(),
        bucket_start: 1793836800,
        bytes,
        packets: 1,
        flags: 1,
        coverage_ms: ms,
    };
    Batch {
        rows: vec![row],
        checkpoints,
        events: vec![],
        inventory: None,
        sample_wall_ms: wall,
    }
}

fn rows(path: &Path) -> Vec<Value> {
    query(path, "30min", "2026-11-01", "2026-12-31", None, 100, true).unwrap()["rows"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn checkpoint_and_usage_advance_together() {
    let tmp = Scratch::new();
    let mut db = tmp.open(0);
    let mut data = batch("total_up", 1, 100, 1000);
    data.checkpoints["total_up"].bytes = u64::MAX;
    data.checkpoints["total_up"].packets = u64::MAX;
    for _ in 0..2 {
        db.stage(&data, &Inventory::default()).unwrap();
    }
    assert_eq!(
        db.month_usage("2026-11-05").unwrap()["counters"]["total_up"],
        "100"
    );
    assert!(db.checkpoints().unwrap().is_empty());
    assert!(rows(&tmp.file()).is_empty());
    db.flush(data.sample_wall_ms, true).unwrap();
    db.stage(&data, &Inventory::default()).unwrap();
    assert!(!db.dirty);
    assert_eq!(rows(&tmp.file())[0]["bytes"], "100");
    let saved = tmp.open(0).checkpoints().unwrap();
    assert_eq!(saved, data.checkpoints);
    let stale = batch("total_up", 0, 10, 1000);
    assert!(db.stage(&stale, &Inventory::default()).is_err());
    assert!(!db.dirty);
}

#[test]
fn wan_totals_merge_once_per_interval_and_forget_only_deselected_links() {
    let tmp = Scratch::new();
    let mut db = tmp.open(0);
    let mut data = batch("wan_up:eth0", 1, 111, 5000);
    for (key, n) in [
        ("wan_up:pppoe-wan", 222),
        ("lan_up", 444),
        ("total_up", 555),
    ] {
        let other = batch(key, 1, n, 5000);
        data.checkpoints.extend(other.checkpoints);
        data.rows.extend(other.rows);
    }
    let inv = Inventory::default();
    db.stage(&data, &inv).unwrap();
    db.stage(&data, &inv).unwrap();
    let pending = db.month_usage("2026-11-05").unwrap();
    assert_eq!(
        pending["counters"],
        json!({"wan_up":"333", "lan_up":"444", "total_up":"555"})
    );
    db.flush(data.sample_wall_ms, false).unwrap();
    let detail = rows(&tmp.file());
    assert_eq!(detail.len(), 3);
    let wan = detail.iter().find(|r| r["counter"] == "wan_up").unwrap();
    assert_eq!(wan["bytes"], "333");
    assert_eq!(wan["coverage_ms"], 5000);
    drop(db);
    let mut db = tmp.open(0);
    let cp = db.resume(&["eth0".into()]).unwrap();
    assert!(cp.contains_key("wan_up:eth0"));
    assert!(!cp.contains_key("wan_up:pppoe-wan"));
    assert!(db.checkpoints().unwrap().contains_key("wan_up:pppoe-wan"));
    let mut next = batch("wan_up:eth0", 2, 1, 5000);
    next.checkpoints["wan_up:eth0"].bytes = 112;
    db.stage(&next, &inv).unwrap();
    db.flush(data.sample_wall_ms + 1, false).unwrap();
    let saved = tmp.open(0).checkpoints().unwrap();
    assert!(!saved.contains_key("wan_up:pppoe-wan"));
    assert_eq!(saved["wan_up:eth0"].bytes, 112);
    assert_eq!(
        db.month_usage("2026-11-05").unwrap()["counters"]["wan_up"],
        "334"
    );
}

#[test]
fn failed_flush_preserves_the_entire_pending_transaction() {
    let tmp = Scratch::new();
    let mut db = tmp.open(0);
    let mut data = batch("total_up", 1, 17, 1000);
    data.events.push(Event {
        wall_ms: data.sample_wall_ms,
        counter: "total_up".into(),
        kind: EventKind::TimeUncertain,
        detail: "gap".into(),
    });
    db.stage(&data, &Inventory::default()).unwrap();
    // 在写入明细和检查点后触发错误, 验证失败不会只留下部分结果.
    db.db.execute_batch("CREATE TRIGGER fail_commit BEFORE INSERT ON metadata BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    assert!(db.flush(data.sample_wall_ms, false).is_err());
    assert!(db.dirty);
    assert!(db.checkpoints().unwrap().is_empty());
    assert!(rows(&tmp.file()).is_empty());
    assert_eq!(
        db.month_usage("2026-11-05").unwrap()["counters"]["total_up"],
        "17"
    );
    db.db.execute_batch("DROP TRIGGER fail_commit;").unwrap();
    db.flush(data.sample_wall_ms, false).unwrap();
    db.flush(data.sample_wall_ms, false).unwrap();
    assert_eq!(rows(&tmp.file())[0]["bytes"], "17");
    let saved = query(
        &tmp.file(),
        "day",
        "2026-11-05",
        "2026-11-05",
        None,
        5,
        true,
    )
    .unwrap();
    assert_eq!(saved["events"].as_array().unwrap().len(), 1);
    assert_eq!(saved["events"][0]["kind"], "time_uncertain");
}

#[test]
fn overflow_stops_a_batch_without_losing_previous_pending_values() {
    let tmp = Scratch::new();
    let mut db = tmp.open(0);
    let data = batch("total_up", 1, i64::MAX as u64, 1000);
    db.stage(&data, &Inventory::default()).unwrap();
    assert!(db
        .stage(&batch("total_up", 2, 1, 1), &Inventory::default())
        .is_err());
    assert!(db
        .stage(&batch("total_down", 2, u64::MAX, 1), &Inventory::default())
        .is_err());
    db.flush(data.sample_wall_ms, false).unwrap();
    assert_eq!(db.checkpoints().unwrap(), data.checkpoints);
    assert_eq!(rows(&tmp.file())[0]["bytes"], "9223372036854775807");
}

#[test]
fn mac_adoption_merges_usage_but_not_overlapping_coverage_or_checkpoints() {
    let tmp = Scratch::new();
    let mut db = tmp.open(0);
    let physical = "d_020000000002_up";
    let id = "11111111222243338444555555555555";
    let logical = format!("d_{id}_up");
    let saved = batch(physical, 1, 12, 500);
    db.stage(&saved, &Inventory::default()).unwrap();
    db.flush(saved.sample_wall_ms, false).unwrap();
    let pending = batch(physical, 2, 3, 100);
    db.stage(&pending, &Inventory::default()).unwrap();
    let rule = Rule {
        section: "0".into(),
        name: "设备".into(),
        id: id.into(),
        mac: "02:00:00:00:00:02".into(),
        ip: String::new(),
    };
    db.sync_rules(&[rule]).unwrap();
    let mut combined = batch(physical, 3, 5, 1000);
    let other = batch(&logical, 3, 20, 900);
    combined.checkpoints.extend(other.checkpoints);
    combined.rows.extend(other.rows);
    db.stage(&combined, &Inventory::default()).unwrap();
    db.flush(combined.sample_wall_ms, false).unwrap();
    let result = rows(&tmp.file());
    assert_eq!(result.len(), 1);
    assert_eq!(result[0]["counter"], logical);
    assert_eq!(result[0]["bytes"], "40");
    assert_eq!(result[0]["coverage_ms"], 1600);
    assert_eq!(db.checkpoints().unwrap(), combined.checkpoints);
}

#[test]
fn retention_honors_calendar_months_and_prune_guard() {
    for (value, months) in [
        ("0", 0),
        ("1y", 12),
        ("2年", 24),
        (" 6 MO ", 6),
        ("120", 120),
        ("6个月", 6),
    ] {
        assert_eq!(retention(value).unwrap(), months);
    }
    for input in ["", "0mo", "121", "11y", "03", "1.5", "30d", "-1"] {
        assert!(retention(input).is_err());
    }
    let tmp = Scratch::new();
    let mut db = tmp.open(1);
    let data = batch("total_up", 1, 19, 100);
    db.stage(&data, &Inventory::default()).unwrap();
    let month = runtime::midnight(runtime::date("2026-12-01").unwrap()).unwrap() * 1000;
    db.flush(month, false).unwrap();
    assert_eq!(rows(&tmp.file()).len(), 1);
    let next = batch("total_up", 2, 5, 100);
    db.stage(&next, &Inventory::default()).unwrap();
    db.flush(month, true).unwrap();
    assert!(rows(&tmp.file()).is_empty());
    assert_eq!(db.checkpoints().unwrap(), next.checkpoints);
}

#[test]
fn refuses_unknown_database_and_malformed_active_checkpoint() {
    let tmp = Scratch::new();
    let path = tmp.file();
    let old = Connection::open(&path).unwrap();
    old.execute_batch("CREATE TABLE unrelated (x TEXT);")
        .unwrap();
    drop(old);
    let content = std::fs::read(&path).unwrap();
    assert!(Store::open(&path, 0, "UTC0").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), content);
    let second = Scratch::new();
    let db = second.open(0);
    db.db.execute_batch("INSERT INTO checkpoints VALUES('total_up','1','18446744073709551616','1','b','g','UTC0',1,1);").unwrap();
    assert!(db.checkpoints().is_err());
}
#[test]
fn month_totals_remain_exact_across_multiple_maximum_days() {
    let tmp = Scratch::new();
    let mut db = tmp.open(0);
    for day in 1..=3 {
        db.db
            .execute(
                "INSERT INTO usage_daily VALUES('total_up',?,'UTC0',?2,?2,?3)",
                params![format!("2026-11-0{day}"), i64::MAX, 1 << day],
            )
            .unwrap();
    }
    let saved = query(
        &tmp.file(),
        "month",
        "2026-11-01",
        "2026-11-30",
        None,
        5,
        true,
    )
    .unwrap();
    let row = &saved["rows"][0];
    let total = (3 * i128::from(i64::MAX)).to_string();
    assert_eq!(row["bytes"], total);
    assert_eq!(row["packets"], total);
    assert_eq!(row["flags"], 14);
    assert_eq!(
        row["bytes"],
        db.month_usage("2026-11-30").unwrap()["counters"]["total_up"]
    );
}
