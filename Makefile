# ── 烛夜(ZhuYe) Makefile ───────────────────────────────────────────────
.PHONY: build build-cranelift run headless test test-core test-fast test-doc test-changed check check-all check-fast watch clean gc gc-deep dmg dist dist-dry help install

BINARY_NAME := zhuye
INSTALL_DIR := /usr/local/bin
# gc 保留最近几天的 Cargo 1.100 构建单元与活跃增量会话（可用 `make gc GC_DAYS=1` 覆盖）
GC_DAYS ?= 3

## build: 以 release 模式编译(等价于 scripts/dist/build.sh --dry)
build:
	cargo build --release -p cli

## build-cranelift: 可选本地极速 debug 构建（需 nightly + rustc-codegen-cranelift）
build-cranelift:
	@if rustup component list --toolchain nightly --installed 2>/dev/null | grep -q cranelift; then \
		CARGO_PROFILE_DEV_CODEGEN_BACKEND=cranelift RUSTFLAGS="-Zcodegen-backend=cranelift" cargo +nightly build -Zcodegen-backend -p cli; \
	else \
		echo "未检测到 nightly cranelift 组件；如需启用请执行:"; \
		echo "  rustup component add rustc-codegen-cranelift-preview --toolchain nightly"; \
		exit 1; \
	fi

## run: 构建并打印 CLI 帮助(本仓库二进制无 TUI 子命令,TUI 在 Zhuye-CLI 仓库)
run: build
	./target/release/$(BINARY_NAME) --help

## headless: mock provider 跑一轮 headless 对话(离线自检)
headless: build
	ZHUYE_MODEL=mock ./target/release/$(BINARY_NAME) exec "noop"

## install: 构建 + 安装到 /usr/local/bin
install:
	scripts/dist/build.sh

## dmg: 构建 macOS DMG 安装包(dist/zhuye-<ver>-<triple>.dmg)
dmg:
	scripts/dist/build-dmg.sh

## dist: 构建并打包当前平台分发包到 dist/(DMG / tar.gz / zip)
dist:
	scripts/dist/build.sh --dist

## dist-dry: 预览 dist 打包命令(不实际执行)
dist-dry:
	scripts/dist/build.sh --dist --dry-run

## test: 跑全部测试(cargo test,全量兼容;--all-targets 与 CI 对齐)
test:
	cargo test --workspace --all-targets

## test-core: 快速验证核心运行时与工具链（nextest 并行）
test-core:
	cargo nextest run -p core -p tools -p llm -p session -p exec

## test-fast: 用 nextest 跑全部编译测试(进程级并行,更快;需 cargo-nextest;不含 doctest)
test-fast:
	cargo nextest run --workspace --all-targets

## test-doc: 仅跑全 workspace 文档测试(与 test-fast 互补)
test-doc:
	cargo test --workspace --doc

## test-changed: 只跑自上次提交以来受变更影响的测试(开发循环用)
test-changed:
	cargo nextest run --changed-since HEAD

## check: 全 workspace 快速检查(与 test/clippy 共用含 dev-deps 的单一依赖图，跳过 py 与 examples)
check:
	cargo check --workspace --exclude py --tests --bins

## check-all: 全 workspace 全目标检查(含集成测试/examples/py，与 CI 对齐)
check-all:
	cargo check --workspace --all-targets

## check-fast: 快速类型检查单个 crate(示例:make check-fast C=core)
check-fast:
	cargo check -p $(C)

## watch: 文件变更自动 check(需先 cargo install cargo-watch)
watch:
	cargo watch -x check

## clean: 移除构建产物(全清,等同于 `cargo clean`)
clean:
	cargo clean

## gc: 保留热增量、清冷会话与过期构建单元（适配 Cargo 1.100 v2 build-dir 布局，有界缓存）。
## - target/debug/incremental/<crate>-<hash>/: 保留每个活跃 crate 最新 1 个 s-* 会话，删更早会话；
##   整个目录超过 $(GC_DAYS) 天未更新则整目录回收；release / release-fast 的 incremental 全清。
## - target/*/examples 与 target/tmp 直接清空（释放数百 MB 非核心产物）。
## - target/*/build/<crate>/<hash>/ 按 mtime 回收超过 $(GC_DAYS) 天的过期单元。
gc:
	rm -rf target/release/incremental target/release-fast/incremental target/*/*/incremental
	rm -rf target/*/examples target/tmp target/*-*-*/tmp
	@if [ -d target/debug/incremental ]; then \
		for inc in target/debug/incremental/*; do \
			[ -d "$$inc" ] || continue; \
			if [ -n "$$(find "$$inc" -maxdepth 0 -mtime +$(GC_DAYS) 2>/dev/null)" ]; then \
				rm -rf "$$inc"; \
			else \
				ls -1dt "$$inc"/s-* 2>/dev/null | grep -v '\.lock$$' | sed '1d' | while IFS= read -r old; do \
					rm -rf "$$old" "$${old}.lock"; \
				done; \
			fi; \
		done; \
	fi
	@for d in target/*/build target/*/*/build; do \
		if [ -d "$$d" ]; then \
			find "$$d" -mindepth 2 -maxdepth 2 -type d -mtime +$(GC_DAYS) -exec rm -rf {} + 2>/dev/null || true; \
			find "$$d" -mindepth 1 -maxdepth 1 -type d -exec rmdir {} + 2>/dev/null || true; \
		fi; \
	done
	@echo "✅ pruned cold incremental sessions, examples/tmp, and build units older than $(GC_DAYS)d"

## gc-deep: 同 gc,再清空全部 debug 构建单元(包括热增量与全部 build/deps)。
## 下次构建外部依赖可由 sccache 快速回填,仅当磁盘告警时使用。
gc-deep: gc
	rm -rf target/debug/incremental target/debug/build target/debug/deps
	@echo "✅ removed target/debug/{incremental,build,deps} (外部依赖可由 sccache 快速回填)"

## help: 显示本帮助信息
help:
	@echo "可用目标:"
	@echo "  build           - 以 release 模式编译"
	@echo "  build-cranelift - 可选本地 nightly Cranelift 极速 debug 构建"
	@echo "  run             - 构建并打印 CLI 帮助(本仓库无 TUI 子命令)"
	@echo "  headless        - mock provider 跑一轮 headless 对话(离线自检)"
	@echo "  install         - 构建 + 安装到 $(INSTALL_DIR)"
	@echo "  dmg             - 构建 macOS DMG 安装包(dist/)"
	@echo "  dist            - 构建并打包当前平台分发包(DMG/tar.gz/zip)到 dist/"
	@echo "  dist-dry        - 预览 dist 打包命令(不实际执行)"
	@echo "  test            - cargo test --all-targets(全量兼容,与 CI 对齐)"
	@echo "  test-core       - nextest 快速验证核心运行时与工具链"
	@echo "  test-fast       - nextest 加速跑全部编译测试(需 cargo-nextest)"
	@echo "  test-doc        - 仅跑全 workspace 文档测试(cargo test --doc)"
	@echo "  test-changed    - nextest 只跑变更影响测试(开发循环)"
	@echo "  check           - cargo check --workspace --lib --bins(日常极速检查)"
	@echo "  check-all       - cargo check --workspace --all-targets(与 CI 对齐)"
	@echo "  check-fast      - cargo check 单 crate:make check-fast C=<crate>"
	@echo "  watch           - 文件变更自动 check(需 cargo-watch)"
	@echo "  clean           - 移除全部构建产物(cargo clean)"
	@echo "  gc              - 保留最新热增量并清理冷会话/examples/tmp 与 >$(GC_DAYS) 天过期构建单元"
	@echo "  gc-deep         - 同 gc,再全清 target/debug/{incremental,build,deps}(磁盘告警时使用)"
