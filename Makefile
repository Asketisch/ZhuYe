# ── 烛夜(ZhuYe) Makefile ───────────────────────────────────────────────
.PHONY: build run headless test test-fast test-doc test-changed check check-fast watch clean gc gc-deep dmg dist dist-dry help install

BINARY_NAME := zhuye
INSTALL_DIR := /usr/local/bin
# gc 保留最近几天的 Cargo 1.100 构建单元目录（可用 `make gc GC_DAYS=1` 覆盖）
GC_DAYS ?= 7

## build: 以 release 模式编译(等价于 scripts/build.sh --dry)
build:
	cargo build --release -p zhuye-cli

## run: 构建并打印 CLI 帮助(本仓库二进制无 TUI 子命令,TUI 在 Zhuye-CLI 仓库)
run: build
	./target/release/$(BINARY_NAME) --help

## headless: mock provider 跑一轮 headless 对话(离线自检)
headless: build
	ZHUYE_MODEL=mock ./target/release/$(BINARY_NAME) exec "noop"

## install: 构建 + 安装到 /usr/local/bin
install:
	scripts/build.sh

## dmg: 构建 macOS DMG 安装包(dist/zhuye-<ver>-<triple>.dmg)
dmg:
	scripts/build-dmg.sh

## dist: 构建并打包当前平台分发包到 dist/(DMG / tar.gz / zip)
dist:
	scripts/build.sh --dist

## dist-dry: 预览 dist 打包命令(不实际执行)
dist-dry:
	scripts/build.sh --dist --dry-run

## test: 跑全部测试(cargo test,全量兼容;--all-targets 与 CI 对齐)
test:
	cargo test --workspace --all-targets

## test-fast: 用 nextest 跑全部编译测试(进程级并行,更快;需 cargo-nextest;不含 doctest)
test-fast:
	cargo nextest run --workspace --all-targets

## test-doc: 仅跑全 workspace 文档测试(与 test-fast 互补)
test-doc:
	cargo test --workspace --doc

## test-changed: 只跑自上次提交以来受变更影响的测试(开发循环用)
test-changed:
	cargo nextest run --changed-since HEAD

## check: 全 workspace 编译检查(类型检查,不链接)
check:
	cargo check --workspace

## check-fast: 快速类型检查单个 crate(示例:make check-fast C=zhuye-core)
check-fast:
	cargo check -p $(C)

## watch: 文件变更自动 check(需先 cargo install cargo-watch)
watch:
	cargo watch -x check

## clean: 移除构建产物(全清,等同于 `cargo clean`)
clean:
	cargo clean

## gc: 清掉 cargo 不会自动 GC 的旧中间产物(适配 Cargo 1.100 v2 build-dir 布局)。
## dev 已关增量不再产生 incremental,但 release-fast(incremental=true)与交叉 target
## 仍会累积 incremental;Cargo 1.100+ 将 .rlib/.rmeta/指纹按单元存入
## target/*/build/<crate>/<hash>/,故按 mtime 清理超过 $(GC_DAYS) 天的过期单元,
## 保留近期产物以维持增量重编速度。日常开发循环使用。
gc:
	rm -rf target/*/incremental target/*/*/incremental
	rm -rf target/debug/.fingerprint target/debug/examples target/tmp
	@for d in target/*/build target/*/*/build; do \
		if [ -d "$$d" ]; then \
			find "$$d" -mindepth 2 -maxdepth 2 -type d -mtime +$(GC_DAYS) -exec rm -rf {} + 2>/dev/null || true; \
			find "$$d" -mindepth 1 -maxdepth 1 -type d -exec rmdir {} + 2>/dev/null || true; \
		fi; \
	done
	@echo "✅ removed incremental/examples/tmp + build units older than $(GC_DAYS)d"

## gc-deep: 同 gc,再清空全部 debug 编译单元(适配 Cargo 1.100 build/ 与旧版 deps/)。
## 下次构建外部依赖接近冷构建(配合 sccache 可快速命中回填),仅当磁盘告警时使用。
gc-deep: gc
	rm -rf target/debug/build target/debug/deps
	@echo "✅ removed target/debug/{build,deps} (配合 sccache 可快速回填外部依赖)"

## help: 显示本帮助信息
help:
	@echo "可用目标:"
	@echo "  build         - 以 release 模式编译"
	@echo "  run           - 构建并打印 CLI 帮助(本仓库无 TUI 子命令)"
	@echo "  headless      - mock provider 跑一轮 headless 对话(离线自检)"
	@echo "  install       - 构建 + 安装到 $(INSTALL_DIR)"
	@echo "  dmg           - 构建 macOS DMG 安装包(dist/)"
	@echo "  dist          - 构建并打包当前平台分发包(DMG/tar.gz/zip)到 dist/"
	@echo "  dist-dry      - 预览 dist 打包命令(不实际执行)"
	@echo "  test          - cargo test --all-targets(全量兼容,与 CI 对齐)"
	@echo "  test-fast     - nextest 加速跑全部编译测试(需 cargo-nextest)"
	@echo "  test-doc      - 仅跑全 workspace 文档测试(cargo test --doc)"
	@echo "  test-changed  - nextest 只跑变更影响测试(开发循环)"
	@echo "  check         - cargo check 全 workspace"
	@echo "  check-fast    - cargo check 单 crate:make check-fast C=<crate>"
	@echo "  watch         - 文件变更自动 check(需 cargo-watch)"
	@echo "  clean         - 移除全部构建产物(cargo clean)"
	@echo "  gc            - 清全部 profile 的 incremental/examples/tmp 与过期构建单元(默认 >7 天)"
	@echo "  gc-deep       - 同 gc,再清 target/debug/{build,deps}(磁盘告警时使用)"
