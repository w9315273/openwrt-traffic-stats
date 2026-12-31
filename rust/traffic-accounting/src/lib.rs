//! 从两次内核计数快照生成可暂存的流量明细和新检查点.
//! 调用方须按 timezone 配置进程的 TZ, 并且只在暂存成功后采用返回的检查点.

mod bucket;
mod model;

pub use bucket::{bucket_at, half_hour_at, Bucket};
pub use model::*;

use indexmap::IndexMap;
use std::collections::{hash_map::Entry, HashMap};

pub const UNCERTAIN: u8 = 1;
pub const CLOCK: u8 = 2;
pub const GAP: u8 = 4;
pub const TIMEZONE: u8 = 8;
pub const RECOVERY: u8 = 16;
const CLOCK_TOLERANCE_MS: u64 = 2000;
const MAX_SPLIT_MS: u64 = 86_400_000;

#[must_use]
pub fn wall_valid(wall_ms: i64) -> bool {
    (1_577_836_800_000..253_402_300_800_000).contains(&wall_ms)
}

fn device_counter(name: &str) -> Option<(&str, &str)> {
    let (id, direction) = name.strip_prefix("d_")?.split_once('_')?;
    if !matches!(id.len(), 12 | 32)
        || !id
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
    {
        return None;
    }
    match direction {
        "up" => Some((id, "total_up")),
        "down" => Some((id, "total_down")),
        _ => None,
    }
}

impl SampleInput {
    fn checkpoint(&self, name: &str, counter: &Counter) -> Checkpoint {
        Checkpoint {
            counter: name.to_owned(),
            handle: counter.handle,
            bytes: counter.bytes,
            packets: counter.packets,
            boot_id: self.boot_id.clone(),
            generation: self.current.generation.clone(),
            timezone: self.timezone.clone(),
            wall_ms: self.wall_ms,
            mono_ms: self.mono_ms,
        }
    }

    // 新设备与 LAN 计数器共用 nft 代次. 升级时仅旧表有 total_* 基线, 不能借用 WAN 接口的采样时间.
    fn new_account(&self, next: &Checkpoint, total: &str) -> Option<Checkpoint> {
        let lan = if total == "total_up" {
            "lan_up"
        } else {
            "lan_down"
        };
        let base = self
            .previous
            .get(lan)
            .or_else(|| self.previous.get(total))?;
        if (next.bytes == 0 && next.packets == 0)
            || base.boot_id != next.boot_id
            || base.generation != next.generation
        {
            return None;
        }
        Some(Checkpoint {
            counter: next.counter.clone(),
            handle: next.handle,
            bytes: 0,
            packets: 0,
            ..base.clone()
        })
    }

    // 墙上时钟回拨时不能分摊历史, 但正常的单调时钟仍能提供瞬时速率.
    fn timing(&self, old: &Checkpoint, created: bool) -> (u8, Option<u64>) {
        let max_gap = self.max_gap_ms.min(MAX_SPLIT_MS);
        let elapsed = if old.mono_ms >= 0 && self.mono_ms > old.mono_ms {
            self.mono_ms.abs_diff(old.mono_ms)
        } else {
            0
        };
        let previous_valid = wall_valid(old.wall_ms);
        let span = if previous_valid && self.wall_ms > old.wall_ms {
            self.wall_ms.abs_diff(old.wall_ms)
        } else {
            0
        };
        let mut flags = if self.resumed { RECOVERY } else { 0 };
        if created {
            flags |= UNCERTAIN;
        }
        if elapsed == 0 || span == 0 || span.abs_diff(elapsed) > CLOCK_TOLERANCE_MS {
            flags |= UNCERTAIN | CLOCK;
        }
        if elapsed > max_gap || span > max_gap {
            flags |= UNCERTAIN | GAP;
        }
        if old.timezone != self.timezone {
            flags |= UNCERTAIN | TIMEZONE;
        }
        let rate_valid = elapsed != 0 && previous_valid && !self.resumed && elapsed <= max_gap;
        (flags, rate_valid.then_some(elapsed))
    }
}

// 仅速率转浮点, 转换和乘除顺序与 Python 相同. 明细和检查点保留完整整数精度.
#[allow(clippy::cast_precision_loss)]
fn per_second(count: u64, elapsed: u64) -> f64 {
    count as f64 * 1000.0 / elapsed as f64
}

fn reset_kind(old: &Checkpoint, next: &Checkpoint) -> Option<EventKind> {
    if old.boot_id != next.boot_id {
        Some(EventKind::BootChanged)
    } else if old.generation != next.generation {
        Some(EventKind::GenerationChanged)
    } else if old.handle != next.handle {
        Some(EventKind::CounterReplaced)
    } else if next.bytes < old.bytes || next.packets < old.packets {
        Some(EventKind::CounterReset)
    } else {
        None
    }
}

impl Batch {
    fn event(&mut self, name: &str, kind: EventKind, old_wall: i64, wall: i64) {
        self.events.push(Event {
            wall_ms: self.sample_wall_ms,
            kind,
            counter: name.to_owned(),
            detail: format!("previous_wall_ms={old_wall}; current_wall_ms={wall}"),
        });
    }
}

// 同一采样批次内大多数计数器共享时间边界, 避免重复查询本地时间.
#[derive(Default)]
struct Slots(HashMap<i64, Bucket>);

impl Slots {
    fn at(&mut self, when: i64) -> Result<&Bucket, SampleError> {
        Ok(match self.0.entry(when) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(half_hour_at(when)?),
        })
    }
}

// 对累计份额取整再求差, 最后一桶恰好补齐余数. 乘积可超过 64 位.
fn cumulative(total: u64, through: u64, span: u64) -> Result<u64, SampleError> {
    let product = u128::from(total) * u128::from(through);
    u64::try_from(product / u128::from(span)).map_err(|_| SampleError::DeltaOverflow)
}

fn add_details(
    rows: &mut Vec<Detail>,
    slots: &mut Slots,
    start: i64,
    next: &Checkpoint,
    bytes: u64,
    packets: u64,
    flags: u8,
) -> Result<(), SampleError> {
    let mut add = |slot: &Bucket, bytes, packets, coverage_ms| {
        rows.push(Detail {
            counter: next.counter.clone(),
            bucket_start: slot.start,
            day: slot.day.clone(),
            timezone: next.timezone.clone(),
            bytes,
            packets,
            flags,
            coverage_ms,
        });
    };
    if flags & UNCERTAIN != 0 {
        add(slots.at(next.wall_ms)?, bytes, packets, 0);
        return Ok(());
    }
    let span = next.wall_ms.abs_diff(start);
    let (mut cursor, mut used_bytes, mut used_packets) = (start, 0, 0);
    while cursor < next.wall_ms {
        let slot = slots.at(cursor)?;
        let end = slot.end_ms.min(next.wall_ms);
        if end <= cursor {
            return Err(SampleError::LocalTime);
        }
        let through = end.abs_diff(start);
        let through_bytes = cumulative(bytes, through, span)?;
        let through_packets = cumulative(packets, through, span)?;
        add(
            slot,
            through_bytes - used_bytes,
            through_packets - used_packets,
            end - cursor,
        );
        used_bytes = through_bytes;
        used_packets = through_packets;
        cursor = end;
    }
    Ok(())
}

/// 计算单次采样. 不改动上次快照, 也不读写内核或数据库.
///
/// # Errors
/// 输入非法, 单次增量超过有符号 64 位上限或无法确定分桶时拒绝整个批次.
pub fn build_sample(input: &SampleInput) -> Result<Sample, SampleError> {
    input.validate()?;
    let wall = input.wall_ms;
    let clock_valid = wall_valid(wall);
    let count = input.current.counters.len();
    let mut result = Sample {
        clock_valid,
        quality_flags: if clock_valid { 0 } else { UNCERTAIN | CLOCK },
        deferred_counters: 0,
        rates: IndexMap::with_capacity(count),
        batch: Batch {
            rows: Vec::with_capacity(count),
            checkpoints: IndexMap::with_capacity(count),
            events: Vec::new(),
            inventory: input.inventory.clone(),
            sample_wall_ms: if clock_valid { wall } else { 0 },
        },
    };
    let batch = &mut result.batch;
    let mut slots = Slots::default();
    for (name, counter) in &input.current.counters {
        let rate = result.rates.entry(name.clone()).or_default();
        let next = batch
            .checkpoints
            .entry(name.clone())
            .or_insert_with(|| input.checkpoint(name, counter));
        let device = device_counter(name);
        let previous = input.previous.get(name);
        let created = device
            .filter(|_| previous.is_none())
            .and_then(|(_, total)| input.new_account(next, total));
        let Some(old) = previous.or(created.as_ref()) else {
            batch.event(name, EventKind::InitialBaseline, 0, wall);
            continue;
        };
        if let Some(kind) = reset_kind(old, next) {
            result.quality_flags |= UNCERTAIN | GAP;
            batch.event(name, kind, old.wall_ms, wall);
            continue;
        }
        if !clock_valid {
            // 不能分配到历史时间的增量留在内核中, 校时后再从旧值补记.
            *next = Checkpoint {
                wall_ms: 0,
                ..old.clone()
            };
            result.deferred_counters += 1;
            continue;
        }

        let bytes = next.bytes - old.bytes;
        let packets = next.packets - old.packets;
        if bytes > i64::MAX as u64 || packets > i64::MAX as u64 {
            return Err(SampleError::DeltaOverflow);
        }
        let (flags, rate_ms) = input.timing(old, created.is_some());
        result.quality_flags |= flags;
        if let Some(ms) = rate_ms {
            rate.bytes_per_second = Some(per_second(bytes, ms));
            rate.packets_per_second = Some(per_second(packets, ms));
        }
        if let (Some((id, _)), Some(online)) = (device, &input.inventory) {
            if !online.contains(id) && bytes == 0 && packets == 0 {
                continue;
            }
        }
        add_details(
            &mut batch.rows,
            &mut slots,
            old.wall_ms,
            next,
            bytes,
            packets,
            flags,
        )?;
        if flags & UNCERTAIN != 0 && (bytes != 0 || packets != 0 || wall != old.wall_ms) {
            batch.event(name, EventKind::TimeUncertain, old.wall_ms, wall);
        }
    }
    Ok(result)
}
