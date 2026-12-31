//! OpenWrt 流量采集和 rpcd 共用的设备, 配置和持久化逻辑.

pub mod collector;
pub mod common;
pub mod config;
pub mod discovery;
pub mod names;
mod netlink;
pub mod nft;
pub mod proxy;
pub mod rpc;
pub mod runtime;
pub mod store;
mod wan;

// 预发布包的版本带有工作流序号, 本地 Cargo 构建沿用清单中的基础版本.
pub const VERSION: &str = match option_env!("TRAFFIC_STATS_PACKAGE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
