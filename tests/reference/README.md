# Python 对账基准

此处的 Python 模块取自合并提交 b84d314 的 v1.0.6 后端，仅供主机测试读取。已移除旧 RPC 进程复用入口。OpenWrt 打包只使用 rust/ 下的生产代码，不会安装这些模块。

make test-rust 逐字段对比采样结果。make test-backend 分别运行旧行为用例和 Rust 程序的命令行、采集、RPC 及兼容性测试。
