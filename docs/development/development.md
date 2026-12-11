# 开发指南

<p align="center">  <b>中文</b> · <a href="development.en.md">English</a>  </p>

> 构建、检查、测试与端到端门禁。项目约定（分层、注释规范、能力覆盖
> 检查表）见 [AGENTS.md](../../AGENTS.md)；测试分层与覆盖矩阵见
> [tests/COVERAGE.md](../../tests/COVERAGE.md)。

## 常用命令

```bash
make check                                            # cargo check --workspace
make check-fast C=core                          # 单 crate 快速类型检查
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                                # 或 make test-fast + make test-doc（nextest 并行加速）
./tests/run_all.sh functional                         # 能力覆盖层
./scripts/e2e.sh                                      # 端到端冒烟
```

examples 和 e2e 都走 `ZHUYE_MODEL=mock` 离线模型，不需要 API key。

`Makefile` 常用目标：`build`（release）、`run`、`headless`、`check`、`check-fast C=<crate>`、`test`、`test-fast`、`test-doc`、`test-changed`、`dist`、`dist-dry`、`dmg`、`gc`、`gc-deep`（注意 `make install` 调用 `scripts/build.sh` 时未传 `--install`，安装二进制请直接运行 `./scripts/build.sh --install`）。

## crate 命名约定

crate 目录名 = Cargo 包名 = 功能名，不带品牌前缀；每个 crate 的 `[lib] name` 固定为 `zhuye_<功能>`（门面包 `facade` 的 lib 名为 `zhuye`），因此 Rust 源码里的 `use zhuye_core::…` / `use zhuye::…` 不受包名影响。新增 crate 必须显式写 `[lib] name`（裸包名如 `core` 与标准库同名，默认 lib 名会冲突）。二进制名（`zhuye`、`zhuye-*-server` 等）、Python 分发名 `zhuye-py` / 模块 `zhuye_py` 不变。

## 支持的构建与测试平台

| 维度 | 支持范围 | 说明 |
|---|---|---|
| **核心工具链** | Rust stable **1.89+**（edition 2024） | workspace MSRV 要求；运行库与 CLI 全平台同源编译 |
| **SDK 运行时与开发门槛** | Python **≥ 3.10** / Node.js **≥ 18** | 双 SDK 均为零第三方运行时依赖 |
| **支持编译与打包的目标** | `aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-pc-windows-msvc`、`aarch64-pc-windows-msvc` | macOS 可用 `./scripts/build.sh --dist --target=x86_64-apple-darwin` 交叉编译；Windows 通过 Git Bash + MSVC 运行构建/打包脚本 |
| **CI 跨平台回归矩阵** | [`ci.yml`](../../.github/workflows/ci.yml)（配置 `paths-ignore: ['**.md', 'docs/**']`：`ubuntu-latest` check / fmt / clippy / test / docs / SDK + `macos-latest`、`windows-latest`、`windows-11-arm` 跨平台测试）；[`docs-gate.yml`](../../.github/workflows/docs-gate.yml)（文档/插件表、发版目录、覆盖计数、SDK 文档同步与过期表述门禁常驻运行） | 见 `.github/workflows/` |

## 编译缓存与磁盘清理

- **调试符号轻量化**：根 `Cargo.toml` 已将 `dev`/`test` 下外部依赖设为 `debug = 0`，工作区 crate 默认 `debug = "line-tables-only"`（panic 仍保留精确文件与行号，体积与链接明显更轻量）；如需 `lldb` 单步查看局部变量，临时传入 `CARGO_PROFILE_DEV_DEBUG=2 cargo build ...` 即可。
- **全局 `sccache`（推荐，跨仓共享）**：因 `[profile.dev]` 已设置 `incremental = false`（`[profile.release-fast]` 仍保留 `incremental = true`），可在用户全局 `~/.cargo/config.toml` 中设置 `[build] rustc-wrapper = "sccache"` 与 `[env] SCCACHE_CACHE_SIZE = "15G"`，让本仓与关联仓库共享编译缓存（切勿写入受 git 跟踪仓库的 `.cargo/config.toml`）。
- **格式化规范**：CI 门禁执行 `cargo fmt --all -- --check`（全仓约 1–2 秒），请勿使用会改变代码风格的第三方格式化器。
- **自动与手动清理**：Cargo 1.100+ 使用 `target/*/build/<crate>/<hash>/` 布局。日常可执行 `make gc`（清理 `incremental` 与超过 7 天的过期构建单元，可通过 `GC_DAYS=1` 调整），磁盘告警时执行 `make gc-deep`；全局 `~/.cargo` 缓存可在 `~/.cargo/config.toml` 中启用 `[cache] auto-clean-frequency = "3 days"`。

## 更多入口

| 入口 | 内容 |
|------|------|
| [AGENTS.md](../../AGENTS.md) | 项目概览、开发流程检查表、验证矩阵、约定 |
| [tests/COVERAGE.md](../../tests/COVERAGE.md) | 「能力 × 覆盖层」映射矩阵 |
| [tests/live/README.md](../../tests/live/README.md) | 免费模型配置、模型发现与实模型演练说明 |
| [release.md](release.md) | SDK 发版流程（PyPI / npm） |
| [eval-baseline.md](eval-baseline.md) | 评测基线、离线/网关测试与回归门禁 |
| [scripts/](../../scripts/) | `bench.sh` / `package_plugin.sh` / `check_brand_names.py` / `release_sdk.sh` / `discussion_smoke.sh` / `e2e.sh` 等辅助脚本 |
