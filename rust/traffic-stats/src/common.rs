use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

pub const MAX_JSON: usize = 16 << 20;
pub static STOP: AtomicBool = AtomicBool::new(false);

pub fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

pub fn parse_json(data: &[u8], limit: usize) -> Result<Value> {
    ensure!(
        data.len() <= limit && !data.contains(&0),
        "Invalid JSON size or embedded NUL"
    );
    let value: Value = serde_json::from_slice(data)?;
    ensure!(!value.is_null(), "JSON null is not a document");
    // serde_json 默认可把超出 u64 的整数降为浮点数, 计数器不能接受这种精度损失.
    fn check(v: &Value) -> bool {
        match v {
            Value::Number(n) if !n.is_i64() && !n.is_u64() => {
                n.as_str().contains(['.', 'e', 'E']) && n.as_f64().is_some_and(f64::is_finite)
            }
            Value::Object(map) => map.values().all(check),
            Value::Array(list) => list.iter().all(check),
            _ => true,
        }
    }
    ensure!(check(&value), "JSON number outside supported range");
    Ok(value)
}

pub fn bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "Input size limit exceeded");
    Ok(bytes)
}

pub fn read_json(path: &Path) -> Result<Value> {
    parse_json(&bounded(File::open(path)?, MAX_JSON)?, MAX_JSON)
}

pub fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn lock(path: &Path, wait: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    let flags = libc::LOCK_EX | if wait { 0 } else { libc::LOCK_NB };
    // 整个写入周期都持有独立锁, 不能锁随后会被 rename 替换的文件本身.
    if unsafe { libc::flock(file.as_raw_fd(), flags) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(file)
}

pub fn replace(
    path: &Path,
    sync: bool,
    write: impl FnOnce(&Path, &mut File) -> Result<()>,
) -> Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = parent(path);
    let (temp, mut file) = loop {
        let temp = dir.join(format!(
            ".traffic-stats.{}.{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    let outcome = (|| {
        write(&temp, &mut file)?;
        if sync {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&temp, path)?;
        if sync {
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temp);
    }
    outcome
}

pub fn run(args: &[&str]) -> Result<Vec<u8>> {
    command(args, None)
}

fn nonblocking(fd: RawFd) -> io::Result<()> {
    // 只修改父进程持有的管道端点, 子进程继续使用阻塞 I/O.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn transfer(child: &mut Child, mut pending: &[u8]) -> Result<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut output = Vec::new();
    let mut reader = child.stdout.take();
    let mut writer = child.stdin.take();
    if let Some(ref fd) = reader {
        nonblocking(fd.as_raw_fd())?;
    }
    if let Some(ref fd) = writer {
        nonblocking(fd.as_raw_fd())?;
    }
    let mut buffer = [0u8; 16384];
    let mut reap_delay = Duration::from_micros(50);
    loop {
        ensure!(!stopping(), "Command cancelled");
        let left = deadline.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "Command timed out");
        if pending.is_empty() {
            writer = None;
        }
        if reader.is_none() && writer.is_none() {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "Command failed ({status})");
                return Ok(output);
            }
            // ubus 通常在关闭输出后立即退出. 短时快速回收, 长时间等待则减少唤醒.
            std::thread::sleep(reap_delay.min(left));
            reap_delay = (reap_delay * 2).min(Duration::from_millis(10));
            continue;
        }
        // nft 可能在请求全部写入前输出数据, 因此同时轮询读写两端.
        let mut fds = [
            libc::pollfd {
                fd: reader.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: writer.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, left.as_millis().min(100) as i32) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if fds[0].revents != 0 {
            if let Some(stream) = reader.as_mut() {
                match stream.read(&mut buffer) {
                    Ok(0) => reader = None,
                    Ok(n) => {
                        ensure!(
                            output.len() + n <= MAX_JSON,
                            "Command output limit exceeded"
                        );
                        output.extend_from_slice(&buffer[..n]);
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if fds[1].revents != 0 {
            if let Some(stream) = writer.as_mut() {
                match stream.write(pending) {
                    Ok(0) => bail!("Command input closed"),
                    Ok(n) => pending = &pending[n..],
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => writer = None,
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
}

pub fn command(args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
    ensure!(!stopping(), "Command cancelled");
    let mut child = Command::new(args[0])
        .args(&args[1..])
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("Cannot start {}", args[0]))?;
    let outcome = transfer(&mut child, input.unwrap_or_default());
    if outcome.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    outcome.with_context(|| format!("Running {}", args[0]))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_json_preserves_unsigned_counts_and_rejects_invalid_numbers() {
        let raw = br#"{"high":18446744073709551615,"low":-9223372036854775808}"#;
        let data = parse_json(raw, raw.len()).unwrap();
        assert_eq!(data["high"].as_u64(), Some(u64::MAX));
        assert_eq!(data["low"].as_i64(), Some(i64::MIN));
        assert!(parse_json(raw, raw.len() - 1).is_err());
        assert!(bounded(&raw[..], raw.len() - 1).is_err());
        for invalid in [
            "[18446744073709551616]",
            "[-9223372036854775809]",
            r#"{"nested":[1e999]}"#,
            "null",
            "[]\0",
        ] {
            assert!(
                parse_json(invalid.as_bytes(), MAX_JSON).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn child_can_stream_output_while_reading_a_large_transaction() {
        let payload = vec![b'x'; 512 * 1024];
        assert_eq!(command(&["cat"], Some(&payload)).unwrap(), payload);
        assert_eq!(command(&["cat"], Some(&[])).unwrap(), Vec::<u8>::new());
        assert!(run(&["sh", "-c", "printf ok; exit 9"]).is_err());
    }
}
