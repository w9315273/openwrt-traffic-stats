use anyhow::{ensure, Context, Result};
use clap::{Parser, ValueEnum};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::Ordering,
};
use traffic_stats::{
    collector::{Collector, Options},
    common::{lock, STOP},
    nft, proxy, runtime, store,
};

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Mode {
    Plan,
    Sync,
    Watch,
    Status,
    History,
}

#[derive(Parser)]
#[command(
    name = "traffic-statsd",
    version = traffic_stats::VERSION,
    about = "Per-device nftables traffic accounting"
)]
struct Args {
    #[arg(value_enum)]
    command: Mode,
    #[command(flatten)]
    options: Options,
    #[arg(long, default_value = "/var/run/traffic-stats.lock")]
    lock: PathBuf,
    #[arg(long)]
    storage_dir: Option<String>,
    #[arg(long)]
    timezone: Option<String>,
    #[arg(long)]
    from: Option<String>,
    #[arg(long)]
    to: Option<String>,
    #[arg(long)]
    counter: Option<String>,
    #[arg(long,default_value="day",value_parser=["30min","day","month"])]
    resolution: String,
    #[arg(long, default_value_t = 1000)]
    limit: usize,
}

fn resolved(path: &Path) -> Result<PathBuf> {
    let mut p = std::path::absolute(path)?;
    // 尚未创建的数据库也可能是运行快照的符号链接目标.
    for _ in 0..40 {
        if let Ok(link) = fs::read_link(&p) {
            p = p.with_file_name(link);
            continue;
        }
        if let Ok(real) = fs::canonicalize(&p) {
            return Ok(real);
        }
        if let (Some(dir), Some(name)) = (p.parent(), p.file_name()) {
            if let Ok(real) = fs::canonicalize(dir) {
                return Ok(real.join(name));
            }
        }
        return Ok(p);
    }
    anyhow::bail!("Too many symbolic links")
}

fn distinct(a: &Path, b: &Path) -> Result<()> {
    let same_file = match (fs::metadata(a), fs::metadata(b)) {
        (Ok(l), Ok(r)) => l.ino() == r.ino() && l.dev() == r.dev(),
        _ => false,
    };
    ensure!(
        !same_file && resolved(a)? != resolved(b)?,
        "Runtime, lock and database files must be distinct"
    );
    Ok(())
}

fn check_paths(lock: &Path, runtime: Option<&Path>, database: Option<&Path>) -> Result<()> {
    if let Some(r) = runtime {
        distinct(r, lock)?;
    }
    if let Some(path) = database {
        ensure!(
            !path.as_os_str().is_empty() && path != Path::new(":memory:"),
            "History requires a persistent file"
        );
        let path = resolved(path)?;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut file = path.clone().into_os_string();
            file.push(suffix);
            distinct(lock, Path::new(&file))?;
            if let Some(r) = runtime {
                distinct(r, Path::new(&file))?;
            }
        }
        for name in ["devices.json", ".devices.lock"] {
            let file = path.with_file_name(name);
            distinct(lock, &file)?;
            distinct(&path, &file)?;
            if let Some(r) = runtime {
                distinct(r, &file)?;
            }
        }
    }
    Ok(())
}

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn execute(mut args: Args) -> Result<bool> {
    use Mode::*;
    let opt = &mut args.options;
    opt.normalize()?;
    ensure!((1..=10000).contains(&args.limit), "Invalid history limit");
    ensure!(
        opt.ruleset.is_none() || matches!(args.command, Plan | Status),
        "Offline rulesets cannot authorize live changes"
    );
    ensure!(
        opt.runtime_file.is_none() || !matches!(args.command, Plan | History),
        "Unexpected runtime file"
    );
    ensure!(
        opt.database.is_none() || !matches!(args.command, Plan | Status),
        "Unexpected database path"
    );
    if matches!(args.command, Plan | Sync | Watch) {
        nft::validate_interfaces(&opt.lan, &opt.wan)?;
    }
    match args.command {
        Status => {
            let status = if let Some(path) = &opt.runtime_file {
                ensure!(
                    opt.ruleset.is_none(),
                    "Choose either a ruleset or a runtime file"
                );
                runtime::read(path)?
            } else {
                let state = nft::read(opt.ruleset.as_deref(), false)?;
                nft::report(&state.current, state.flowtables, None)
            };
            println!("{status}");
            return Ok(true);
        }
        History => {
            let history = store::query(
                opt.database.as_deref().context("Missing --database")?,
                &args.resolution,
                args.from.as_deref().context("Missing --from")?,
                args.to.as_deref().context("Missing --to")?,
                args.counter.as_deref(),
                args.limit,
                true,
            )?;
            println!("{history}");
            return Ok(true);
        }
        _ => (),
    }
    let zone = args
        .timezone
        .filter(|z| !z.is_empty())
        .or_else(|| std::env::var("TZ").ok().filter(|v| !v.is_empty()))
        .or_else(|| {
            fs::read_to_string("/etc/TZ")
                .ok()?
                .lines()
                .next()
                .map(String::from)
        })
        .unwrap_or_else(|| "UTC0".into());
    runtime::set_timezone(&zone)?;
    if args.command == Plan {
        let state = nft::read(opt.ruleset.as_deref(), false)?;
        state.check_owner()?;
        let (inv, _) = opt.discover(None)?;
        let endpoints = proxy::selected(&opt.proxy_container).unwrap_or_default();
        let id = if state.current.exists {
            String::new()
        } else {
            runtime::uuid()?
        };
        print!("{}", state.plan(&inv, &opt.lan, &opt.wan, &id, &endpoints)?);
        return Ok(true);
    }
    let root = args
        .storage_dir
        .as_deref()
        .map(store::storage::directory)
        .transpose()?;
    ensure!(
        (opt.database.is_none() && root.is_none()) || opt.commit_interval >= opt.interval,
        "Commit interval is too short"
    );
    check_paths(
        &args.lock,
        opt.runtime_file.as_deref(),
        opt.database.as_deref(),
    )?;
    if let Some(root) = &root {
        check_paths(
            &args.lock,
            opt.runtime_file.as_deref(),
            Some(&root.join("traffic.db")),
        )?;
    }
    let _writer = lock(&args.lock, false)?;
    if let Some(root) = root {
        opt.database = Some(store::storage::prepare(
            &root,
            opt.database.as_deref(),
            opt.runtime_file.as_deref(),
        )?);
        check_paths(
            &args.lock,
            opt.runtime_file.as_deref(),
            opt.database.as_deref(),
        )?;
    }
    // 信号处理程序只设置原子标志, 由主循环取消子进程并提交已暂存的样本.
    unsafe {
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
    }
    Collector::new(args.options, zone)?.execute(args.command == Watch)
}

fn main() -> ExitCode {
    unsafe {
        libc::umask(0o077);
    }
    match execute(Args::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("traffic-stats: {e:#}");
            ExitCode::FAILURE
        }
    }
}
