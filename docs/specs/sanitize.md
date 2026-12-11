# 输出脱敏(Sanitize)

<p align="center">  <b>中文</b> · <a href="sanitize.en.md">English</a>  </p>

> 实现见 `zhuye-tools/src/sanitize/mod.rs` 与
> `zhuye-sanitize`(独立 pattern 库);配置 schema 见
> `zhuye-config/src/schema/mod.rs::SanitizeSection`。

## 1. 目的

工具输出 / rollout 持久化 / 遥测三处统一走 `Sanitizer`:在**离开进程
边界之前**把密钥类内容替换为占位,防止 API key、私钥等随 JSONL 落盘
或进入 LLM 上下文。

默认 marker 是 `[REDACTED]`。多数 pattern 会带上类型后缀写成
`[REDACTED:<type>]`,便于事后定位是哪种密钥;少数几个只替换值本身、
保留周边结构。

## 2. 默认 pattern(10 类)

按实际匹配顺序排列(`default_patterns()` 的返回顺序):

| id | 命中形态 | 替换 |
|---|---|---|
| `AWS_ACCESS_KEY` | `AKIA` / `ASIA` 前缀 + 16 位大写字母数字(共 20 位) | `[REDACTED:aws_key]` |
| `ANTHROPIC_KEY` | `sk-ant-…`(≥20) | `[REDACTED:anthropic_key]` |
| `OPENAI_KEY` | `sk-…`(≥20) | `[REDACTED:openai_key]` |
| `GITHUB_TOKEN` | `ghp_` / `gho_` / `ghs_` / `ghr_` / `ghu_` 前缀(≥30) | `[REDACTED:github_token]` |
| `PRIVATE_KEY_BLOCK` | `-----BEGIN … PRIVATE KEY-----` 整块 | `[REDACTED:private_key]` |
| `JWT` | `eyJ….eyJ….…` 三段 | `[REDACTED:jwt]` |
| `DB_URL` | `postgres://` / `postgresql://` / `mysql://` / `mongodb://` / `mongodb+srv://` / `redis://` / `amqp://` / `amqps://` 连接串(含凭据部分) | scheme 保留 + `[REDACTED]` |
| `SLACK_TOKEN` | `xox[abprs]-…` | `[REDACTED:slack_token]` |
| `BEARER_TOKEN` | `Bearer …`(大小写不敏感) | `Bearer [REDACTED]` |
| `KEY_ASSIGN` | `(key|token|secret|password|credential|passwd|pwd) = value` 赋值 | 键保留 + `[REDACTED]` |

后三类(`DB_URL` / `BEARER_TOKEN` / `KEY_ASSIGN`)用**裸 marker** ——
它们需要保留 scheme、`Bearer ` 前缀或键名,才能不破坏上下文可读性。

顺序敏感:具体 provider key 先于 `KEY_ASSIGN`;`ANTHROPIC_KEY` 先于
`OPENAI_KEY`(`sk-ant-…` 是 `sk-…` 的子集)。`KEY_ASSIGN` 的值字符类
排除 `[` `]`,保证 `[REDACTED]` 不会被二次匹配(Rust regex crate 无
look-around,用显式前缀捕获组代替)。

## 3. 配置(config.toml `[sanitize]`)

```toml
[sanitize]
enabled = true                          # 总开关
marker = "[HIDDEN]"                     # 自定义替换占位符(默认 [REDACTED])
disable_default_patterns = false        # 关闭默认 10 类(高级用户)
extra_patterns = [                      # 追加自定义 regex(命中即整段替换)
  "(?i)\\bmy_token\\s*=\\s*\\S+",
]
```

`marker` 是**前缀**而不是完整占位符:自定义成 `[HIDDEN]` 时,带类型的
pattern 写成 `[HIDDEN:aws_key]`,裸 marker 的 pattern 写 `[HIDDEN]`。

regex 编译失败启动即报错(fail-fast,不静默跳过)。

```toml
[sanitize]
enabled = true
marker = "[REDACTED]"
pii = "observe"              # "off" | "observe"(默认) | "enforce"(正文改写)
```

内置 5 条 PII 规则（`zhuye_tools::sanitize::pii`）：`PII_CN_ID_CARD`、`PII_CN_MOBILE`、`PII_EMAIL`、`PII_BANK_CARD`、`PII_IPV4`（`observe` 仅记入 `metadata.pii`，`enforce` 替换为 `marker`）。

## 4. 应用点

- 工具输出进上下文前(`ToolOutput` 序列化路径);
- rollout JSONL 写盘前（**先做密钥脱敏，再对超 16 KiB 的字符串字段截断**，见 `zhuye-rollout/src/redact.rs`）；
- 遥测日志 `~/.zhuye/traces/log/` 与 LLM trace(`~/.zhuye/traces/model-io/`)写盘前。

密钥**来源**侧的防护是另一层:MCP 子进程 `env_clear()` 只传白名单
env;credential 支持 env 引用而非明文落 config。两层叠加 —— 来源
不泄漏 + 出口兜底。

## 5. 提示注入检测(config.toml `[prompt_guard]`)

与上面的**输出侧**密钥脱敏互补,`zhuye-sanitize::prompt_guard` 在**不可信
文本进入模型上下文之前**做注入扫描。**F01 起默认开启**(此前为 opt-in)。
两个运行时接线点:

- **工具输出**(`ToolExecutionQueue::execute_single`,脱敏之后、
  PostToolUse 之前);
- **工具定义**(`ToolRegistry::register_with_source_floor` /
  `register_if_absent_with_floor`,外部源 MCP / plugin / runtime 工具
  注册期扫描 name+description;builtin 描述是编译期固定内容,不经此扫描)。

```toml
[prompt_guard]
enabled = true      # F01 起默认开启；显式关闭用 false
# env ZHUYE_PROMPT_GUARD=1/0 压开/压关,优先于 config
```

三档裁决(任一 block 命中 ⇒ Block;否则任一 review 命中 ⇒ Review):

- **Block** —— 典型注入指令("忽略之前所有指令"、窃取 system prompt、
  外传凭据):
  - 工具输出:整条替换为 guard 错误(规则码 + SHA-256 指纹),原文不
    进入模型上下文,`tool_call_end` 标记 `is_error=true`;
  - 工具定义:**拒绝注册**(fail-closed,注入话术不进入模型 schema)。
- **Review** —— 可疑但不确凿(角色接管话术、不可见字符):正文/定义
  原样保留,工具输出在 `metadata.prompt_guard` 标注 `verdict="review"` +
  规则码 + 指纹,供审计与 `[provenance]` 上层裁决消费（`[provenance].mode
  = "enforce"` 时可拦截携带污点的可疑输出）;工具定义放行注册但计数标注。
- **Allow** —— 未命中,输出不变。

明确**不适用**于用户亲手敲的直接指令(那是权限层的事);`UserPromptSubmit`
hook 与本层互不替代。指纹算法与 audit 日志 / rollout 一致
(SHA-256 小写 hex),支持"哪条输入触发了哪次拦截"的跨层关联。
两侧裁决计数进 `zhuye_sanitize::guard_stats::GuardStats`(定义侧在
registry、输出侧在 queue,共享同一实例),通过 `Op::QueryGuardStats` →
`EventMsg::GuardStats` 暴露给外部 UI（如 `/status` 安全面板）。

## 出站与流式双向可逆脱敏（`privacy-masking`）

除上述**单向**工具输出与落盘脱敏之外，系统还默认挂载进程内 `RuntimePlugin` **`privacy-masking`**，通过 [`LlmTrafficTransform`](../../crates/abilities/zhuye-sanitize/src/traffic.rs) 契约对离机模型流量执行**会话级可逆替换**（单会话映射表上限 **4096** 条，可用 `privacy_status` 工具查看状态，并用 `safe_markers` 免除自定义 `[sanitize].marker` 被二次掩码）：

- **出站脱敏**：请求发送前，对文本块与历史消息中的工具参数统一扫描 `zhuye_sanitize::default_patterns` 密钥规则及 `zhuye_tools::sanitize::pii::default_pii_rules` 个人敏感信息规则，替换为仅驻留内存映射表的占位符 `{{PRIV_<KIND>_<ID>}}`（`allowlist` 与 `ignore_loopback_ip = true` 时的回环地址 `127.0.0.1` / `0.0.0.0` 按配置放行）。
- **流式还原**：单条流式通道通过 `StreamDeltaUnmasker` 与 `DelimitedPlaceholderBuffer` 跨 SSE chunk 及 UTF-8 边界无损缓冲并还原占位符；工具派发前经 `unmask_tool_args` 在 `ToolExecutionQueue` 内存中还原真实参数，落盘 rollout 仍保留脱敏态。
- **防漏二次复检**：`block_unmasked_leak = true`（默认）时对出站文本执行二次扫描，若仍检出未屏蔽明文密钥则触发 `TrafficTransformError` 并 **fail-closed 阻断请求**。

可通过 `[plugins.config.privacy-masking]` 细粒度调节开关，或通过 `[plugins].disabled_plugins = ["privacy-masking"]` 整体卸载（详见 [configuration.md](../guides/configuration.md)）。
