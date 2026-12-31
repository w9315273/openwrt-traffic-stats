use indexmap::IndexMap;
use traffic_accounting::{
    build_sample, half_hour_at, Counter, Current, EventKind, SampleError, SampleInput, CLOCK, GAP,
    RECOVERY, TIMEZONE, UNCERTAIN,
};

const WALL: i64 = 1_793_836_800_000;
const MAX_DELTA: u64 = i64::MAX as u64;

fn input(bytes: u64, packets: u64) -> SampleInput {
    let counter = Counter {
        name: None,
        handle: u64::MAX,
        bytes,
        packets,
    };
    SampleInput {
        previous: IndexMap::new(),
        current: Current {
            exists: true,
            owned: true,
            generation: "22222222-2222-2222-2222-222222222222".into(),
            counters: [("total_up".into(), counter)].into(),
        },
        inventory: None,
        boot_id: "11111111-1111-1111-1111-111111111111".into(),
        wall_ms: WALL,
        mono_ms: 0,
        timezone: "UTC0".into(),
        max_gap_ms: 120_000,
        resumed: false,
    }
}

fn advance(input: &mut SampleInput, elapsed: i64, bytes: u64, packets: u64) {
    input.previous = build_sample(input).unwrap().batch.checkpoints;
    input.wall_ms += elapsed;
    input.mono_ms += elapsed;
    let counter = &mut input.current.counters["total_up"];
    counter.bytes += bytes;
    counter.packets += packets;
}

#[test]
fn a_new_lan_device_uses_the_active_nft_window_and_never_wan_history() {
    let mut data = input(0, 0);
    advance(&mut data, 1000, 0, 0);
    let mut baseline = data.previous["total_up"].clone();
    baseline.counter = "lan_up".into();
    baseline.wall_ms += 500;
    baseline.mono_ms += 500;
    data.previous.insert(baseline.counter.clone(), baseline);
    let device = "d_020000000005_up";
    data.current.counters.insert(
        device.into(),
        Counter {
            name: None,
            handle: 5,
            bytes: 300,
            packets: 3,
        },
    );
    let s = build_sample(&data).unwrap();
    assert_eq!(s.rates[device].bytes_per_second, Some(600.0));
    let row = s.batch.rows.iter().find(|r| r.counter == device).unwrap();
    assert_eq!((row.bytes, row.flags), (300, UNCERTAIN));
    let mut only_wan = data.previous.swap_remove("lan_up").unwrap();
    data.previous.clear();
    only_wan.counter = "wan_up:eth0".into();
    data.previous.insert(only_wan.counter.clone(), only_wan);
    let s = build_sample(&data).unwrap();
    assert_eq!(s.rates[device].bytes_per_second, None);
    assert!(s.batch.rows.is_empty());
}

#[test]
fn full_width_counters_split_across_midnight_by_cumulative_floor() {
    let mut data = input(1 << 63, 1 << 63);
    // 按运行环境的本地午夜跨日, 不修改其他并行测试共享的 TZ.
    let today = half_hour_at(WALL).unwrap().day;
    let tomorrow = (1..=50)
        .map(|n| half_hour_at(WALL + n * 1_800_000).unwrap())
        .find(|slot| slot.day != today)
        .unwrap();
    data.wall_ms = tomorrow.start * 1000 - 1001;
    advance(&mut data, 3003, MAX_DELTA, MAX_DELTA - 1);
    let sample = build_sample(&data).unwrap();
    let rows = &sample.batch.rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].day, today);
    assert_eq!(rows[1].day, tomorrow.day);
    assert_eq!(rows[0].bytes, MAX_DELTA / 3);
    assert_eq!(rows[0].packets, (MAX_DELTA - 1) / 3);
    assert_eq!(rows[0].bytes + rows[1].bytes, MAX_DELTA);
    assert_eq!(rows[0].packets + rows[1].packets, MAX_DELTA - 1);
    assert_eq!((rows[0].coverage_ms, rows[1].coverage_ms), (1001, 2002));
    assert_eq!(sample.batch.checkpoints["total_up"].bytes, u64::MAX);
    assert_eq!(data.previous["total_up"].bytes, 1 << 63);
}

#[test]
fn overflow_in_either_delta_rejects_the_batch() {
    for (bytes, packets) in [(MAX_DELTA + 1, 0), (0, u64::MAX)] {
        let mut data = input(0, 0);
        advance(&mut data, 1000, bytes, packets);
        assert_eq!(build_sample(&data).unwrap_err(), SampleError::DeltaOverflow);
        assert_eq!(data.previous["total_up"].mono_ms, 0);
    }
}

#[test]
fn deferred_traffic_survives_restart_and_is_counted_once() {
    let mut data = input(100, 10);
    advance(&mut data, 1000, 50, 3);
    data.wall_ms = 0;
    let deferred = build_sample(&data).unwrap();
    assert_eq!(deferred.deferred_counters, 1);
    assert_eq!(deferred.batch.checkpoints["total_up"].bytes, 100);
    assert_eq!(deferred.batch.checkpoints["total_up"].wall_ms, 0);
    assert!(deferred.batch.rows.is_empty());
    advance(&mut data, 1000, 20, 1);
    advance(&mut data, 1000, 30, 2);
    data.wall_ms = WALL + 3000;
    data.resumed = true;
    let recovered = build_sample(&data).unwrap();
    assert_eq!(recovered.quality_flags, RECOVERY | CLOCK | UNCERTAIN);
    assert_eq!(recovered.rates["total_up"].bytes_per_second, None);
    assert_eq!(recovered.batch.events[0].kind, EventKind::TimeUncertain);
    let row = &recovered.batch.rows[0];
    assert_eq!((row.bytes, row.packets, row.coverage_ms), (100, 6, 0));

    advance(&mut data, 2000, 7, 1);
    data.resumed = false;
    let after = build_sample(&data).unwrap();
    assert_eq!(after.quality_flags, 0);
    assert_eq!(after.rates["total_up"].bytes_per_second, Some(3.5));
    assert_eq!(after.rates["total_up"].packets_per_second, Some(0.5));
    assert_eq!(after.batch.rows.iter().map(|row| row.bytes).sum::<u64>(), 7);
}

#[test]
fn resets_take_precedence_over_deferring_a_bad_clock() {
    let mut data = input(100, 10);
    advance(&mut data, 1000, 1, 0);
    data.wall_ms = i64::MIN;
    let counter = &mut data.current.counters["total_up"];
    counter.packets = 9;
    counter.handle = 1;
    let original = data.previous["total_up"].clone();
    data.boot_id = "3".repeat(36);
    data.current.generation = "4".repeat(36);
    for kind in [
        EventKind::BootChanged,
        EventKind::GenerationChanged,
        EventKind::CounterReplaced,
        EventKind::CounterReset,
    ] {
        let result = build_sample(&data).unwrap();
        assert_eq!(result.quality_flags, UNCERTAIN | CLOCK | GAP);
        assert_eq!(result.deferred_counters, 0);
        assert!(result.batch.rows.is_empty());
        assert_eq!(result.batch.events[0].wall_ms, 0);
        assert_eq!(result.batch.events[0].kind, kind);
        match kind {
            EventKind::BootChanged => data.boot_id = original.boot_id.clone(),
            EventKind::GenerationChanged => data.current.generation = original.generation.clone(),
            _ => data.current.counters["total_up"].handle = original.handle,
        }
    }
}

#[test]
fn clock_rollback_and_timezone_change_keep_monotonic_rates() {
    let mut data = input(0, 0);
    advance(&mut data, 5000, 250, 5);
    data.wall_ms = WALL - 1;
    data.previous["total_up"].timezone = "OLD-9".into();
    let result = build_sample(&data).unwrap();
    assert_eq!(result.quality_flags, UNCERTAIN | CLOCK | TIMEZONE);
    assert_eq!(result.rates["total_up"].bytes_per_second, Some(50.0));
    assert_eq!(result.batch.rows[0].coverage_ms, 0);
    data.mono_ms = i64::MAX;
    let long_gap = build_sample(&data).unwrap();
    assert_eq!(long_gap.quality_flags, UNCERTAIN | CLOCK | TIMEZONE | GAP);
    assert_eq!(long_gap.rates["total_up"].bytes_per_second, None);
}
