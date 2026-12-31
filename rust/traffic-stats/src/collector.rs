use crate::{
    common::{command, stopping},
    discovery::{Device, Inventory},
    names::{self, Rule},
    nft,
    proxy::{self, Endpoints},
    runtime::{self, mono_ms, wall_ms},
    store::{self, Store},
    wan,
};
use anyhow::{ensure, Context, Result};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::{
    collections::HashSet, fs, os::unix::fs::MetadataExt, path::PathBuf, thread, time::Duration,
};
use traffic_accounting::{build_sample, Checkpoint, SampleInput, CLOCK};

const DISCOVERY_MS: i64 = 30000;
const STABLE_MS: i64 = 30000;

#[derive(clap::Args)]
pub struct Options {
    #[arg(long)]
    pub lan: Vec<String>,
    #[arg(long)]
    pub wan: Vec<String>,
    #[arg(long)]
    pub proxy_container: Vec<String>,
    #[arg(long)]
    pub leases: Option<PathBuf>,
    #[arg(long)]
    pub neighbors: Option<PathBuf>,
    #[arg(long)]
    pub ruleset: Option<PathBuf>,
    #[arg(long)]
    pub runtime_file: Option<PathBuf>,
    #[arg(long)]
    pub database: Option<PathBuf>,
    #[arg(long,default_value_t=5,value_parser=clap::value_parser!(i64).range(1..=3600))]
    pub interval: i64,
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(i64).range(1..=86400))]
    pub commit_interval: i64,
    #[arg(long, default_value = "3")]
    retention: String,
}

impl Options {
    pub fn normalize(&mut self) -> Result<()> {
        for names in [&mut self.lan, &mut self.wan, &mut self.proxy_container] {
            let mut seen = HashSet::new();
            names.retain(|v| seen.insert(v.clone()));
        }
        ensure!(
            self.proxy_container.iter().all(|s| proxy::valid_name(s)),
            "Invalid proxy container name"
        );
        store::retention(&self.retention)?;
        Ok(())
    }

    pub fn discover(&self, local: Option<Device>) -> Result<(Inventory, bool)> {
        Inventory::discover(
            &self.lan,
            self.leases.as_deref(),
            self.neighbors.as_deref(),
            local,
            wall_ms() / 1000,
        )
    }
}

struct Discovered {
    inventory: Inventory,
    local: Option<Device>,
    leases: bool,
    endpoints: Endpoints,
}

impl Discovered {
    fn same_rules(&self, other: &Self) -> bool {
        let a = &self.inventory;
        let b = &other.inventory;
        // 主机名, 备注和租约来源的变化只影响展示. 无需为此重建内核规则.
        self.endpoints == other.endpoints
            && a.networks == b.networks
            && a.devices.len() == b.devices.len()
            && a.devices
                .iter()
                .all(|(id, d)| b.devices.get(id).is_some_and(|v| v.local == d.local))
            && a.bindings.len() == b.bindings.len()
            && a.bindings.iter().all(|(k, v)| {
                b.bindings
                    .get(k)
                    .is_some_and(|w| v.device_id == w.device_id)
            })
    }
}

fn runtime_device(opt: &Options) -> Option<Device> {
    let data = runtime::read(opt.runtime_file.as_deref()?).ok()?;
    let device = data["devices"]
        .as_array()?
        .iter()
        .find(|v| v["local"] == true)?;
    let (mac, id) = crate::discovery::normalize_mac(device["mac"].as_str()?)?;
    Some(Device {
        mac,
        id,
        hostname: device["hostname"].as_str()?.to_owned(),
        local: true,
        ..Default::default()
    })
}

pub struct Collector {
    opt: Options,
    timezone: String,
    boot_id: String,
    store: Option<Store>,
    previous: IndexMap<String, Checkpoint>,
    generation: String,
    resumed: bool,
    initial_local: Option<Device>,
    discovered: Option<Discovered>,
    next_discovery: i64,
    flowtables: bool,
    signature: Option<[u8; 32]>,
    rules: Vec<Rule>,
    stamp: Option<(u64, u64, i64, i64, u64)>,
    rules_error: String,
    proxy_error: String,
    sample_error: String,
    storage_error: String,
    last_flush: i64,
    prune: bool,
    stable_since: Option<i64>,
    latest: Value,
}

impl Collector {
    pub fn new(opt: Options, timezone: String) -> Result<Self> {
        let mut previous = IndexMap::new();
        let mut initial_local = runtime_device(&opt);
        let mut store = None;
        if let Some(path) = &opt.database {
            let mut db = Store::open(path, store::retention(&opt.retention)?, &timezone)?;
            names::initialize(&path.with_file_name("devices.json"), None)?;
            initial_local = db.load_local()?.or(initial_local);
            previous = db.resume(&opt.wan)?;
            store = Some(db);
        }
        Ok(Self {
            opt,
            timezone,
            boot_id: runtime::boot_id()?,
            store,
            resumed: !previous.is_empty(),
            previous,
            generation: String::new(),
            initial_local,
            discovered: None,
            next_discovery: 0,
            flowtables: false,
            signature: None,
            rules: vec![],
            stamp: None,
            rules_error: String::new(),
            proxy_error: String::new(),
            sample_error: String::new(),
            storage_error: String::new(),
            last_flush: 0,
            prune: true,
            stable_since: None,
            latest: json!({"sample_mono_ms":0}),
        })
    }

    fn reload(&mut self) -> Result<()> {
        let Some(path) = &self.opt.database else {
            return Ok(());
        };
        let path = path.with_file_name("devices.json");
        let meta = fs::metadata(&path)?;
        let stamp = (
            meta.dev(),
            meta.ino(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.len(),
        );
        if self.stamp == Some(stamp) {
            return Ok(());
        }
        let mut rules = names::rules(&names::read(&path)?.0).0;
        if rules.iter().any(|r| r.id.is_empty()) {
            rules = names::rules(&names::initialize(&path, None)?).0;
        }
        self.rules = rules;
        self.stamp = Some(stamp);
        self.next_discovery = 0;
        Ok(())
    }

    fn discover(&mut self) -> Result<Discovered> {
        let previous = self
            .discovered
            .as_ref()
            .and_then(|d| d.local.as_ref())
            .or(self.initial_local.as_ref());
        let (inventory, leases) = self
            .opt
            .discover(previous.cloned())
            .context("Read device discovery sources")?;
        let local = inventory.local().cloned();
        let inventory = inventory.assign(&self.rules)?;
        let endpoints = match proxy::selected(&self.opt.proxy_container) {
            Ok(list) => {
                if !self.proxy_error.is_empty() {
                    eprintln!("Proxy discovery recovered.");
                }
                self.proxy_error.clear();
                list
            }
            Err(e) => {
                let error = format!("{e:#}");
                if self.proxy_error != error && !stopping() {
                    eprintln!("Proxy discovery unavailable, continuing ordinary traffic collection: {error}");
                }
                self.proxy_error = error;
                Endpoints::default()
            }
        };
        Ok(Discovered {
            inventory,
            local,
            leases,
            endpoints,
        })
    }

    fn collect(&mut self, watch: bool) -> Result<()> {
        match self.reload() {
            Ok(()) => self.rules_error.clear(),
            Err(e) => {
                let error = format!("{e:#}");
                if self.rules_error != error {
                    eprintln!("Cannot reload device rules, keeping previous rules: {error}");
                }
                self.rules_error = error;
            }
        }
        let start = mono_ms();
        let mut refresh = self.discovered.is_none() || start >= self.next_discovery || !watch;
        let mut state = if refresh {
            nft::read(None, false)
        } else {
            nft::read(None, true).or_else(|_| {
                refresh = true;
                nft::read(None, false)
            })
        }
        .context("Read nftables state")?;
        state.check_owner()?;
        let created = !state.current.exists;
        let flowtables = if refresh {
            state.flowtables
        } else {
            self.flowtables
        };
        let fresh = if refresh {
            Some(self.discover()?)
        } else {
            None
        };
        if stopping() {
            return Ok(());
        }
        let discovery = fresh
            .as_ref()
            .or(self.discovered.as_ref())
            .context("Missing discovery")?;
        let reconcile = created
            || !watch
            || self
                .discovered
                .as_ref()
                .is_none_or(|old| refresh && !old.same_rules(discovery));
        if refresh && !reconcile {
            // 全局快照省略映射项, 复核时必须读取完整的本表.
            state = nft::read(None, true).context("Read nftables state")?;
        }
        if reconcile || Some(state.signature) != self.signature {
            let generation = if state.current.exists {
                String::new()
            } else {
                runtime::uuid()?
            };
            let transaction = state
                .plan(
                    &discovery.inventory,
                    &self.opt.lan,
                    &self.opt.wan,
                    &generation,
                    &discovery.endpoints,
                )
                .context("Prepare nftables transaction")?;
            command(&["nft", "-f", "-"], Some(transaction.as_bytes()))
                .context("Apply nftables transaction")?;
            state = nft::read(None, true).context("Read updated nftables counters")?;
        }
        ensure!(
            state.current.exists && state.current.owned,
            "Statistics table disappeared or changed ownership"
        );
        let (wall, mono) = (wall_ms(), mono_ms());
        let changed = !self.generation.is_empty() && self.generation != state.current.generation;
        let mut status = nft::report(&state.current, flowtables, Some(&discovery.inventory));
        if state.current.counters.contains_key(nft::LAN[0]) {
            // 保留旧总量的历史含义, 新样本分别写入 lan_* 和 wan_*.
            for key in ["total_up", "total_down"] {
                state.current.counters.shift_remove(key);
            }
        }
        let input = SampleInput {
            previous: std::mem::take(&mut self.previous),
            current: state.current,
            inventory: Some(discovery.inventory.devices.keys().cloned().collect()),
            boot_id: self.boot_id.clone(),
            wall_ms: wall,
            mono_ms: mono,
            timezone: self.timezone.clone(),
            max_gap_ms: 120000.max(self.opt.interval as u64 * 2000),
            resumed: self.resumed,
        };
        let calculated = (|| -> Result<_> {
            let mut sample = build_sample(&input)?;
            let wan = wan::collect(&input, &mut sample, &self.opt.wan)?;
            Ok((sample, wan))
        })();
        // 先还原旧基线. 计算或暂存失败时, 下次仍从上一次成功采样开始累计.
        self.previous = input.previous;
        let (measured, wan) = calculated.context("Calculate traffic deltas")?;
        if !measured.clock_valid || measured.quality_flags & CLOCK != 0 {
            self.prune = false;
            self.stable_since = None;
        } else if !self.prune && mono - *self.stable_since.get_or_insert(mono) >= STABLE_MS {
            self.prune = true;
        }
        if let Some(db) = self.store.as_mut() {
            let sync = if refresh {
                db.sync_rules(&self.rules)
            } else {
                Ok(())
            };
            if let Err(e) = sync.and_then(|_| db.stage(&measured.batch, &discovery.inventory)) {
                self.storage_error = format!("{e:#}");
                return Err(e).context("Stage history");
            }
        }
        self.previous = measured.batch.checkpoints;
        self.resumed = false;
        self.generation.clone_from(&input.current.generation);
        let monthly = match self.store.as_mut() {
            Some(db) if measured.clock_valid => db
                .month_usage(&runtime::day(wall)?)
                .context("Calculate monthly usage")?,
            _ => Value::Null,
        };
        let fields = json!({"wan":wan,"rates":measured.rates,"sample_wall_ms":wall,"sample_mono_ms":mono,
            "clock_valid":measured.clock_valid,"quality_flags":measured.quality_flags,
            "deferred_counters":measured.deferred_counters,"table_created":created,"generation_changed":changed,
            "leases_available":discovery.leases,"timestamp":wall.div_euclid(1000),"proxy_listeners":discovery.endpoints.listeners,
            "proxy_addresses":discovery.endpoints.ips,"monthly":monthly});
        if let (Some(target), Value::Object(fields)) = (status.as_object_mut(), fields) {
            target.extend(fields);
        }
        self.latest = status;
        if let Some(new) = fresh {
            self.discovered = Some(new);
            self.next_discovery = start + DISCOVERY_MS;
        }
        self.signature = Some(state.signature);
        if changed {
            eprintln!("Counter generation changed, historical gaps are marked.");
        }
        // 防止开启流量分载后每次采样都重复写入系统日志.
        if flowtables && !self.flowtables {
            eprintln!("Flowtables are present, forwarded traffic may bypass these counters.");
        }
        self.flowtables = flowtables;
        Ok(())
    }

    fn flush(&mut self) -> bool {
        let Some(db) = self.store.as_mut() else {
            return true;
        };
        if !db.dirty {
            return true;
        }
        match db.flush(wall_ms(), self.prune) {
            Ok(()) => {
                self.last_flush = mono_ms();
                self.storage_error.clear();
                true
            }
            Err(e) => {
                self.storage_error = format!("{e:#}");
                eprintln!("History commit failed: {e:#}");
                false
            }
        }
    }

    fn publish(&mut self, watch: bool) -> bool {
        let storage = self.store.as_ref();
        let fields = json!({"pid":std::process::id(),"boot_id":self.boot_id,"running":watch && !stopping(),
            "interval":self.opt.interval,"last_attempt_ms":wall_ms(),"sampling_ok":self.sample_error.is_empty(),
            "last_error":self.sample_error,"timezone":self.timezone,"storage":{
                "enabled":storage.is_some(),"database":self.opt.database,"pending":storage.is_some_and(|s|s.dirty),
                "last_commit_ms":storage.map_or(0,|s|s.last_commit_ms),"error":self.storage_error,"pruning_allowed":self.prune}});
        if let (Some(target), Value::Object(fields)) = (self.latest.as_object_mut(), fields) {
            target.extend(fields);
        }
        if let Some(path) = &self.opt.runtime_file {
            if let Err(e) = runtime::write(path, &self.latest) {
                eprintln!("Publish runtime status: {e:#}");
                return false;
            }
        } else {
            println!("{}", self.latest);
        }
        true
    }

    pub fn execute(mut self, watch: bool) -> Result<bool> {
        let mut ok = true;
        while !stopping() {
            let first = self.discovered.is_none();
            self.sample_error.clear();
            if let Err(e) = self.collect(watch) {
                if !stopping() {
                    self.sample_error = format!("{e:#}");
                    eprintln!("{}", self.sample_error);
                }
            }
            ok = self.sample_error.is_empty();
            // 采样失败不应阻止先前已暂存的流量按时写盘.
            if !watch || first || mono_ms() - self.last_flush >= self.opt.commit_interval * 1000 {
                ok &= self.flush();
            }
            ok &= self.publish(watch);
            if !watch {
                return Ok(ok);
            }
            let deadline = mono_ms() + self.opt.interval * 1000;
            while !stopping() {
                let left = deadline - mono_ms();
                if left <= 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(left.min(200) as u64));
            }
        }
        ok &= self.flush();
        ok &= self.publish(false);
        Ok(ok)
    }
}
