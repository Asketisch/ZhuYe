# memory-distill —— 本地端侧 GGUF 记忆沉淀与语义整理插件

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

独立发布插件（不随主 `zhuye` 引擎二进制同步分发），CLI 与桌面端共同支持：利用 `llama-cpp-2` + 本地小模型（推荐 `LiquidAI/LFM2.5-350M-GGUF`，约 209 MiB）在后台异步沉淀长期记忆、补全中英文检索锚点，并以「BM25 预聚簇 → 小模型语义裁决」完成去重合并与冲突提醒。

**读侧零延迟**：本插件不拦截输入前钩子，对话召回继续使用主引擎既有 `bm25` / SQLite FTS5，直接受益于写时富化的关键词锚点。

## 获取与安装（CLI 与桌面端通用）

插件安装后统一落盘到 `~/.zhuye/plugins/cache/`，配置统一读取 `~/.zhuye/config.toml` 的 `[plugins.config.memory-distill]`，**一次配置、CLI 与桌面端同步生效**。

### 方式 A：下载独立插件发布包（推荐，免本地 CMake 编译）

从 GitHub Releases（随主版本 `v*` 与插件独立版本 `plugin-memory-distill-v*` 同步作为独立附件发布）按本机平台/架构下载对应的 `.tar.gz`（支持 `aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`、`x86_64-pc-windows-msvc`，Windows 亦提供 `.zip`），**可直接用归档直装**：

<!-- BEGIN:PLUGIN_DOWNLOADS_ZH -->
| 平台 | 架构 | 格式 | 下载链接（当前版本 `v0.1.0`） |
|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz) |
| macOS | Intel (`x86_64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-apple-darwin.tar.gz) |
| Linux | `x86_64` | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-unknown-linux-gnu.tar.gz) |
| Linux | `arm64` (`aarch64`) | `.tar.gz` | [📦 下载](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-aarch64-unknown-linux-gnu.tar.gz) |
| Windows | `x86_64` | `.tar.gz` / `.zip` | [📦 .tar.gz](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.tar.gz) · [.zip](https://github.com/Asketisch/ZhuYe/releases/latest/download/zhuye-plugin-memory-distill-0.1.0-x86_64-pc-windows-msvc.zip) |
<!-- END:PLUGIN_DOWNLOADS_ZH -->

> 说明：Windows `arm64`（`aarch64-pc-windows-msvc`）当前处于第二阶段实验验证期（[`.github/workflows/release-plugin-memory-distill.yml`](../../.github/workflows/release-plugin-memory-distill.yml) 需手动触发 `include_windows_arm64` 验证），暂未纳入正式 Release 附件；如需在 Windows ARM64 设备使用，请参考下方「方式 B：从源码自行构建」。

```bash
zhuye plugin install ./zhuye-plugin-memory-distill-0.1.0-aarch64-apple-darwin.tar.gz --scope user
zhuye plugin enable memory-distill@inline
```

如需合并多个平台的独立包到同一共享插件目录（所有二进制分置于 `bin/<target-triple>/` 下互不冲突），分别解压叠加后安装目录即可，`zhuye` 会按当前 OS 与 CPU 架构自动选用对应二进制。

### 方式 B：从源码自行构建

需已安装 `cmake` 与 C++17 编译链（Apple Silicon 自动开启 Metal GPU 加速；纯测试可加 `--mock`）：

```bash
./scripts/plugins/build_memory_distill_plugin.sh                 # 构建二进制到 plugins/memory-distill/bin/<triple>/
zhuye plugin install plugins/memory-distill --scope user
zhuye plugin enable memory-distill@inline
```

可选构建参数：`--fast`（快速编译）、`--target <triple>`（指定/交叉编译目标）、`--cuda`、`--vulkan`、`--cpu-only`、`--static-stdcxx`（Linux 静态链接 `libstdc++`）、`--mock`、`--package`（打独立平台归档到 `dist/`）。

## 准备本地模型与配置

1. 按需下载推荐模型（或自行准备任意兼容 `llama.cpp` 的 GGUF 模型）：

```bash
./scripts/models/download_lfm_model.sh                          # 拉取 LFM2.5-350M-QAD-Q4_0.gguf (~209 MiB) 到 ~/.zhuye/models/
```

2. 在 `~/.zhuye/config.toml`（或在桌面端插件面板）配置模型路径：

```toml
[plugins.config.memory-distill]
model_path = "~/.zhuye/models/LFM2.5-350M-QAD-Q4_0.gguf"
write_mode = "staging"          # 推荐：待审候选箱确认后写入；设为 "auto" 则高置信度自动写入
auto_distill_on_turn = true     # TurnSettled 后异步沉淀
enrich_keywords = true          # 写时补充中英文检索锚点反哺 BM25/FTS5
auto_consolidate_every = 10     # 每沉淀 10 条生成一轮语义整理建议（0 = 关闭）
```

> [!WARNING]
> **模型许可说明**：插件代码自身采用 `Apache-2.0`，但推荐的 `LiquidAI/LFM2.5-350M-GGUF` 权重遵循 **`LFM Open License v1.0`**（年营收 ≥ \$10,000,000 美元的商业实体不得将其用于商业用途）。企业或高营收商用场景请在 `model_path` 中替换为 Apache-2.0 / MIT 协议的端侧 GGUF 小模型。

## MCP 工具（全名 `mcp__plugin:memory-distill@inline:memory-distill__<tool>`）

| 工具 | 说明 |
|---|---|
| `memory_distill_status` | 查看模型加载状态、硬件后端、记忆后端、待审计数与后台处理统计 |
| `memory_distill_extract` | 对指定文本或最新回合显式沉淀结构化事实（支持 `dry_run`） |
| `memory_distill_digest_session` | 读取会话 JSONL rollout 复盘沉淀长期经验与 `topics/*.md` 专题 |
| `memory_distill_consolidate` | 两阶段语义整理（BM25 预聚簇 → 小模型识别合并 / 冲突 / 缺失关键词） |
| `memory_distill_review` | 审阅待审候选箱：`list` / `approve` / `reject` |

## slash 命令

- `/memory-distill [digest|consolidate|status|extract <正文>]`
- `/memory-review [list|approve all|approve <id...>|reject <id...>]`
