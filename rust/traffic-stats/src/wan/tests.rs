use super::*;
use traffic_accounting::{EventKind, RECOVERY};

const BOOT: &str = "11111111-1111-1111-1111-111111111111";
const OTHER: &str = "22222222-2222-2222-2222-222222222222";

fn link(index: u32, n: u64) -> Link {
    Link {
        index,
        rx_bytes: 10 * n,
        tx_bytes: 4 * n,
        rx_packets: 2 * n,
        tx_packets: n,
    }
}

fn input() -> SampleInput {
    SampleInput {
        current: Current {
            exists: true,
            owned: true,
            generation: OTHER.into(),
            counters: IndexMap::new(),
        },
        previous: IndexMap::new(),
        inventory: None,
        boot_id: BOOT.into(),
        wall_ms: 1_793_836_799_000,
        mono_ms: 10_000,
        timezone: "UTC0".into(),
        max_gap_ms: 120_000,
        resumed: false,
    }
}

fn step(input: &mut SampleInput, links: &[(&str, Link)]) -> (Sample, Value) {
    let mut measured = build_sample(input).unwrap();
    let links = if links.is_empty() {
        Err(io::Error::from(io::ErrorKind::Interrupted))
    } else {
        Ok(links
            .iter()
            .map(|&(name, link)| (name.into(), link))
            .collect())
    };
    let status = append(
        input,
        &mut measured,
        &["eth0".into(), "wan.2".into()],
        links,
    )
    .unwrap();
    input.previous.clone_from(&measured.batch.checkpoints);
    input.wall_ms += 2000;
    input.mono_ms += 2000;
    (measured, status)
}

fn bytes(s: &Sample, key: &str) -> u64 {
    s.batch
        .rows
        .iter()
        .filter(|row| checkpoint(&row.counter).unwrap().1 == key)
        .map(|row| row.bytes)
        .sum()
}

#[test]
fn rates_and_usage_survive_nft_replacement_but_not_interface_or_boot_changes() {
    let mut i = input();
    let first = step(&mut i, &[("eth0", link(1, 100)), ("wan.2", link(2, 200))]).0;
    assert!(first.batch.rows.is_empty());
    i.current.generation = BOOT.into();
    let s = step(&mut i, &[("eth0", link(1, 103)), ("wan.2", link(2, 205))]).0;
    assert_eq!(s.rates["wan_down"].bytes_per_second, Some(40.0));
    assert_eq!(s.rates["wan_up"].packets_per_second, Some(4.0));
    assert_eq!(bytes(&s, "wan_up"), 32);
    assert_eq!(bytes(&s, "wan_down"), 80);
    assert_eq!(s.batch.rows.len(), 8);
    assert!(s.batch.rows.iter().all(|row| row.coverage_ms == 1000));
    let s = step(&mut i, &[("eth0", link(3, 8000)), ("wan.2", link(2, 206))]).0;
    assert_eq!(bytes(&s, "wan_up"), 4);
    assert_eq!(s.rates["wan_up"].bytes_per_second, None);
    assert!(s
        .batch
        .events
        .iter()
        .any(|e| e.kind == EventKind::CounterReplaced));
    let s = step(&mut i, &[("eth0", link(3, 1)), ("wan.2", link(2, 207))]).0;
    assert_eq!(bytes(&s, "wan_down"), 10);
    assert!(s
        .batch
        .events
        .iter()
        .any(|e| e.kind == EventKind::CounterReset));
    i.boot_id = OTHER.into();
    let s = step(&mut i, &[("eth0", link(3, 20)), ("wan.2", link(2, 230))]).0;
    assert!(s.batch.rows.is_empty());
    assert!(s
        .batch
        .events
        .iter()
        .all(|e| e.kind == EventKind::BootChanged));
}

#[test]
fn missing_links_keep_their_checkpoints_without_double_counting_coverage() {
    let mut i = input();
    step(&mut i, &[("eth0", link(1, 1)), ("wan.2", link(2, 1))]);
    let old = i.previous.clone();
    let (_, error) = step(&mut i, &[]);
    assert_eq!(error["available"], 0);
    assert!(error["error"].is_string());
    assert_eq!(i.previous, old);
    let (s, status) = step(&mut i, &[("eth0", link(1, 3))]);
    assert_eq!(status["missing"], json!(["wan.2"]));
    assert_eq!(bytes(&s, "wan_down"), 20);
    assert!(s.batch.rows.iter().all(|r| r.flags & GAP != 0));
    let s = step(&mut i, &[("eth0", link(1, 4)), ("wan.2", link(2, 4))]).0;
    assert_eq!(bytes(&s, "wan_down"), 40);
    assert_eq!(s.rates["wan_down"].bytes_per_second, None);
    assert!(s.batch.rows.iter().all(|r| r.coverage_ms == 0));
    i.resumed = true;
    let s = step(&mut i, &[("eth0", link(1, 6)), ("wan.2", link(2, 5))]).0;
    assert_eq!(bytes(&s, "wan_down"), 30);
    assert_eq!(s.quality_flags, RECOVERY);
    assert_eq!(s.rates["wan_down"].bytes_per_second, None);
}
