//! 每个进程只处理一个快照. 对账工具在启动前传入 TZ, 不在运行中切换时区.

use serde_json::json;
use std::io;
use traffic_accounting::{build_sample, SampleError, SampleInput};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    let input: SampleInput = match serde_json::from_reader(io::stdin().lock()) {
        Ok(input) => input,
        // 类型错误和负数或越界的 u64 会在进入计算库前被拒绝.
        Err(err) if err.is_data() => {
            serde_json::to_writer(&mut out, &json!({"error": "ValueError"}))?;
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    match build_sample(&input) {
        Ok(result) => serde_json::to_writer(&mut out, &result)?,
        Err(err) => {
            let kind = match err {
                SampleError::DeltaOverflow => "OverflowError",
                _ => "ValueError",
            };
            serde_json::to_writer(&mut out, &json!({"error": kind}))?;
        }
    }
    Ok(())
}
