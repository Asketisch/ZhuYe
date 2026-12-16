# 烛夜

<p align="center"><img src="res/logo.png" alt="烛夜官方 logo" width="180"></p>

<p align="center">“折烛夜一花，倾与二君子尝。”<br><sub>——《纂异记·嵩岳嫁女》</sub></p>

<p align="center">
  <b>中文</b> · <a href="README.en.md">English</a>
</p>

<p align="center">
  <a href="https://github.com/Asketisch/ZhuYe/actions/workflows/ci.yml"><img src="https://github.com/Asketisch/ZhuYe/actions/workflows/ci.yml/badge.svg" alt="CI 状态"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue?style=flat-square" alt="许可证：Apache-2.0"></a>
  <a href="#系统与架构支持"><img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-2ea44f?style=flat-square" alt="支持平台"></a>
  <a href="#系统与架构支持"><img src="https://img.shields.io/badge/arch-x86_64%20%7C%20arm64-2ea44f?style=flat-square" alt="支持架构"></a>
  <a href="https://pepy.tech/projects/zhuye"><img src="https://static.pepy.tech/personalized-badge/zhuye?period=total&units=international_system&left_color=grey&right_color=brightgreen&left_text=PyPI%20installs" alt="PyPI 安装量"></a>
  <a href="https://www.npmjs.com/package/zhuye"><img src="https://img.shields.io/npm/dt/zhuye?style=flat-square&label=npm%20installs" alt="npm 安装量"></a>
  <a href="https://github.com/Asketisch/ZhuYe/releases/latest"><img src="https://img.shields.io/github/downloads/Asketisch/ZhuYe/total?style=flat-square&label=release%20downloads" alt="Release 总下载量"></a>
  <a href="https://github.com/Asketisch/ZhuYe/stargazers"><img src="https://img.shields.io/github/stars/Asketisch/ZhuYe?style=flat-square&label=stars" alt="GitHub Stars"></a>
</p>

烛夜是一个用 **Rust** 编写的 **AI agent 运行时框架**。把它嵌进你的产品后，agent 就能在你的产品里读写代码、调用工具、调度模型并协作完成复杂任务。

它不是现成的终端编程助手——装好的产品是房子，烛夜是用来盖房子的框架底盘。

## 核心能力

| 能力 | 能做什么 | 更多细节 |
|---|---|---|
| **一套引擎，三种用法** | 支持作为 Rust 库直接嵌入、通过命令行单轮运行，或经 Python / TypeScript SDK 常驻调用；业务代码里的函数注册后就能直接让模型调用 | [SDK 指南](docs/guides/sdk.md) |
| **多模型与智能切换** | 原生接入 Anthropic、OpenAI、Ollama、Google AI（Gemini）及 OpenAI 兼容网关；按模型自动匹配提示词，提供策略路由（`sticky` / `rotate` / `usage` / `expiry_first`）、意图分级与自适应熔断，额度耗尽或异常时自动切换凭据/模型档位 | [提示词](docs/specs/prompts.md) · [模型路由](plugins/model-routing/README.md) · [智能切换](plugins/smart-switch/README.md) |
| **长会话与成本优化** | 接近上下文上限时先本地裁剪、必要时再生成摘要；超长工具输出自动截断或落盘按需按行定位读取（`spill-locator`）；支持按需开启提示词缓存保温，按预期收益自动续热 | [特性与边界](docs/architecture/features.md) · [配置说明](docs/guides/configuration.md) |
| **长期记忆与偏好** | 按项目、用户和 agent 隔离存放长期记忆，每轮按当前提问按需召回并支持并发租约巩固（`memory-curator`）；agent 学到的用户偏好需经确认后才生效 | [记忆机制](#长期记忆机制) |
| **多 Agent 编排** | 内置同步/异步子代理、互不干扰的并发侧通道（含 `/btw` 旁白只读问答与盲测对比 `arena`），以及多角色讨论、团队任务、条件并行 DAG 流水线和目标模式 | [架构详解](docs/architecture/architecture.md) |
| **可组合插件扩展** | 单个插件可打包命令、子代理、技能、Hooks、MCP 服务（HTTP 传输支持 PKCE S256 OAuth）与 WASM 工具并支持热重载；内置默认启用可逆脱敏、交付物汇总、旁白、盲测、技能策展、计量与受限代码编排等扩展插件 | [插件指南](docs/plugins/overview.md) |
| **三层安全护栏** | 权限审批（含参数编辑再授权 `ApproveEdited`）+ Hooks 拦截改写（16 类事件、9 类具体决策）+ 系统级沙箱（macOS Seatbelt / Linux Landlock，支持出站域名白名单与严格网络门控），配合防提示注入、出站/流式可逆脱敏与审计日志 | [工具与 Hooks](docs/specs/tools-and-hooks.md) · [脱敏说明](docs/specs/sanitize.md) |
| **断点恢复与稳定协议** | 会话全程以 JSONL 落盘，支持按 ID、最近会话或序号续跑与分叉；对外采用冻结的 Protocol v0（只增不改），SDK 遇新事件自动降级 | [CLI 参考](docs/guides/cli.md) · [协议规范](sdks/PROTOCOL.md) |

## 家族项目

| 项目 | 简述 | 开源地址 |
|---|---|---|
| ZhuYe-CLI | 跑在终端内的ZhuYe Harness | https://github.com/Asketisch/ZhuYe-CLI |
| ZhuYe-Desktop | 跨平台的桌面端 ZhuYe Harness | https://github.com/Asketisch/ZhuYe-Desktop |

## 系统与架构支持

| 平台 | 独立 CLI（[Releases](https://github.com/Asketisch/ZhuYe/releases)） | Python / TS SDK | 沙箱与最低依赖 |
|---|---|---|---|
| **macOS** Apple Silicon (`arm64`) | `.dmg` | Wheel (`arm64`) · `zhuye-darwin-arm64` | **Seatbelt** 沙箱完整支持 |
| **macOS** Intel (`x86_64`) | `.dmg` | Wheel (`x86_64`) · `zhuye-darwin-x64` | **Seatbelt** 沙箱完整支持 |
| **Linux** `x86_64` | `.tar.gz` | Wheel (`x86_64`) · `zhuye-linux-x64` | **Landlock ABI v3 + seccomp**；glibc ≥ 2.35 |
| **Linux** `arm64` | `.tar.gz` | Wheel (`aarch64`) · `zhuye-linux-arm64` | **Landlock ABI v3 + seccomp**；glibc ≥ 2.39 |
| **Windows** `x86_64` | `.zip` | Wheel (`win_amd64`) · `zhuye-win32-x64` | 原生运行；**bash OS 文件/网络沙箱暂未接入** |
| **Windows** `arm64` | `.zip` | Wheel (`win_arm64`) · `zhuye-win32-arm64` | 原生运行；**bash OS 文件/网络沙箱暂未接入** |

<details>
<summary>完整矩阵（Target Triple · 预编译插件覆盖 · 构建方式 · 沙箱细节）</summary>

| 操作系统 | CPU 架构 | Target Triple | 独立 CLI | Python / TS SDK | 预编译插件 | 运行环境与系统沙箱说明 |
|---|---|---|---|---|---|---|
| **macOS** | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `.dmg` | Wheel (`arm64`) · `zhuye-darwin-arm64` | 全部 5 个（`memory-distill` 含 Metal） | **Seatbelt** 沙箱完整支持（含敏感目录只读 deny 规则） |
| **macOS** | Intel (`x86_64`) | `x86_64-apple-darwin` | `.dmg`（`macos-15` 交叉编译） | Wheel (`x86_64`) · `zhuye-darwin-x64` | 全部 5 个（`memory-distill` `--cpu-only`） | **Seatbelt** 沙箱完整支持 |
| **Linux** | `x86_64` | `x86_64-unknown-linux-gnu` | `.tar.gz`（glibc ≥ 2.35） | Wheel (`x86_64`) · `zhuye-linux-x64` | 全部 5 个（`computer-use` 需 glibc ≥ 2.39） | **Landlock ABI v3 + seccomp** 沙箱（不支持嵌套路径 deny，可配 `strict_paths`） |
| **Linux** | `arm64` (`aarch64`) | `aarch64-unknown-linux-gnu` | `.tar.gz`（glibc ≥ 2.39） | Wheel (`aarch64`) · `zhuye-linux-arm64` | 全部 5 个（glibc ≥ 2.39） | **Landlock ABI v3 + seccomp** 沙箱 |
| **Windows** | `x86_64` | `x86_64-pc-windows-msvc` | `.zip` | `win_amd64` Wheel · `zhuye-win32-x64` | 全部 5 个（`.tar.gz` + `.zip`） | 原生运行；**bash OS 文件/网络沙箱暂未接入**（强隔离请用 macOS / Linux） |
| **Windows** | `arm64` | `aarch64-pc-windows-msvc` | `.zip`（`windows-11-arm`） | `win_arm64` Wheel · `zhuye-win32-arm64` | `kms` / `shell` / `git-tools` / `computer-use`（`.tar.gz` + `.zip`）；`memory-distill` 暂处于第二阶段验证 | 原生运行；**bash OS 文件/网络沙箱暂未接入** |

</details>

- **其它系统与架构（如 Linux `musl` / Alpine）**：可使用 **Rust 1.89+**（edition 2024）从源码构建（`make build` 或 `scripts/dist/build.sh --release`）；SDK 未命中预置二进制时按 `options.bin` → `ZHUYE_BIN` → `PATH` 回退加载本机 `zhuye`。
- **SDK 宿主运行时门槛**：Python SDK 需 **Python ≥ 3.10**；TypeScript SDK 需 **Node.js ≥ 18**。更多分发与沙箱细节见 [docs/guides/cli.md](docs/guides/cli.md)、[docs/guides/sdk.md](docs/guides/sdk.md) 与 [docs/architecture/features.md](docs/architecture/features.md)。

## 预编译插件与扩展

以下独立二进制插件随每次 GitHub Release 自动产出多平台/架构的独立压缩包，按本机操作系统与架构下载 `.tar.gz` 后即可通过 `zhuye plugin install <archive>.tar.gz --scope user` 直装（Windows `.zip` 需先手动解压后安装目录）；其余平台直链与源码路径见下方折叠矩阵，各插件亦可从对应源码目录自行构建：

<!-- BEGIN:PLUGIN_PREBUILT_ZH -->
| 插件 | 版本 | 说明 | 快捷下载 |
|---|---|---|---|
| [**kms**](plugins/kms/README.md) | `0.1.0` | 本地 Markdown 知识库（多 wiki 分页、grep 检索、dream 洞见固化） | [tar.gz（macOS arm64）](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**shell**](plugins/shell/README.md) | `0.1.0` | 常驻交互式 shell 会话池（后台启动、增量读输出、stdin 写入、kill） | [tar.gz（macOS arm64）](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**git-tools**](plugins/git-tools/README.md) | `0.1.0` | git 工作流工具集（分支/PR/diff 探测、checkpoint 快照与 Stop 自动存档） | [tar.gz（macOS arm64）](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**computer-use**](plugins/computer-use/README.md) | `0.1.0` | 屏幕截取与键鼠控制（xcap + enigo，macOS 需授屏幕录制与辅助功能权限） | [tar.gz（macOS arm64）](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) |
| [**memory-distill**](plugins/memory-distill/README.md) | `0.1.0` | 端侧 GGUF 小模型记忆沉淀与两阶段语义整理（推荐 LFM2.5-350M-GGUF） | [tar.gz（macOS arm64）](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) |

<details>
<summary>全部平台下载直链矩阵（源码路径 · macOS / Linux / Windows）</summary>

| 插件 | 版本 | 源码路径 | macOS | Linux | Windows | 说明 |
|---|---|---|---|---|---|---|
| [**kms**](plugins/kms/README.md) | `0.1.0` | [`plugins/kms/`](plugins/kms/) · [`kms`](crates/integrations/kms) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-kms-0.1.0-aarch64-pc-windows-msvc.zip) | 本地 Markdown 知识库（多 wiki 分页、grep 检索、dream 洞见固化） |
| [**shell**](plugins/shell/README.md) | `0.1.0` | [`plugins/shell/`](plugins/shell/) · [`shell`](crates/integrations/shell) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-shell-0.1.0-aarch64-pc-windows-msvc.zip) | 常驻交互式 shell 会话池（后台启动、增量读输出、stdin 写入、kill） |
| [**git-tools**](plugins/git-tools/README.md) | `0.1.0` | [`plugins/git-tools/`](plugins/git-tools/) · [`git-tools`](crates/integrations/git-tools) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-git-tools-0.1.0-aarch64-pc-windows-msvc.zip) | git 工作流工具集（分支/PR/diff 探测、checkpoint 快照与 Stop 自动存档） |
| [**computer-use**](plugins/computer-use/README.md) | `0.1.0` | [`plugins/computer-use/`](plugins/computer-use/) · [`computer-use`](crates/integrations/computer-use) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-x86_64-pc-windows-msvc.zip) · arm64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-computer-use-0.1.0-aarch64-pc-windows-msvc.zip) | 屏幕截取与键鼠控制（xcap + enigo，macOS 需授屏幕录制与辅助功能权限） |
| [**memory-distill**](plugins/memory-distill/README.md) | `0.1.0` | [`plugins/memory-distill/`](plugins/memory-distill/) · [`memory-distill`](crates/integrations/memory-distill) | [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) · [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) | [x64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) · [arm64](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) | x64: [tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) / [zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) | 端侧 GGUF 小模型记忆沉淀与两阶段语义整理（推荐 LFM2.5-350M-GGUF） |

</details>

> 仓库共含 **16** 个插件目录（除上述 5 个预编译独立插件外，另含本地构建的 `browser`、`code-search`、示例 `plugin-demo` 与 8 个门控/进程内插件），完整索引与源码/安装方式见 [plugins/README.md](plugins/README.md) 与 [docs/plugins/overview.md](docs/plugins/overview.md)。
<!-- END:PLUGIN_PREBUILT_ZH -->

## 快速开始与三种用法

> 环境要求：从源码构建需要 **Rust 1.89+**（edition 2024）；如果只使用 Python / TypeScript SDK，直接安装对应包即可（内置二进制）。

### 1. 一分钟离线体验

先编译 CLI，并用自带的 `mock` 离线模型跑通一轮（不联网、不耗费额度）：

```bash
cargo build -p cli
ZHUYE_MODEL=mock ./target/debug/zhuye exec "hello"
```

连接真实模型时，设置 `OPENAI_API_KEY` 或 `ANTHROPIC_API_KEY`（或在 `~/.zhuye/config.toml` 中配置模型组）即可。事件以纯 JSONL 流输出到 `stdout`，日志输出到 `stderr`（`zhuye exec | jq` 不会被日志污染）。

### 2. 按场景选择接入方式

| 接入方式 | 适合什么场景 | 安装 / 入口 |
|---|---|---|
| **进程内嵌入（Rust）** | 主程序就是 Rust，希望零子进程开销直接驱动引擎 | `zhuye` crate（`Zhuye::builder(...)`） |
| **Headless 单轮（CLI）** | 脚本、CI 或自动化流水线，跑完一轮就退出并消费 JSONL | `zhuye exec "..."` |
| **常驻会话（Python / TS SDK）** | 嵌入 Python / Node.js 产品，多轮共享上下文，把本地函数暴露为模型工具 | Python：[`pip install zhuye`](https://pypi.org/project/zhuye/)（零第三方依赖）<br>TS：[`npm install zhuye`](https://www.npmjs.com/package/zhuye)（API 同构） |

### 3. 最小示例

**进程内嵌入（Rust）**

```rust
use zhuye::{Submission, Zhuye};

let agent = Zhuye::builder("mock").workspace(".").build()?;
let mut stream = agent.submit(Submission::user_input("hello")).await;
while let Some(event) = stream.next().await {
    let _ = event;
}
```

**Headless 单轮（CLI）**

```bash
ZHUYE_MODEL=mock ./target/debug/zhuye exec "重构这个模块"
```

**常驻会话与宿主工具（Python SDK，TypeScript 用法同构）**

```python
from zhuye import ZhuyeAgent, ToolOutput, ContentBlock

agent = ZhuyeAgent.spawn()
agent.register_tool(
    "get_weather", "查询城市天气",
    {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
    lambda args: ToolOutput(
        content=[ContentBlock(type="text", text=f"{args['city']} 晴")],
        is_error=False, metadata={}, elapsed_ms=0,
    ),
)
for ev in agent.submit("北京天气如何?"):
    if ev["msg"]["type"] == "turn_complete":
        break
agent.close()
```

更多 SDK 用法与协议细节见 [docs/guides/sdk.md](docs/guides/sdk.md)。

## 长期记忆机制

| 维度 | 工作方式 |
|---|---|
| **分层存储** | **项目记忆**放在工作区 `.zhuye/agent-memory/<agent>/`（可随仓库共享）；**用户记忆**放在烛夜数据目录（跨项目复用）。两者按 agent 隔离，主文件为 `MEMORY.md`，较长主题可拆入 `topics/` |
| **按需召回** | 配置记忆作用域后，引擎按当前提问筛选最相关的片段注入（上限 8,000 字符）；无主题文件且内容较少时直接全量注入 |
| **自主维护** | agent 可通过 `memory` 工具读取、写入和整理条目（读默认自动放行，写需审批），也兼容人工直接编辑 `MEMORY.md` |
| **偏好确认门** | agent 从对话中观察到的用户偏好默认处于待定状态，须由用户执行 `zhuye preference accept <key>` 确认后才会注入后续会话 |
| **存储与统计** | 默认使用纯 Markdown 文件；可按需启用 SQLite 后端（支持 FTS5 全文检索与版本管理）；开启会话记录器后会尽力汇总读写次数 |

## 测试与评测

| 脚本 | 测什么 | 是否调用真实模型 | 说明与输出 |
|---|---|---|---|
| `./scripts/release/workflow.sh` | 交互式顺序测试工作台（`[1-9]` 直选） | 否 | 日常按需抽检与发版前多系统全量测试统一入口（详见下方）；不要求每次日常改动全量运行 |
| `./scripts/release/verify_all.sh` | 发布新 Tag 前的多系统 GitHub Actions 顺序全量预检 | 否 | 依次执行静态/文档、`host-rust`、`host-e2e`、macOS 双架构打包、Docker Linux x64 / Windows xwin 打包、Nightly 离线质量与产物校验（日志写 `target/verify-all/`） |
| `./scripts/release/release_preflight.sh` | 发版前单机快速静态（`--fast`）或全量（`--full`）检查 | 否 | 可配合 `--docker` 联动 Kiri 跨平台检查 |
| `./tests/run_all.sh functional` | 功能覆盖与双 SDK 绑定 | 否（`mock` 模型，零费用） | CI 必过功能门禁 |
| `tests/live/run.sh` | 真实流式响应下的协议形状、事件顺序、用量与工具调用配对 | 是（需配凭据与配额） | 不设 `ZHUYE_LIVE=1` 时跳过不发请求；详见 [实模型测试说明](tests/live/README.md) |
| `tests/eval/run_quality.sh` | 固定任务集上「基线 vs 候选」二进制的成对质量与成本评测 | 是（需配凭据与配额） | 报告写 `target/eval-quality/report.json`，门禁写 `gate.json`（默认 `observe` 只记录不报错） |

**发布新 Tag 前的本地全量顺序预检（推荐人工发版前执行，日常开发无需全跑）：**

```bash
./scripts/release/workflow.sh             # 打开 [1-9] 直选菜单（选 [1] 顺序跑完汇总，[6] 断点续跑）
./scripts/release/verify_all.sh           # 或直接顺序执行全部离线阶段（支持 --ci-only / --from / --keep-going）
```

正式打 Tag 与发布流水线详见 [docs/development/release.md](docs/development/release.md)（`./scripts/release/create_tag.sh`）。

**运行实模型协议演练：**

```bash
ZHUYE_LIVE=1 \
ZHUYE_LIVE_BASE_URL=<provider-endpoint> \
ZHUYE_LIVE_API_KEY=<api-key> \
ZHUYE_LIVE_MODELS=<model-id-1,model-id-2> \
bash tests/live/run.sh
```

**运行成对质量评测：**

```bash
export ZHUYE_EVAL_BASELINE=/path/to/baseline-zhuye
export ZHUYE_EVAL_CANDIDATE=/path/to/candidate-zhuye
export ZHUYE_EVAL_MODEL=<provider-model-id>
export ZHUYE_EVAL_BASE_URL=<openai-compatible-endpoint>
export ZHUYE_EVAL_API_KEY=<api-key>
export ZHUYE_EVAL_REPETITIONS=3
bash tests/eval/run_quality.sh
```

## 文档

| 分类 | 文档 | 内容 |
|---|---|---|
| 用法 | [docs/guides/cli.md](docs/guides/cli.md) | CLI 子命令与参数参考 |
| 用法 | [docs/guides/sdk.md](docs/guides/sdk.md) | Python / TypeScript SDK、PyO3 与自定义工具协议 |
| 用法 | [docs/guides/configuration.md](docs/guides/configuration.md) | `config.toml` 配置项、热重载与环境变量 |
| 能力 | [docs/architecture/features.md](docs/architecture/features.md) | 完整特性清单、默认开关与已知边界 |
| 能力 | [docs/specs/tools-and-hooks.md](docs/specs/tools-and-hooks.md) | 内置工具、权限审批与 Hooks 规范 |
| 能力 | [docs/specs/prompts.md](docs/specs/prompts.md) | 按模型匹配提示词与自定义覆盖 |
| 架构 | [docs/architecture/architecture.md](docs/architecture/architecture.md) | 架构详解（6 层目录、协议契约、状态转移） |
| 架构 | [docs/architecture/plan-mode.md](docs/architecture/plan-mode.md) | Plan mode 协议与只读门禁设计 |
| 插件 | [docs/plugins/overview.md](docs/plugins/overview.md) | 插件使用（内置插件清单、状态与排障） |
| 插件 | [docs/plugins/dev-guide.md](docs/plugins/dev-guide.md) | 插件开发指南（含 manifest 与 WASM/WIT 规范） |
| 插件 | [docs/plugins/marketplace.md](docs/plugins/marketplace.md) | 插件市场格式与发布分发 |
| 安全 | [docs/specs/sanitize.md](docs/specs/sanitize.md) | 输出脱敏、PII、Prompt Guard 与可逆隐私屏蔽 |
| 安全 | [SECURITY.md](SECURITY.md) | 安全策略与漏洞报告流程 |
| 研发 | [docs/development/development.md](docs/development/development.md) | 开发、测试与工具链环境 |
| 研发 | [docs/development/release.md](docs/development/release.md) | CLI、插件与双 SDK 发版矩阵（PyPI / npm） |
| 研发 | [docs/development/eval-baseline.md](docs/development/eval-baseline.md) | 真实任务评测基线与前后对比 |

## 许可

本项目（含引擎、CLI 与 Python / TypeScript SDK）均采用 [Apache-2.0](LICENSE) 协议。仓库地址：<https://github.com/Asketisch/ZhuYe>。

## 联系与安全

- **联系邮箱**：`song.jobmail@gmail.com`
- **安全漏洞披露**：请勿公开提交 Issue / PR，详见 [SECURITY.md](SECURITY.md)
