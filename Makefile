BUILD_DIR ?= .local/build
PYTHON ?= python3
CARGO ?= cargo
CARGO_TARGET_DIR ?= .local/traffic-accounting
TEST_TMP_DIR := $(abspath .local/tmp)
RUST_ARGS := --manifest-path rust/Cargo.toml --target-dir $(CARGO_TARGET_DIR) --locked

.PHONY: all clean test test-backend test-frontend test-rust
# test-backend 导出的 TMPDIR 会传给编译步骤, 首次构建前就要创建.
all: | $(TEST_TMP_DIR)
	$(CARGO) build $(RUST_ARGS) -p traffic-stats
	mkdir -p $(BUILD_DIR)
	cp $(CARGO_TARGET_DIR)/debug/traffic-statsd $(CARGO_TARGET_DIR)/debug/traffic-stats-rpc $(BUILD_DIR)/

clean:
	rm -rf $(BUILD_DIR)

$(TEST_TMP_DIR):
	mkdir -p $@

test: test-backend test-frontend test-rust

# 浏览器沿用系统临时目录, 避免深层检出路径超过 Unix socket 路径上限.
test-backend: export TMPDIR := $(TEST_TMP_DIR)
test-backend test-frontend: export PYTHONDONTWRITEBYTECODE := 1

test-backend: all
	$(CARGO) test $(RUST_ARGS) -p traffic-stats
	@$(PYTHON) tests/run-python.py --label 'Python 对照' discover tests/backend --pattern 'test_python_*.py'
	@$(PYTHON) tests/run-python.py --label '命令行' file tests/backend/test_cli.py $(BUILD_DIR)/traffic-statsd
	@$(PYTHON) tests/run-python.py --label '采集器' file tests/backend/test_collector.py $(BUILD_DIR)/traffic-statsd
	@$(PYTHON) tests/run-python.py --label '新旧后端兼容' file tests/backend/test_compat.py $(BUILD_DIR)/traffic-statsd
	@$(PYTHON) tests/run-python.py --label 'RPC ' file tests/backend/test_rpc.py $(BUILD_DIR)/traffic-stats-rpc

test-frontend: | $(TEST_TMP_DIR)
	@$(PYTHON) tests/run-python.py --label '浏览器' discover tests/frontend

# 对账只使用锁文件内已缓存的依赖, 可在离线环境重放合成样本.
test-rust: | $(TEST_TMP_DIR)
	TZ=UTC0 $(CARGO) test $(RUST_ARGS) -p traffic-accounting --offline
	$(CARGO) build $(RUST_ARGS) -p traffic-accounting --offline --example replay
	$(PYTHON) -B tests/backend/compare_accounting.py $(CARGO_TARGET_DIR)/debug/examples/replay $(if $(SAMPLES),"$(SAMPLES)")
