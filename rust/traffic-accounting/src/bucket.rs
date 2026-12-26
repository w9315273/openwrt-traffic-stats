//! 和采集进程共用系统的本地时间规则, 不在库内切换全局 TZ.

use crate::SampleError;
use std::mem::MaybeUninit;

#[derive(Debug, PartialEq, Eq)]
pub struct Bucket {
    // 与历史表和采样游标分别保持秒和毫秒精度.
    pub start: i64,
    pub end_ms: i64,
    pub day: String,
}

fn local(second: i64) -> Result<libc::tm, SampleError> {
    #[cfg(target_pointer_width = "64")]
    let stamp = second;
    // 离线对账环境的 time_t 可能较窄, 不能静默截断.
    #[cfg(not(target_pointer_width = "64"))]
    let stamp = second.try_into().map_err(|_| SampleError::LocalTime)?;
    let mut out = MaybeUninit::uninit();
    // localtime_r 成功时写入调用方独占的 tm. 只读取数值字段, 不持有时区字符串指针.
    unsafe {
        if libc::localtime_r(&raw const stamp, out.as_mut_ptr()).is_null() {
            return Err(SampleError::LocalTime);
        }
        Ok(out.assume_init())
    }
}

/// 以本地日期, 小时和 UTC 偏移识别同一小时, 区分夏令时回拨的重名小时.
///
/// # Errors
/// 系统无法表示该时间或找不到下一个小时边界时返回 `SampleError::LocalTime`.
pub fn bucket_at(wall_ms: i64) -> Result<Bucket, SampleError> {
    let second = wall_ms.div_euclid(1000);
    let here = local(second)?;
    let elapsed = i64::from(here.tm_min * 60 + here.tm_sec);
    // Python 的 %z 标签只保留偏移的符号和整分钟, 其中 -0000 与 +0000 不同.
    let label = |t: &libc::tm| {
        (
            t.tm_year,
            t.tm_yday,
            t.tm_hour,
            t.tm_gmtoff < 0,
            t.tm_gmtoff / 60,
        )
    };
    let same_hour = |stamp| local(stamp).map(|other| label(&other) == label(&here));
    // 偏移量也可能在整点之间改变. 在两个标签不同的端点间找出右侧首秒.
    let boundary = |mut low: i64, mut high: i64, left_matches| {
        while high - low > 1 {
            let mid = low + (high - low) / 2;
            if same_hour(mid)? == left_matches {
                low = mid;
            } else {
                high = mid;
            }
        }
        Ok::<_, SampleError>(high)
    };
    let nominal = second - elapsed;
    let start = if same_hour(nominal)? {
        nominal
    } else {
        boundary(nominal, second, false)?
    };
    let end = nominal + 3600;
    if same_hour(end)? {
        return Err(SampleError::LocalTime);
    }
    let end = boundary(second, end, true)?;
    Ok(Bucket {
        start,
        end_ms: end.checked_mul(1000).ok_or(SampleError::LocalTime)?,
        day: format!(
            "{:04}-{:02}-{:02}",
            here.tm_year + 1900,
            here.tm_mon + 1,
            here.tm_mday
        ),
    })
}

/// 从本地小时的实际起点分半小时, 在下一次时区切换或整点处截断.
///
/// # Errors
/// 无法确定本地小时边界时沿用 [`bucket_at`] 的错误.
pub fn half_hour_at(wall_ms: i64) -> Result<Bucket, SampleError> {
    let mut bucket = bucket_at(wall_ms)?;
    bucket.start += (wall_ms.div_euclid(1000) - bucket.start) / 1800 * 1800;
    bucket.end_ms = bucket
        .end_ms
        .min((bucket.start + 1800).saturating_mul(1000));
    Ok(bucket)
}
