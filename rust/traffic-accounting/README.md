# Rust 流量采样

`traffic_accounting::build_sample(&SampleInput)` 计算一次采样，返回明细、检查点、事件、速率和质量状态。它不访问 nftables 或 SQLite。自 v1.1.0 起，[原生采集器](../traffic-stats/src/collector.rs) 调用这个库。

在仓库根目录可单独运行采样库测试。CI 使用 Rust 1.93.1。

```sh
TZ=UTC0 cargo test --locked --manifest-path rust/Cargo.toml -p traffic-accounting
```

`make test-backend` 同时运行采样库、采集器、RPC 和旧版兼容性测试，需要 Python 3 和 SQLite 开发库。完整回归用 `make test`，另需[浏览器测试依赖](../../tests/frontend/requirements.txt)和 Playwright 的 Chromium。

## 调用约定

- 调用方提供上次检查点 `previous`，暂存成功后再采用新检查点。计数和句柄用无符号 64 位整数，单次增量上限为 `2^63 - 1`。分桶按累计比例用 `u128` 计算，再相减分配余数。
- `inventory` 只传设备 ID 集合。`None` 表示没有设备清单，空集合表示所有设备离线。
- 时间输入和覆盖时长以毫秒计，`bucket_start` 以秒计。采样库使用进程本地时间，调用方须事先把 `TZ` 设为 `timezone` 并让系统加载该时区。
