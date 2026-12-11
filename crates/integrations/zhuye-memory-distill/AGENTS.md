# zhuye-memory-distill AGENTS.md

> **何时读我**:改动本地端侧 GGUF 记忆沉淀、两阶段语义整理、待审候选箱、本机 IPC 或 `plugins/memory-distill` 双二进制时,读本篇。

## 本 crate 是什么

基于本地 GGUF 小模型（推荐 `LiquidAI/LFM2.5-350M-GGUF`，接口模型无关）与 `llama-cpp-2` 的**写侧记忆沉淀与语义整理引擎**，对应独立发布插件 `plugins/memory-distill/`，**不进 SDK facade**，也不随主 agent 同步发版。

核心分工：**读侧零新增延迟**（继续由主循环经 `zhuye-bm25` / SQLite FTS5 召回），本 crate 专注：
1. `TurnSettled` 后异步读取本轮脱敏 rollout 对话，用 GBNF 约束解码沉淀结构化事实与中英文检索锚点（反哺既有 BM25/FTS5）；
2. 「`zhuye-bm25` 预聚簇 → 小模型语义合并/取代/冲突判定」两阶段整理；
3. 待审候选箱（`staging`，默认）与可选高置信自动写库（`auto`）。

## 核心文件导航

| 路径 | 一句话职责 |
|---|---|
| `src/lib.rs` | 错误类型 `DistillError`、统一调度器 `MemoryDistiller` 与模块导出 |
| `src/config.rs` | 从 `ZHUYE_PLUGIN_CONFIG_JSON` 与 `ZHUYE_MEMORY_DISTILL_*` 合并解析配置 |
| `src/engine/` | `DistillEngine` 抽象、`llama.rs`（`local-llm` feature 门控：单线程懒加载/空闲卸载/GBNF）与 `mock.rs`（离线测试） |
| `src/rollout_window.rs` | 从 `zhuye-rollout` 读取指定 turn 或整会话对话窗口并经 `zhuye-sanitize` 脱敏 |
| `src/pipeline/schemas.rs` | 专为 350M 优化的浅层 JSON Schema 与强类型结构 |
| `src/pipeline/format.rs` | 写时关键词锚点幂等富化格式化（`关键词: ...`） |
| `src/pipeline/distill.rs` | 回合/文本/整会话事实沉淀流水线 |
| `src/pipeline/consolidate.rs` | `zhuye-bm25` 预聚簇 + 语义合并/取代/冲突检测 |
| `src/store_bridge.rs` | 对接 `zhuye-memory` 双后端（File/SQLite），自动写禁止复活墓碑 |
| `src/staging.rs` | `~/.zhuye/memory-distill/staging/` 候选与整理建议箱（原子写 + 审阅批准） |
| `src/ipc.rs` | `$ZHUYE_HOME/run/memory-distill-endpoints/` 每实例本机 IPC（Unix 0600 / Windows 回环 token） |
| `src/mcp.rs` | MCP JSON-RPC 2.0 派发、`tools_json()` 清单与后台沉淀队列 |
| `src/bin/zhuye-memory-distill-server.rs` | 常驻 MCP stdio server + IPC listener |
| `src/bin/zhuye-memory-distill-hook.rs` | 轻量 `TurnSettled` Hook 客户端（无 C++ 依赖，永远 `exit 0`） |

## 本地契约与同步点

- **重依赖严格 feature 门控**：`llama-cpp-2` 仅在 `local-llm` feature 下启用（`default = []`）；`zhuye-memory-distill-hook` 在打包脚本中以 `--no-default-features` 单独构建，不得引入任何 C++/llama 链接。
- **build.rs 链接补挂**：macOS + `local-llm` 时 build.rs 把 clang compiler-rt（`libclang_rt.osx.a`）补挂给链接器 —— llama.cpp Metal 后端 ObjC 的 `@available` 检查引用 `___isPlatformVersionAtLeast`，rustc `-nodefaultlibs` 链接不会自动带上它（libSystem 也不导出）；该补挂仅对 bin 目标生效，改动 build.rs 时不得移除。
- **模型无关与许可隔离**：代码中不得硬编码特定权重路径或捆绑模型文件；默认推荐参数（`temp=0.1`、`top_k=50`、`repeat_penalty=1.05`）均可经配置覆盖。
- **stdout 绝对纯净**：`zhuye-memory-distill-server` 启动即把 `llama.cpp` 与 `tracing` 日志导到 `stderr`，stdout 只允许出现行分隔 JSON-RPC 响应。
- **LFM2 混合架构状态清理**：每次推理前必须调用 `ctx.clear_kv_cache()`（底层调 `llama_memory_clear(mem, true)`）清空递推/卷积与注意力状态，杜绝跨请求污染。
- **Hook 永远 fail-open 退出 0**：`zhuye-memory-distill-hook` 通过 300ms 短超时向本机 IPC 投递；daemon 未启动、队列满、超时或解析异常均写 stderr 后输出 `{"decision":"allow"}` 并显式 `exit(0)`，绝不触发 `ShellHook` fail-closed 拦截回合。
- **写侧唯一权威链与墓碑保护**：所有正式写入必须经 `store_bridge` 调 `zhuye_memory::MemoryEditor` / `SqliteMemoryStore::apply_changes` / `FileMemoryStore::save_topic`；`Auto` 模式写入 SQLite 时必须保持 `revive = false`，用户删除的墓碑条目只能由人工 `staging -> approve` 显式重建。
- **脱敏先于推理与落盘**：对话上下文送入小模型前、以及条目写入前均须过 `zhuye_sanitize::redact_string`。

## 禁止事项

1. 不得把 `zhuye-memory-distill` 加进 `[workspace.dependencies]` 或 SDK facade。
2. 不得在 Hook 路径添加阻塞式 `UserPromptSubmit` 模型推理，以免拖慢主对话 TTFT 或破坏缓存前缀。
3. 不得在插件仓内提交任何 `.gguf` 权重或二进制构建产物。

## 深入阅读

- [crates/integrations/AGENTS.md](../AGENTS.md) —— 外部系统接入层契约
- [docs/architecture/features.md](../../../docs/architecture/features.md) —— 形态判断决策矩阵
- [plugins/memory-distill/README.md](../../../plugins/memory-distill/README.md) —— 安装、独立发布与模型许可说明
