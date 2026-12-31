**何时读我**:你要新增 / 修改 provider、调整模型能力标志、路由与凭据池、免费模型判定,或改动 mock provider 的离线行为时,先读本篇。

# llm —— 模型客户端与 provider

## 本 crate 是什么

所有模型 provider 的抽象与实现所在：`ModelClient` trait 定义在此，各 provider 实现成 `providers/` 下模块；同层承载凭据池、路由策略、配额/成本护栏逻辑。不碰协议层 `Submission` / `EventMsg`，也不直接读配置文件（由 `config` builder 装配）。

## 本地契约

- 额度轮询仅在成功且取得有效额度数据时更新耗尽冷却；查询失败或缺数据不得当作恢复；用量记账与冷却阈值判定统一收敛在 `QuotaTracker::record_usage_and_evaluate`；实验性 `RoleBinding` / `CapabilitySlots` 在 `routing.rs` 经 `#[cfg(feature = "experimental")]` 门控。
- OpenAI 兼容流支持多种缓存读取/写入字段，缓存分段必须按 `TokenUsage` 输入子集口径汇总。

### 1. provider 注册与能力宣言

- provider 实现放 `providers/` 下实现 `ModelClient`（`client.rs`）；`providers/mod.rs` 只放共享 helper（版本段拼接、SSE 校验）。
- 能力走 `capabilities.rs` 的 `Capabilities` 标志位（`tool_use` / `prompt_caching` / `extended_thinking` / `vision` / `json_mode` / `system_blocks`），`core` 据此注入 cache breakpoint、thinking 与多块 system；身份用 `ProviderKind` 强枚举表达，不退回裸字符串比较。
- 多凭据走 `registry.rs` 的 `ModelRegistry`（`CredentialPool` 加权轮询 + 三元组 `(provider, label, Option<model_id>)` 冷却 + `ProviderCircuitRegistry` 熔断器）；计费族由 `billing/mod.rs` 统一声明。
- 有模型清单 API 的 provider 必须实现 `ModelClient::list_models`（openai / responses / ollama / anthropic / google 已实现；404/405 返回 `Ok(None)`，其余如实报错），与 `zhuye models list` 及 GUI 直连口径一致。

### 2. 内联 System 消息折叠与 usage 归一口径

- 发 wire 前各 provider 必须调 `ChatRequest::fold_system_messages`（`src/request.rs`），把中途注入的内联 `System` 按序折叠进顶层 `system` 块，避免严格网关报 HTTP 400 或 Anthropic 静默丢弃；幂等，全 `System` 消息列表保持原样，空白丢弃。
- **usage 协议不变式**：`ChatEvent::Usage.input_tokens` 含全部输入，`cached_tokens` / `cache_write_tokens` 均为其**子集**。Anthropic 线缆的 `input_tokens` 不含缓存分段，适配器上报前必须调 `zhuye_protocol::TokenUsage::fold_cache_segments(raw_input, cached, cache_write)` 折入（OpenAI / Responses / Google 原生已含，无需折入）；新增线缆不含分段者须折入并补 `cached ≤ input` 回归测试。

### 3. 新增 provider 的三处同步点

| 同步点 | 落点 |
|---|---|
| 凭据写入入口 | `zhuye login` 子命令的 provider 枚举（`crates/runtime/cli/src/commands/login.rs`） |
| 配置段 | `docs/guides/configuration.md` 的 provider 段说明 + `config` schema |
| 模型清单入口 | `zhuye models` 子命令（`crates/runtime/cli/src/commands/models.rs`） |

### 4. mock provider 是离线门禁基础设施

`providers/mock.rs` 是 `ZHUYE_MODEL=mock`、examples 与 SDK 冒烟地基，契约不得静默破坏：
- 由 `ZHUYE_PROVIDER=mock` 或 `ZHUYE_MODEL` 为 `mock`/`mock/...` 注册，免 key 零网络；`ZHUYE_MOCK_SCRIPT` 指向 JSONL（每行对应一次模型调用，支持文本、`tool_batch` 与分片参数）。
- 脚本耗尽或未配回退到带可辨识标记的固定回复；路径不存在或全部行解析失败时首次调用显式报错。
- **唯一例外**：带 `metadata["warm_replay"]="true"` 的保温重放请求（`src/cache_warming.rs`）**不消耗脚本行**也不触发 `config_error`，但仍记入 `recorded_requests()`。

### 5. prompt cache 保温决策（数字在此，调度在 core）

- `src/cache_warming.rs` 为零 I/O 纯决策函数：`evaluate` 按期望收益判定，`effective_ttl_secs` / `refresh_delay_secs` 给刷新节奏（阈值 $0.05、空闲延续概率 0.15、窗口 60/30 分钟）；全零 `CacheObservation` 直接 skip（`no_cache_hits`）。调度器在 `core`（`CacheWarmingScheduler`）。
- `ModelClient::warming_replayable` 默认 `true`；Anthropic 对显式 thinking（`Enabled{budget_tokens}`）覆写为 `false`（1-token 重放会被拒绝）；新增有 `max_tokens` 约束字段的 provider 须同步覆写。

### 6. SSE 首部 BOM 必须先剥离（eventsource-stream 上游缺陷）

- `src/providers/mod.rs` 的 `strip_sse_bom` 在字节层剥离首部 UTF-8 BOM（兼容 BOM 跨 chunk 边界拆分），OpenAI / Responses / Google / Anthropic 四个 provider 的 `stream_sse` 统一经它再喂 `EventStream`。
- 原因：eventsource-stream 0.2.3 在首块以 U+FEFF 开头时用 `&string[1..]` 切在 3 字节字符内部直接 panic（RUSTSEC-2026-0733，上游尚无修复版本）。BOM 剥离须留在本 crate 内，直到上游发布修复版本后再连同豁免一起移除。
- 包装流以 `Pin<Box<_>>` 持内层流：`EventStream` 要求底层流 `Unpin`，用 `async_stream` 生成的流不满足该约束。

### 7. Google(Gemini) 线格式的三个非显然差异

`src/providers/google.rs`：
- `functionResponse` 按**工具名**而非 `call_id` 配对（线缆无 call_id，`From<ChatRequest>` 扫描前序 `tool_calls` 映射；流侧合成 `call_<序号>` 永不上 wire）。
- `functionCall.args` 整块到达（无增量分片，发射 `ToolUseStart` + 一次性全量 `ToolUseDelta` 共用聚合路径）。
- SSE 无 `[DONE]` 哨兵，靠 `finishReason` 收尾（`MAX_TOKENS` → `MessageStopTruncated`，其余如 `SAFETY` 一律 plain stop）；官方端点走 `x-goog-api-key`，第三方 `base_url` 走 Bearer，显式 thinking 同样让 `warming_replayable` 返回 `false`。

## 核心文件导航

| 文件 | 一句话职责 |
|---|---|
| `src/auth.rs` | `CredentialAuthResolver`、`AuthRequestProfile`、`send_with_auth_retry`（401 单次强刷）与 Direct Responses 规范化 |
| `src/client.rs` / `src/request.rs` | `ModelClient` trait 定义与 `ChatRequest::fold_system_messages` |
| `src/cache_warming.rs` / `src/task_budget.rs` / `src/schema_fold.rs` / `src/structured_json.rs` | 保温纯决策、`TaskBudget` 原子预留结算、strict schema 折叠（`fold_schema_with_strict` 返回诚实 `effective_strict`、可选字段可空化）、结构化 JSON 统一原语（名称清洗 / 平衡括号提取 / 原始 Schema 校验 / 400 降级判定） |
| `src/capabilities.rs` / `src/model_catalog.rs` / `src/models_dev.rs` | 能力标志与 `ProviderKind`、`ModelInfo`、models.dev 跨厂商目录与磁盘缓存 |
| `src/output_budget.rs` / `src/reasoning_effort.rs` | 自适应输出预算与思考强度阶梯钳制（静态表 → models.dev） |
| `src/registry.rs` / `src/policy.rs` / `src/routing.rs` | 多凭据池注册表、角色 → slot 路由策略、动态选模 |
| `src/providers/` | 各 provider 实现（含 `cursor`/`cursor_pb`/`cursor_wire` Connect+Protobuf）与 `quota` helper；`strip_sse_bom` 统一剥离 SSE 首部 BOM 后再喂 `EventStream`；OpenAI/Responses 透传 `refusal` 为错误并清洗 `json_schema.name`，Google 保留原始 schema 约束，Anthropic 按 object 根避重名注入工具、隔离并行工具分片与散文、thinking 无调用方工具时改用 `auto` + 提醒，`ModelClient::complete()` 回传 `truncated` / `stop_reason` |
| `src/billing/` / `src/smart_switch.rs` | 计费六模块（`accounts`/`quota`/`spend`/`cooldown`/`circuit_breaker`/`credential`/`exhaustion`）与智能切换本体 |

- **模型元数据级联**：`provider 清单 live > 用户 override > 本 crate 静态表 > models.dev 目录`（`models_dev.rs` 只填 `None` 空缺）；目录取内嵌快照（`assets/api.json.gz`）与磁盘缓存（`$ZHUYE_HOME/cache/models-dev.json`）较新者，启动不联网。

## 禁止事项

- 不得绕过 `Capabilities` 声明能力，或把 `ProviderKind` 退化成裸字符串比较。
- 不得在 mock provider 加真实网络调用，或把固定回复改成无标记文案。
- 不得把 provider 专属凭据解析复制到 CLI 层；线缆 `input_tokens` 不含缓存段时不得原样透传（须先折入）。

## 深入阅读

- [docs/guides/configuration.md](../../../docs/guides/configuration.md) · [docs/subsystems/prompt-cache-and-compaction.md](../../../docs/subsystems/prompt-cache-and-compaction.md) · [docs/architecture/architecture.md](../../../docs/architecture/architecture.md) · [docs/guides/cli.md](../../../docs/guides/cli.md)
