# 旧版兼容性测试

这里保留 v1.0.6 后端（`b84d314`）中兼容性测试用到的 Python 模块。OpenWrt 后端只打包 `rust/` 下的原生程序。

`make test-backend` 用旧实现检查 nftables 规则、数据库升级与回退，以及原有 RPC 请求的响应格式。测试只使用合成数据和临时数据库。
