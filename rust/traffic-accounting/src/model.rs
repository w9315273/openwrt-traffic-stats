use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

#[derive(Debug, Deserialize)]
pub struct SampleInput {
    pub previous: IndexMap<String, Checkpoint>,
    pub current: Current,
    /// 只需设备 ID. None 表示没有清单, 空集合表示设备均离线.
    pub inventory: Option<IndexSet<String>>,
    pub boot_id: String,
    pub wall_ms: i64,
    pub mono_ms: i64,
    pub timezone: String,
    pub max_gap_ms: u64,
    pub resumed: bool,
}

#[derive(Debug, Deserialize)]
pub struct Current {
    pub exists: bool,
    pub owned: bool,
    pub generation: String,
    // 明细和事件必须遵循内核计数器的遍历顺序.
    pub counters: IndexMap<String, Counter>,
}

#[derive(Debug, Deserialize)]
pub struct Counter {
    #[serde(default, deserialize_with = "deserialize_name")]
    pub name: Option<String>,
    pub handle: u64,
    pub bytes: u64,
    pub packets: u64,
}

// 省略 name 时可以沿用映射的键, 显式提供的 name 必须是字符串, 不能为 null.
fn deserialize_name<'de, D: Deserializer<'de>>(field: D) -> Result<Option<String>, D::Error> {
    String::deserialize(field).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Checkpoint {
    pub counter: String,
    pub handle: u64,
    pub bytes: u64,
    pub packets: u64,
    pub boot_id: String,
    pub generation: String,
    pub timezone: String,
    pub wall_ms: i64,
    pub mono_ms: i64,
}

#[derive(Debug, Serialize)]
pub struct Sample {
    pub batch: Batch,
    pub rates: IndexMap<String, Rate>,
    pub clock_valid: bool,
    pub quality_flags: u8,
    pub deferred_counters: usize,
}

#[derive(Debug, Serialize)]
pub struct Batch {
    pub rows: Vec<Detail>,
    pub checkpoints: IndexMap<String, Checkpoint>,
    pub events: Vec<Event>,
    pub inventory: Option<IndexSet<String>>,
    pub sample_wall_ms: i64,
}

#[derive(Debug, Serialize)]
pub struct Detail {
    pub counter: String,
    pub bucket_start: i64,
    pub day: String,
    pub timezone: String,
    pub bytes: u64,
    pub packets: u64,
    pub flags: u8,
    pub coverage_ms: i64,
}

#[derive(Debug, Serialize)]
pub struct Event {
    pub wall_ms: i64,
    pub kind: EventKind,
    pub counter: String,
    pub detail: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    InitialBaseline,
    BootChanged,
    GenerationChanged,
    CounterReplaced,
    CounterReset,
    TimeUncertain,
}

#[derive(Debug, Default, Serialize)]
pub struct Rate {
    pub bytes_per_second: Option<f64>,
    pub packets_per_second: Option<f64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SampleError {
    InvalidInputs,
    InvalidCheckpoint,
    InvalidCounter,
    DeltaOverflow,
    LocalTime,
}

impl fmt::Display for SampleError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidInputs => "Invalid sample inputs",
            Self::InvalidCheckpoint => "Invalid previous checkpoint",
            Self::InvalidCounter => "Invalid counter fields",
            Self::DeltaOverflow => "History delta exceeds the signed 64-bit range",
            Self::LocalTime => "Cannot determine local hour boundary",
        })
    }
}

impl std::error::Error for SampleError {}

fn text(s: &str, capacity: usize) -> bool {
    s.len() < capacity && !s.contains('\0')
}

fn counter_name(name: &str) -> bool {
    !name.is_empty() && text(name, 40)
}

fn identity(id: &str) -> bool {
    id.len() == 36 && id.is_ascii() && !id.contains('\0')
}

impl SampleInput {
    pub(crate) fn validate(&self) -> Result<(), SampleError> {
        if !self.current.exists
            || !self.current.owned
            || !identity(&self.boot_id)
            || !identity(&self.current.generation)
            || self.timezone.is_empty()
            || !text(&self.timezone, 128)
            || self.mono_ms < 0
            || self.max_gap_ms == 0
        {
            return Err(SampleError::InvalidInputs);
        }
        for (name, old) in &self.previous {
            if !counter_name(name)
                || name != &old.counter
                || !text(&old.boot_id, 37)
                || !text(&old.generation, 37)
                || !text(&old.timezone, 128)
            {
                return Err(SampleError::InvalidCheckpoint);
            }
        }
        for (name, counter) in &self.current.counters {
            if !counter_name(name) || counter.name.as_ref().is_some_and(|value| value != name) {
                return Err(SampleError::InvalidCounter);
            }
        }
        Ok(())
    }
}
