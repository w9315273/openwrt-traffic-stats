# Rust 流量采样对账

`traffic_accounting::build_sample(&SampleInput)` 计算一次采样，返回明细、检查点、事件、速率和质量状态。它不访问 nftables 或 SQLite。自 v1.1.0 起，[原生采集器](../traffic-stats/src/collector.rs) 调用这个库。原 Python 实现保留在 [tests/reference](../../tests/reference/traffic_stats) 中，仅供离线对账和历史兼容测试。

在有 Rust、Cargo 和 Python 3 的 Linux 主机上，从仓库根目录运行。CI 使用 Rust 1.93.1。首次准备依赖时需要软件源或已有的 Cargo 缓存。

```sh
cargo fetch --locked --manifest-path rust/Cargo.toml
make test-rust
```

`make test-rust` 强制 Cargo 离线运行。它先执行 Rust 测试，再用相同输入调用 Python 和 Rust。对账逐字段检查类型、数值、明细和事件顺序，出错时核对异常类型。既有的模拟采集和临时 SQLite 用例继续使用 Rust 的输出验证重试及重启。

完整回归用 `make test`，另需 SQLite 开发库、[浏览器测试依赖](../../tests/frontend/requirements.txt) 和 Playwright 的 Chromium。单独运行 `make test-backend` 可验证 Rust 采集器、RPC、历史库和新旧后端交替写入。

也可指定自己的合成样本，格式见 [samples.jsonl](examples/samples.jsonl)。一行一次完整调用，首行建立基线，第二行演示重启后跨午夜分摊。

```sh
make test-rust SAMPLES=rust/traffic-accounting/examples/samples.jsonl
```

- 每行独立提供 `previous`，不自动沿用上一行。计数和句柄用无符号 64 位整数，单次增量上限为 `2^63 - 1`。分桶按累计比例用 `u128` 计算，再相减分配余数。
- `inventory` 只传设备 ID 数组。`null` 表示没有设备清单，`[]` 表示所有设备离线。调用方保留设备元数据，暂存成功后再采用新检查点。
- 时间输入和覆盖时长以毫秒计，`bucket_start` 以秒计。和 Python 一样，库使用进程本地时间。调用方须事先把 `TZ` 设为 `timezone` 并让系统加载该时区。对账脚本会为每个样本设置时区。
