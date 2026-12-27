use super::schema::readonly;
use crate::{
    common::{parent, replace},
    names, runtime,
};
use anyhow::{ensure, Result};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection,
};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

pub fn directory(value: &str) -> Result<PathBuf> {
    ensure!(
        value.starts_with('/')
            && !value.bytes().any(|b| b.is_ascii_control())
            && !value.split('/').any(|s| matches!(s, "." | "..")),
        "Storage directory must be an absolute directory path"
    );
    let path = value.trim_end_matches('/');
    Ok(PathBuf::from(if path.is_empty() { "/" } else { path }))
}

pub fn prepare(
    root: &Path,
    database: Option<&Path>,
    runtime_file: Option<&Path>,
) -> Result<PathBuf> {
    if !root.is_dir() {
        fs::DirBuilder::new().mode(0o700).create(root)?;
    }
    let target = root.join("traffic.db");
    let source = runtime_file
        .and_then(|p| runtime::read(p).ok())
        .and_then(|v| {
            v["storage"]["database"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| database.map(Path::to_path_buf));
    let names_source = source.as_deref().map(|p| parent(p).join("devices.json"));
    let source = source
        .filter(|p| p.is_file())
        .unwrap_or_else(|| root.join("db/traffic.db"));
    if !target.try_exists()? && source.is_file() {
        // SQLite 在线复制包含已经提交到 WAL 的记录, 不直接复制仍在使用的主文件.
        let (old, _) = readonly(&source)?;
        replace(&target, true, |tmp, _| {
            let mut copy = Connection::open(tmp)?;
            let task = Backup::new(&old, &mut copy)?;
            ensure!(
                matches!(task.step(-1)?, StepResult::Done),
                "Cannot migrate history while database is busy"
            );
            Ok(())
        })?;
    }
    names::initialize(&root.join("devices.json"), names_source.as_deref())?;
    Ok(target)
}
