//! WAN 按接口保存基线, 先计算增量再合并. 接口重建不能影响其他接口或 LAN 的连续性.
use crate::{
    netlink::{self, Link},
    nft::valid_interface,
};
use anyhow::Result;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::{collections::BTreeMap, io};
use traffic_accounting::{build_sample, Counter, Current, Sample, SampleInput, GAP};

pub const TOTALS: [&str; 2] = ["wan_up", "wan_down"];

// 检查点保留接口名, 对外只发布并持久化分桶后的 WAN 合计.
pub fn checkpoint(name: &str) -> Option<(&str, &'static str)> {
    let (total, device) = name.split_once(':')?;
    let key = TOTALS.into_iter().find(|key| *key == total)?;
    valid_interface(device).then_some((device, key))
}

pub fn collect(input: &SampleInput, measured: &mut Sample, names: &[String]) -> Result<Value> {
    append(input, measured, names, netlink::links(names))
}

fn append(
    input: &SampleInput,
    measured: &mut Sample,
    names: &[String],
    links: io::Result<BTreeMap<String, Link>>,
) -> Result<Value> {
    let error = links.as_ref().err().map(ToString::to_string);
    let links = links.unwrap_or_default();
    let mut missing = Vec::new();
    let mut previous = IndexMap::new();
    let mut counters = IndexMap::new();
    for device in names {
        let link = links.get(device);
        if link.is_none() {
            missing.push(device);
        }
        for key in TOTALS {
            let name = format!("{key}:{device}");
            let old = input.previous.get(&name);
            let Some(link) = link else {
                // 接口短暂不可读时保留原基线. 恢复后由 ifindex 和单调计数判断是否需要重建基线.
                if let Some(cp) = old {
                    measured.batch.checkpoints.insert(name, cp.clone());
                }
                continue;
            };
            if let Some(cp) = old {
                previous.insert(name.clone(), cp.clone());
            }
            let (bytes, packets) = if key == "wan_up" {
                (link.tx_bytes, link.tx_packets)
            } else {
                (link.rx_bytes, link.rx_packets)
            };
            counters.insert(
                name,
                Counter {
                    name: None,
                    handle: u64::from(link.index),
                    bytes,
                    packets,
                },
            );
        }
    }
    // 接口与 nft 表的寿命不同. 重建统计表不应该丢失 WAN 增量.
    let source = SampleInput {
        current: Current {
            exists: true,
            owned: true,
            generation: input.boot_id.clone(),
            counters,
        },
        previous,
        inventory: None,
        boot_id: input.boot_id.clone(),
        wall_ms: input.wall_ms,
        mono_ms: input.mono_ms,
        timezone: input.timezone.clone(),
        max_gap_ms: input.max_gap_ms,
        resumed: input.resumed,
    };
    let mut sample = build_sample(&source)?;
    // 一个接口短暂消失后, 补回的字节跨越了其他接口已入账的时段.
    // 计数保留, 但不能重复增加覆盖时长或把不同窗口的平均速率相加.
    let start = source.previous.first().map(|(_, cp)| cp.mono_ms);
    let complete = missing.is_empty()
        && source.previous.len() == source.current.counters.len()
        && source.previous.values().all(|cp| Some(cp.mono_ms) == start)
        && sample.quality_flags & GAP == 0;
    if !complete {
        for row in &mut sample.batch.rows {
            row.coverage_ms = 0;
            row.flags |= GAP;
        }
    }
    for key in TOTALS {
        for device in names {
            if let Some(rate) = sample.rates.get(&format!("{key}:{device}")) {
                let total = measured.rates.entry(key.to_owned()).or_default();
                if !complete {
                    continue;
                }
                if let Some(bytes) = rate.bytes_per_second {
                    *total.bytes_per_second.get_or_insert(0.0) += bytes;
                }
                if let Some(packets) = rate.packets_per_second {
                    *total.packets_per_second.get_or_insert(0.0) += packets;
                }
            }
        }
    }
    measured.quality_flags |= sample.quality_flags;
    measured.deferred_counters += sample.deferred_counters;
    measured.batch.events.extend(sample.batch.events);
    measured.batch.checkpoints.extend(sample.batch.checkpoints);
    measured.batch.rows.extend(sample.batch.rows);
    Ok(json!({"missing":missing,"error":error,"available":links.len()}))
}

#[cfg(test)]
mod tests;
