use crate::common::{bounded, read_json, replace};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
};

pub fn clock_ms(kind: libc::clockid_t) -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // 两种时钟都来自 Linux 内核. 失败时返回无效时间, 不将其用于累计.
    if unsafe { libc::clock_gettime(kind, &mut time) } != 0 {
        return 0;
    }
    time.tv_sec * 1000 + time.tv_nsec / 1_000_000
}

pub fn mono_ms() -> i64 {
    clock_ms(libc::CLOCK_BOOTTIME)
}
pub fn wall_ms() -> i64 {
    clock_ms(libc::CLOCK_REALTIME)
}

// 采集器和每次查询各自使用单线程进程, 进程时区不会影响其他 RPC 或采样.
pub fn set_timezone(zone: &str) -> Result<()> {
    ensure!(
        !zone.is_empty() && zone.len() < 128 && !zone.contains('\0'),
        "Invalid POSIX timezone"
    );
    unsafe extern "C" {
        fn tzset();
    }
    std::env::set_var("TZ", zone);
    unsafe {
        tzset();
    }
    Ok(())
}

pub fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn read_id(path: &str) -> Result<String> {
    let data = String::from_utf8(bounded(File::open(path)?, 128)?)?;
    let id = data.trim();
    ensure!(
        valid_uuid(id) && !id.bytes().any(|b| b.is_ascii_uppercase()),
        "Invalid clock identity"
    );
    Ok(id.to_string())
}

pub fn boot_id() -> Result<String> {
    read_id("/proc/sys/kernel/random/boot_id")
}
pub fn uuid() -> Result<String> {
    read_id("/proc/sys/kernel/random/uuid")
}

pub fn write(path: &Path, status: &Value) -> Result<()> {
    replace(path, false, |_, file| {
        let mut out = io::BufWriter::new(file);
        serde_json::to_writer(&mut out, status)?;
        out.write_all(b"\n")?;
        out.flush()?;
        Ok(())
    })
}

pub fn read(path: &Path) -> Result<Value> {
    let mut data = read_json(path)?;
    let (Some(pid), Some(sampled), Some(period), Some(running), Some(boot)) = (
        data["pid"].as_i64(),
        data["sample_mono_ms"].as_i64(),
        data["interval"].as_i64(),
        data["running"].as_bool(),
        data["boot_id"].as_str(),
    ) else {
        anyhow::bail!("Invalid collector runtime status")
    };
    let alive = running
        && (1..=i32::MAX as i64).contains(&pid)
        && boot == boot_id()?
        && (unsafe { libc::kill(pid as i32, 0) } == 0
            || io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied);
    let now = mono_ms();
    data["running"] = json!(alive);
    data["stale"] = json!(
        !alive
            || !(1..=now).contains(&sampled)
            || !(1..=3600).contains(&period)
            || now - sampled > period * 3000 + 15000
    );
    Ok(data)
}
pub fn date(value: &str) -> Result<chrono::NaiveDate> {
    use chrono::Datelike;
    ensure!(
        value.len() == 10
            && value.as_bytes()[4] == b'-'
            && value.as_bytes()[7] == b'-'
            && value
                .bytes()
                .enumerate()
                .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit()),
        "Invalid date"
    );
    let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")?;
    ensure!((1..=9999).contains(&date.year()), "Invalid date");
    Ok(date)
}

pub fn local(stamp: i64) -> Result<libc::tm> {
    let mut tm = std::mem::MaybeUninit::uninit();
    // x86_64 和 AArch64 的 time_t 均为 64 位. 只在成功时读取 tm.
    unsafe {
        ensure!(
            !libc::localtime_r(&raw const stamp, tm.as_mut_ptr()).is_null(),
            "Invalid local time"
        );
        Ok(tm.assume_init())
    }
}

pub fn day(ms: i64) -> Result<String> {
    let t = local(ms.div_euclid(1000))?;
    let year = t.tm_year + 1900;
    ensure!((1..=9999).contains(&year), "Invalid local calendar year");
    Ok(format!("{year:04}-{:02}-{:02}", t.tm_mon + 1, t.tm_mday))
}

pub fn midnight(date: chrono::NaiveDate) -> Result<i64> {
    use chrono::Datelike;
    // 由 libc 与系统 TZ 共同决定本地午夜, 不假定每个自然日都是 24 小时.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = date.year() - 1900;
    tm.tm_mon = date.month0() as i32;
    tm.tm_mday = date.day() as i32;
    tm.tm_isdst = -1;
    let stamp = unsafe { libc::mktime(&mut tm) };
    ensure!(stamp != -1, "Invalid local midnight");
    Ok(stamp)
}
