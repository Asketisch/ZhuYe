# docker/ —— 跨平台 Docker 编译与门禁容器底座（三仓共用 SSOT）

> **何时读我**：修改跨平台测试容器镜像、`cargo-xwin` Windows MSVC 交叉检查工具链、缓存卷策略或容器入口时先读本篇。

## 目录职责

本目录为 `ZhuYe`、`ZhuYe-CLI`、`ZhuYe-Desktop` 三仓**唯一共享的容器底座**（下游仓库经各自 submodule 内的 `docker` 目录只读消费，镜像标签 `zhuye-cross-ci:ubuntu24.04-<arch>` 与公共缓存卷全局复用）：

| 文件 | 职责 |
|---|---|
| `Dockerfile` | 基于 `ubuntu:24.04`：集成 Rust stable + `x86_64/aarch64-pc-windows-msvc`、Clang/LLVM 20、`cargo-xwin` + `/opt/xwin` WinSDK、`sccache`、`cargo-nextest`、`cargo-audit`、Node 24、Python 3.12（`pyte`/`maturin`/`pillow`/`pytest`）、GPUI/CEF/Xvfb 依赖与 `unsquashfs` 解压版 `appimagetool`，以非 root 用户 `runner` 运行 |
| `compose.yml` | 定义 `ci-arm64` / `ci-amd64` 服务，按「仓库 × 架构」挂载独立 `target/` 卷，跨仓复用 `zhuye_ci_cargo_registry`、`zhuye_ci_cargo_git`、`zhuye_ci_sccache_<arch>` 与 `zhuye_ci_cef_<arch>` |
| `compose.submodule.yml` | 仅在 `ZhuYe-CLI` / `ZhuYe-Desktop` 下附加，将子模块自身的 `target` 隔离到独立命名卷（避免在主仓创建空目录） |
| `compose.core-sdk.yml` | 仅在 `ZhuYe` 主仓附加，持久化 `sdks/typescript/node_modules` |
| `entrypoint.sh` | 自动修正挂载卷所有权、按内存限流并发 `CARGO_BUILD_JOBS`、确保 `rsproxy` / `sccache` 配置并降权 `runner` 执行 |

## 使用约定

- **禁止在本目录挂载宿主机 `target/`**：宿主机为 Mach-O 缓存，容器为 ELF，必须使用 Compose 命名卷隔离。
- **非 root 硬约束**：下游 `desktop-host` 含 `0o444` / `set_readonly` 只读权限拦截测试，容器必须保留 `runner` 非 root 执行。
- 三仓各自通过自身 `scripts/release/docker_ci.sh` 调用本底座；更新本目录并合入 `ZhuYe/main` 后，下游同步 `zhuye-agent` 指针即可生效。
