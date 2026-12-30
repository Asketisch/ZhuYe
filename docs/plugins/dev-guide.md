# 烛夜插件开发指南(社区向)

<p align="center">  <b>中文</b> · <a href="dev-guide.en.md">English</a>  </p>

> 本指南面向**想为烛夜开发插件的所有开发者**,不要求熟悉烛夜内部实现。
> 从零开始跑通第一个插件,再按需深入各类能力与 WASM 组件。
> 插件使用视角(安装 / 启用 / 内置插件 / 排障)见
> [`overview.md`](overview.md);发布到市场见
> [`marketplace.md`](marketplace.md)。本文聚焦「怎么做」。

---

## 0. 30 秒了解插件是什么

烛夜插件 = 一个目录,里面放一个 `plugin.toml` manifest + 若干**能力
声明**(slash 命令 / 子代理 / 技能 / hook / MCP server / WASM 组件)。
装进烛夜后,这些能力挂进引擎:

- slash 命令变成用户可输入的 `/命令`;
- 子代理变成模型可调用的工具;
- 技能进入渐进披露目录(模型按需 `load_skill`);
- hook 在工具调用等事件点上做守卫或注入;
- MCP server 的工具并入模型可见工具集;
- WASM 组件以**进程内**方式提供同样的 hook / 工具(零子进程)。

运行中启用 / 禁用插件**不需要重启**(`[plugins]` 配置段热重载)。

---

## 1. 快速开始:5 分钟跑通第一个插件

### 1.1 写 manifest 与一个命令

```bash
mkdir -p my-first-plugin/commands
cd my-first-plugin

cat > plugin.toml <<'EOF'
name = "my-first"
version = "0.1.0"
description = "我的第一个烛夜插件"
commands = "./commands"
EOF

cat > commands/hello.md <<'EOF'
---
description: 打招呼
---
你好,$ARGUMENTS!这是来自插件的消息。
EOF
```

### 1.2 安装、启用、验证

```bash
# 安装(复制到 ~/.zhuye/plugins/cache 并登记;本地目录装为 my-first@inline)
zhuye plugin install /path/to/my-first-plugin

# 启用(写进 ~/.zhuye/config.toml 的 [plugins].enabled_plugins)
zhuye plugin enable my-first@inline

# 验证
zhuye plugin list
zhuye exec "/my-first:hello 烛夜"     # → 你好,烛夜!这是来自插件的消息。
```

> **重要**:本地安装会把插件目录**整个复制**到 `~/.zhuye/plugins/cache`,
> 安装后与工作目录脱钩。开发迭代的完整流程见 §5.3。

### 1.3 `plugin.toml` Manifest 字段表与占位符

顶层 manifest schema 定义于 `crates/resources/plugin/src/manifest.rs`：

| 字段 | 类型 | 说明 |
|---|---|---|
| `name` | string | 插件名（插件 id `<name>@<marketplace>` 的前段，会转为小写） |
| `version` | string | 语义化版本号（可选，缺省为空字符串） |
| `description` / `license` / `homepage` / `keywords` | string / list | 元数据，供 `zhuye plugin info` 展示 |
| `author` / `repository` | table | `{ name, email?, url? }` 与 `{ url?, ref?, sha? }` |
| `commands` / `agents` / `skills` | path / list | markdown 能力目录相对路径 |
| `hooks` | path / object / list | hook 声明路径（如 `"./hooks/hooks.json"`）或内联对象 |
| `mcp_servers` | path / inline table | MCP server 配置路径（如 `"./.mcp.json"`）或内联表 |
| `wasm_tools` | array of tables | `[[wasm_tools]]`：`path`、`name`、可选 `description` / `timeout_secs` |
| `prompt_contributors` | array of tables | `[[prompt_contributors]]`：`path`、可选 `section_id` / `placement`（`frozen_header` / `dynamic_reminder`） |
| `permissions` | table | `[permissions]`：`network_allowlist`（与宿主 `[plugins.wasm].http_allowlist` 取交集）、`persist_kv`（默认 `false`） |
| `dependencies` | string list | `"plugin"` 或 `"plugin@marketplace"`（`@版本约束` 后缀会被静默剥离） |
| `ui_hints` | table | `[ui_hints]` 下声明 `entries = [{ id, slot, label, description?, command? }]` |
| `user_config` | table of tables | `[user_config.<key>]` 配置项（`type`、`title`、`description`、`default`、`sensitive`、`min`、`max`、`multiple`） |

> 注意：`plugin.toml` 当前无论顶层还是嵌套对象均未启用 `deny_unknown_fields`，拼错键名会静默忽略。

命令 / hook / MCP server 声明支持占位符：`${PLUGIN_ROOT}`、`${PLUGIN_TARGET}`（Rust target triple）、`${PLUGIN_PLATFORM}`（`darwin-arm64` / `linux-x64` / `win32-x64` 等）、`${PLUGIN_OS}`、`${PLUGIN_ARCH}` 与 `${PLUGIN_EXE}`（Windows 为 `.exe`，其余为空）。当命令写为 `${PLUGIN_ROOT}/bin/<name>` 时，会自动按 `bin/<triple>/` → `bin/<platform>/` → 扁平 `bin/` 探测可执行文件。

### 1.4 热重载

会话进行中直接编辑 `~/.zhuye/config.toml` 的 `[plugins]` 段（`enabled_plugins` / `disabled_plugins` / `[plugins.config.<name>]`），运行中的会话会 diff 同步挂载 / 卸载，无需重启。（变更门控型内置插件或 `smart-switch` 的 `enabled_plugins` 需重启会话；代际重载行为见 §8。）

---

## 2. 选择能力:决策表

| 你想做的事 | 用哪种能力 | 备注 |
|---|---|---|
| 给用户一个 `/命令` 快捷方式(prompt 模板) | **commands** | 最简单;也可用「用户级命令目录」免插件(§3.1) |
| 给模型一个可调用的**子代理**(独立上下文) | **agents** | 一个 md 定义角色,自动生成 `call_<角色>` 工具 |
| 给模型**按需查阅的资料 / 操作手册** | **skills** | 模型经 `load_skill` 激活,支持 `tools` 标注 |
| 在**工具调用前后做守卫 / 审计 / 注入** | **hooks** | shell 脚本或 WASM 组件;fail-closed |
| 给模型**新工具**(需要外部进程 / 网络服务) | **mcp_servers** | 任意 MCP server,stdio / HTTP |
| 给模型**新工具**(纯计算、任何语言、进程内) | **wasm_tools** | WASM 组件,确定性超时 + 沙箱(§4) |

经验法则:**能用文件解决的就别写代码**(commands / skills / agents 都是
纯声明);需要执行逻辑时,优先 shell hook 或 MCP server;追求分发简洁、
跨语言、进程内性能时上 WASM。

---

## 3. 各能力教程

### 3.1 commands —— slash 命令

**目录约定**:`commands/` 下任意层级的 `*.md`。命令名 =
`<插件名>:<相对路径段>`,如 `my-first:hello`。

```markdown
---
description: 按语言生成项目骨架
---
请为 $1 语言创建项目骨架,参数总览:$ARGUMENTS
```

- `$ARGUMENTS` = 命令名后的全部参数;`$1`..`$9` = 逐个位置参数。
- 用户输入:`/my-first:skeleton rust 附加要求`。
- frontmatter 的 `description` 显示在命令列表。

**不想写插件?** 用户级命令目录更简单:把 `*.md` 放进
`<workspace>/.zhuye/commands/` 或 `~/.zhuye/commands/`（递归扫描子目录，
按**裸文件 stem** 注册，如 `/review args` 直达，避免不同子目录重名）。
命令索引在启动时挂载（`Op::RescanExtensions { commands: true }` 已通过 `CommandsRescanner` 接线，可实时重扫目录索引；skill 目录亦可用 `skills: true` 热重扫）；命令 Markdown
正文在每次展开时实时读盘，修改已有命令文件可立即生效。

### 3.2 agents —— 子代理

`agents/<名字>.md`(frontmatter + 正文 = system prompt):

```markdown
---
name: 代码评审员
description: 对当前 diff 做严格评审,输出阻塞项与建议
model: anthropic/claude-sonnet-4-5
tools: [read, grep]
---

你是资深评审。输出分两节:## 阻塞项、## 建议。
```

挂载后模型获得 `call_<角色>` 工具（role 由 `<插件名>:<stem>` 派生：将
`:` 替换为 `_`，保留 ASCII 字母/数字/`_`/`-` 及大小写，其余字符转 `_`，
上限 32 字符）。`tools` 是**白名单**:子代理只能用列出的父级工具,空 = 纯文本子代理。

### 3.3 skills —— 技能

`skills/<名字>/SKILL.md`:

```markdown
---
name: zhuye-release
description: 烛夜 SDK 发版流程(双端版本联动)
tools: [bash]
---

发版步骤:…(正文在模型 load_skill 后进入其上下文)
```

- frontmatter 必须同时包含 `name` 与 `description`;`triggers`(触发关键词)、
  `tools`(激活时追加的工具)、`mcp_collections`、`when`(YAML 键名为 `when:`，
  内部映射为 `when_paths` 关联文件 glob)、`version` 可选。
- **SKILL.md 不合规的插件技能会降级**(只用 manifest 元数据,无
  tools/triggers)并 warn —— 发布前请自查格式。
- 用户级 skills 目录 `<workspace>/.zhuye/skills/` 与
  `~/.zhuye/skills/` 无需插件,直接放目录。

### 3.4 hooks —— 事件守卫

`hooks.json`(外部 agent 风格):

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "bash",
        "hooks": [
          { "type": "command", "command": "./guard.sh", "timeout": 10,
            "env": ["MY_POLICY_URL"] }
        ]
      }
    ]
  }
}
```

**执行协议**(权威定义:`crates/abilities/hooks/src/shell.rs`):

- 事件 JSON(含 `kind` / 工具名 / 参数 / 结果)写入子进程 **stdin**;
- 子进程 **stdout** 返回决策 JSON,`decision` 字段:

| decision | 效果 |
|---|---|
| `allow` / JSON 对象缺 `decision` / 空输出 / 非 JSON(exit 0) | 放行(信息性输出不阻断) |
| `deny`(别名 `block`) | 拒绝,`reason` 展示给用户 |
| `ask` | 转人工确认,`reason` 作为提问 |
| `inject`(别名 `message`) | 注入系统提醒(`reason` 即内容) |
| `modify_args` | 改写工具入参（附 `args` JSON 对象；ShellHook / WASM / RemoteHook 均共用统一解析器） |
| `switch_model` | 模型生命周期切模(`BeforeModelCall` / `OnModelPoolExhausted`),附 `model_spec` / 可选 `effort` / `reason` |
| `cooldown_credential` | 将凭据置入冷却(`AfterModelCall`),附 `provider` / `label` / `duration_ms` / 可选 `quota_notice` |
| `emit_event` | 附带下发协议 `EventMsg` JSON（`event` 或 `payload` 键；支持 `PreToolUse` / `PostToolUse` / `PostToolUseFailure` / `UserPromptSubmit` / `AfterModelCall` / `TurnSettled`） |
| `filter_tools` | `BeforeModelCall` 中隐藏指定工具列表（`hide`），可选 `preserve_on_wrapup` |
| `rewrite_tool_output` | `PostToolUse` / `PostToolUseFailure` 改写文本输出与附加 metadata（失败场景保持 `is_error = true`） |
| `schedule_next_turn` | `TurnSettled` 结束后请求入队下一轮续跑（`input`、`reason`、`emit_wake`） |

> 全部 13 类 `HookDecision` 变体（含 `combined`）均由 `crates/abilities/hooks/src/decision.rs::parse_decision_json_value` 统一解析。

- **插件配置透传**:manifest 声明 `[user_config.<key>]` 且用户在 `[plugins.config.<name>]` 填值后,宿主自动填充 `default` 并做类型/边界校验,结果序列化注入环境变量 `ZHUYE_PLUGIN_CONFIG_JSON`（注意：标记 `sensitive = true` 的配置项会在该 JSON 中原文透传，供脚本读取凭据）。
- **生命周期事件名**:`hooks.json` 同时接受驼峰名（`BeforeModelCall` / `OnModelPoolExhausted` / `AfterModelCall` / `TurnSettled`）与下划线小写名（`before_model_call`、`on_model_pool_exhausted`、`after_model_call`、`turn_settled`）。
- **fail-closed**:超时 / 非零退出 → Deny(守卫不可用宁可拒绝)。
- `matcher` 作用于 `PreToolUse` / `PostToolUse` / `PostToolUseFailure`,支持 `*` / `?` 通配。
- **环境变量卫生**:`ShellHook` 继承全部**非敏感**父环境变量，仅默认剔除命中敏感模式的变量（`API_KEY` / `APIKEY` / `TOKEN` / `SECRET` / `PASSWORD` / `PASSWD` / `CREDENTIAL` / `PRIVATE_KEY` / `ACCESS_KEY` / `SESSION_KEY` / `AUTH`）;确需放行用 `env` 显式列名。

### 3.5 mcp_servers —— MCP server

`.mcp.json` 或内联 `[mcp_servers]` 声明（两者均支持 stdio 与 HTTP）:

```json
{
  "my-tools": {
    "command": "${PLUGIN_ROOT}/bin/my-server",
    "args": ["--mode", "strict"],
    "timeout_secs": 60
  }
}
```

- MCP 工具全名统一规整为 `^[A-Za-z0-9_-]{1,64}$` 后注入模型可见集：内部作用域键仍为 `plugin:<插件id>:<server>`，wire 名由 `mcp_tool_full_name` 生成（非法字符如 `:`/`@` 替换为 `_`，超长截断并追加散列后缀，例如 `mcp__plugin_xxx_<hash>__<工具>`）。
- **权限下限**:MCP 工具即使声明 `Auto` 也被抬到 `Prompt`(调用前需批准)；插件提供的 MCP server 固定 `oauth: None`（需要远程 OAuth PKCE 请配在 `config.toml` `[mcp_servers.<name>.oauth]`）。
- **进程隔离**:stdio 子进程清空环境凭据，只拿到 `HOME` / `PATH`、显式声明的 `env`，以及宿主透传的 `ZHUYE_PLUGIN_CONFIG_JSON`（如有配置）、`ZHUYE_HOME`、`ZHUYE_MEMORY_BACKEND` 与 `ZHUYE_ROLLOUT_BASE`。
- 修改 `[plugins.config.<name>]` 会随 `[plugins]` 同步，运行中修改 `config.toml` `[mcp_servers]` 配置段支持字段级热重载(只重启真变化的
  server)。

---

## 4. WASM 组件(多语言插件)

WASM 是面向社区的**进程内插件形态**:任何语言按一份契约产出单个
`.wasm` 文件,宿主进程内实例化 —— 零子进程、零 JSON-RPC 样板、确定性
超时、无文件系统 / 无网络 / 无环境变量的纯计算沙箱。

### 4.1 两种世界与版本策略

[`crates/resources/wasm/wit/plugin.wit`](../../crates/resources/wasm/wit/plugin.wit)（`package zhuye:plugin@0.1.0`）、[`crates/resources/wasm/wit/v0.2.0/plugin.wit`](../../crates/resources/wasm/wit/v0.2.0/plugin.wit)（`@0.2.0`）与 [`crates/resources/wasm/wit/v0.3.0/plugin.wit`](../../crates/resources/wasm/wit/v0.3.0/plugin.wit)（`@0.3.0`）共同定义以下世界，宿主自适应实例化（推荐新组件使用 `@0.3.0`）：

- **`zhuye-hook`**：`handle(event) -> result<string, string>` —— 事件 JSON 进，决策 JSON 出（支持 `action` / `decision` / `type` 三键与全部 13 类决策变体）；
- **`zhuye-tool`**：`describe() -> string`（返回工具声明 JSON，支持可选 `is_read_only` / `is_concurrency_safe` / `is_deferred` / `always_visible` / `timeout_ms` / `risk_level`）+ `invoke(args) -> result<string, string>`（返回 `ToolOutput` JSON：`content` / `is_error` 必填，`metadata` 缺省补 `{}`、`elapsed_ms` 由宿主计时，二者可省略）；
- **`zhuye-prompt-contributor`（`@0.3.0`）**：`contribute(context-json) -> result<string, string>` —— 在 `plugin.toml` `[[prompt_contributors]]` 声明挂载，支持 `frozen_header` / `dynamic_reminder` 位置策略；
- **`@0.2.0` / `@0.3.0` 有状态 `host-context`**：额外导入 `get-config()`（读取合并默认值与 `[plugins.config.<name>]` 后的校验 JSON，`sensitive` 字段不脱敏）与 `state-get` / `state-set` / `state-delete`（默认内存有界 KV，默认上限 64 键 / 64 KiB，可由 `[plugins.wasm]` 配置调优；仅当宿主 `persist_kv = true` 且插件 `[permissions].persist_kv = true` 时原子落盘）；
- **`@0.3.0` 受控 `host-http`**：默认 `DenyAll`，仅当宿主 `[plugins.wasm].http_allowlist` 与插件 `[permissions].network_allowlist` **交集**命中时允许发起受限出站 HTTP 请求；
- **Ed25519 签名校验**：可通过 `[plugins.wasm].trust_mode`（`off` / `optional_verified` / `require_signature`）与 `trusted_public_keys` 强制校验 `.wasm.sig.json` 旁路清单。

**版本演进策略**：
- `@0.x` 期间允许 additive 演进（新增 world 或可选导出）；破坏性变更升主版本并保持旧世界文件共存；
- `@0.1.0` 无状态纯沙箱组件继续无缝向后兼容；未知主版本显式报错（不 panic、不静默降级）；
- 沙箱约束保持不变：除 `@0.2.0` `host-context`（`get-config` 与内存 KV）外，组件依然**无文件系统、无网络、无 OS 环境变量**读取权限。

ABI 刻意选 **JSON 字符串进出**（而非细粒度 WIT record）：动态语言作者无需生成强类型绑定即可参与。

### 4.2 Rust 最小组件

```
my-wasm-plugin/
├── Cargo.toml          # 独立项目(加 [workspace] 空表防误入主 workspace)
└── src/lib.rs
```

```toml
[package]
name = "my-hook"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[dependencies]
wit-bindgen = "0.40"

[workspace]
```

```rust
wit_bindgen::generate!({
    // path 指向仓库内的 WIT 契约目录（crates/resources/wasm/wit 或其 v0.2.0 子目录）；分发时拷贝同结构即可
    path: "path/to/crates/resources/wasm/wit",
    world: "zhuye:plugin/zhuye-hook@0.1.0",
});

struct MyHook;

impl Guest for MyHook {
    fn handle(event: String) -> Result<String, String> {
        Ok("{\"decision\":\"deny\",\"reason\":\"周末禁止执行写操作\"}".to_string())
    }
}

export!(MyHook);
```

构建与声明:

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
# 产物 target/wasm32-wasip2/release/my-hook.wasm → 放进插件 bin/
```

```toml
# plugin.toml
[[wasm_tools]]
path = "bin/my-tool.wasm"
name = "my_tool"
```

```json
// hooks.json 条目(command 对象里用 wasm 字段替代 command)
{ "type": "wasm", "wasm": "${PLUGIN_ROOT}/bin/my-hook.wasm", "timeout": 10 }
```

### 4.3 其他语言

| 语言 | 工具链 | 成熟度 |
|---|---|---|
| Rust | wit-bindgen 0.40（`wasm32-wasip2` target，见下锁定矩阵） | 生产可用（本仓已验证） |
| TypeScript / JS | jco（componentize-js） | 接口兼容，未经本仓验证 |
| Python | componentize-py | 接口兼容，未经本仓验证 |
| Go | tinygo + wasm-tools | 接口兼容，未经本仓验证 |

契约语言无关 —— 任何能产出**组件模型 `.wasm`** 的工具链均可实现；可用 `zhuye plugin new <name> --template <declarative|wasm-rust|mcp>` 快速生成脚手架，并用 `zhuye plugin validate <path> [--strict]` 静态校验未知字段、越界路径与默认值约束。

### 4.4 安全、超时与工具链矩阵（务必理解）

- **确定性超时**：每次导出调用默认 30s（epoch 中断强制截断，hooks.json `timeout` 可覆盖）；超时立即截断 → hook **Deny** / tool `is_error = true`（fail-closed）。
- **沙箱边界**：组件无文件系统、无网络、无 OS 环境变量、除时钟与 `@0.2.0` `host-context`（配置/内存 KV）外无其它宿主能力（纯计算；需 IO 请用 MCP server 或 shell hook）。
- **权限基线**：WASM 工具与 MCP 工具同基线 —— 声明 `Auto` 不生效，一律 `Prompt`（调用前需用户批准）。
- **决策 fail-closed**：组件返回 `Err` / trap / 超时 / 非法 JSON / 非 JSON 对象一律 **Deny**（合法 JSON 对象省略 `action` / `decision` 默认 **`Allow`**）。
- **工具链矩阵锁定**：宿主 `wasmtime 36.0.24`（`wasmtime-wasi 36.0.24`）↔ guest `wit-bindgen 0.40`（产 `wasi 0.2.3` 组件）。组件模型的 WASI 接口小版本要求精确匹配，升级必须宿主与组件同步。

---

## 5. 调试

### 5.1 插件没生效?

按顺序检查:

1. `zhuye plugin list` —— id 是否在列、`enabled` 是否为 true;
2. `~/.zhuye/config.toml` 的 `[plugins].enabled_plugins` 是否含
   `name@marketplace` 全名;
3. stderr 找 `plugin` 相关 warn(单类能力失败不阻断其他类);
4. 插件 id 的 `<name>` 部分取 manifest 的 `name` 字段,目录名可以不同
   (先例:插件目录为 `plugin-demo`,其 manifest `name = "demo"`,启用写
   `demo@inline`);路径声明必须存在(预留路径 warn 不阻断);
5. WASM:由 `ZhuYe-Plugins` 中的 `scripts/build_plugin_demo_wasm.sh` 产物放入
   `bin/` 目录;加载失败会以 RegisterError 显式报错。

### 5.2 常见错误速查

| 现象 | 原因 |
|---|---|
| 命令输入 `/demo:hello` 无展开 | 命令名漏了插件前缀;或插件未启用 |
| hook 每次都 Deny 但脚本没毛病 | 非 JSON / 非零退出 fail-closed;先手跑脚本核对输出与退出码 |
| MCP 工具没出现 | server 启动失败(stdio 初始化超时 / 命令不存在),看 stderr warn |
| WASM 工具加载失败 | 非 zhuye 世界 / 工具链矩阵不匹配 / 文件损坏;挂载期显式报错 |
| SKILL.md 被降级 | frontmatter 缺 `name` / `description` |

### 5.3 本地开发工作流(安装是缓存复制)

本地安装把插件目录**复制**到 `~/.zhuye/plugins/cache/inline/<name>/<version>/`,
安装后与工作目录脱钩 —— 改源码目录的文件**不会**自动生效。两种迭代方式:

```bash
# 方式 A(推荐):每次改动后重装,先卸旧再装新
zhuye plugin uninstall my-first@inline --yes
zhuye plugin install ./my-first-plugin

# 方式 B(快速):直接改缓存里的文件,命令正文每次展开实时读盘
vi ~/.zhuye/plugins/cache/inline/my-first/0.1.0/commands/hello.md
```

注意:同一 `id@scope` 重复 `install` 会报「已安装」,需先 `uninstall`、
或升 `version` / 换 scope 再装。`plugin.toml`、`hooks.json` 与能力目录结构
变更必须走方式 A 重新安装(缓存内直接改文件仅对纯正文内容生效)。

---

## 6. 发布到 Marketplace

marketplace = 一个仓库里的 `.claude-plugin/marketplace.json`(JSON),
列出多个插件条目与来源:

```json
{
  "name": "my-tools",
  "owner": { "name": "me", "url": "https://example.com" },
  "plugins": [
    {
      "name": "my-formatter",
      "description": "格式化插件",
      "source": { "source": "github", "repo": "me/my-formatter", "ref": "v1" },
      "category": "devtools"
    }
  ]
}
```

用户侧:

```bash
zhuye plugin marketplace add my-tools --from github --repo me/my-tools
zhuye plugin install my-formatter@my-tools
zhuye plugin enable my-formatter@my-tools
```

来源支持 `github` / `git` / `url` / `file` / `directory` 五种（移除
`directory` 源的 marketplace 时仅清理元数据并保留你的源目录，详见
[`marketplace.md`](marketplace.md)）。

### 6.1 从 `ZhuYe-Plugins` Release 分发的独立插件:直装

独立插件（`shell` / `kms` / `git-tools` / `computer-use` / `memory-distill` / `code-search` / `browser` / `plugin-demo`；以及桌面端专属 `remote-connect`）统一托管在 [**Asketisch/ZhuYe-Plugins**](https://github.com/Asketisch/ZhuYe-Plugins)，由 `ZhuYe-Plugins` 的 `scripts/package_plugin.sh` 按平台打成 `zhuye-plugin-<name>-<ver>-<triple>.tar.gz`（跨平台声明/WASM 插件使用 `any` 目标），随各自 `<plugin>-v<ver>` tag 发布并附 `SHA256SUMS.txt`，同时写入浮动 `catalog` Release 的 `plugins-index.json`。用户不必手动挑平台附件或传 `--repo`：

```bash
zhuye plugin install-release shell                                  # 默认从 Asketisch/ZhuYe-Plugins catalog 索引直装
zhuye plugin install-release shell --tag shell-v0.1.0 --triple x86_64-unknown-linux-gnu
```

选包、宿主兼容校验（CLI 会拒绝不含 `"cli"` 的 `desktop` 专属包）、下载与校验实现都在引擎 crate（`zhuye_plugin::release`）：有正式版时只在正式版里择优；附件**必须**对照同一 Release 的 `SHA256SUMS.txt` 校验，缺清单或摘要不一致一律拒绝。

---

## 7. 测试建议(插件作者)

插件仓库的 Rust 部分建议:

- 纯函数(参数替换、状态机、解析)用 **property-based 测试**
  (`proptest`)探索手写用例盲区 —— 本仓 `protocol` / `tools`
  / `compact` 各有现成范例(`mod proptests`);
- 覆盖率用 `cargo llvm-cov --summary-only`(基线 80%+);
- hook 决策 JSON 请按 §3.4 的字段表写**正反用例**(非法 JSON / 非零退出
  / 超时 → fail-closed `Deny`;合法 JSON 对象缺 `decision` 默认 `Allow`)。

## 8. 版本兼容须知

- **wire 协议 v0 冻结**:引擎与 SDK / 客户端之间只做 additive 演进,
  旧插件与旧客户端不因新增能力破坏。
- **插件 manifest 向后兼容**:旧版烛夜对新字段(如 `[[wasm_tools]]`)
  静默忽略;你的插件在新旧版本上都安全。
- **WASM 工具链矩阵锁定**（`wasmtime 36.0.24` ↔ `wit-bindgen 0.40`，见 §4.4）：宿主升级会同步声明，组件按锁定版本构建即可。
- **`user_config`** 声明的配置经 `[plugins.config.<name>]` 注入宿主
  (ShellHook 与插件 MCP server 走 `ZHUYE_PLUGIN_CONFIG_JSON` 环境变量,
  `@0.2.0` WASM 组件走 `get-config()`),字段类型 / 边界由宿主校验;未填值时
  回落 `default`（标有 `sensitive = true` 的字段会原文透传）。
- **受控 UI 插槽（`[ui_hints]`）**：`plugin.toml`（或 `RuntimePlugin::ui_hints()`）可声明 `[[ui_hints.entries]]`，仅限挂载到宿主桌面端预定义槽位（`slot = "extension_center"` / `"composer_menu"` / `"telemetry_tab"` / `"sidebar_panel"` / `"status_bar"` / `"command_palette"` / `"tool_result_card"` / `"settings_panel"`），包含 `id` / `slot` / `label` 与可选 `description` / `command`，不允许注入任意 UI 组件。
- **代际隔离热重载**：`reload_plugins_v2` 在 `plugin` 中默认实现 `PluginReloadMode::DeferredForActiveSessions` 与 `SessionGenerationState`；核心会话循环经 `SessionTurnLifecycle`（`session` 的 `PluginTurnLifecycleHook`）在回合开始 / 结束时调用 `begin_session_turn` / `finish_session_turn`：回合进行中的会话钉在旧代际，挂起的热重载只在该会话在途计数归零且全部会话空闲时应用。
- **进程内 `RuntimePlugin` 扩展面**：除 tools / hooks / 后台任务外，`PluginContributions` 还支持声明 `PromptSectionContributor`（向冻结或动态系统提示词槽贡献段落）、`LlmTrafficTransform`（双向流量变换及 `StreamDeltaUnmasker` 跨 chunk 流式还原）、`InteractionSource`（挂起人机交互水合源，如 `PlanModePlugin`）、`GoalSnapshotSource`（只读目标状态快照，如 `GoalModePlugin`）、`OpHandler`（协议 `Op` 插件分派处理器）以及 `PromptCacheInvalidator` / `prompt_tool_descriptions` 提示词工具描述覆写接口；`bundled_plugin_enabled_with_profile` 统一判定 `[plugins].profile`（`standard` / `pure`）下的启用决策。

---

## 9. 参考与样例

- 参考手册(字段级):[`overview.md`](overview.md)
- marketplace 发布:[`marketplace.md`](marketplace.md)
- 完整样例插件:[Asketisch/ZhuYe-Plugins `plugin-demo`](https://github.com/Asketisch/ZhuYe-Plugins/tree/main/plugins/plugin-demo)(五类目录能力 + WASM 组件,
  `ZhuYe-Plugins` `scripts/build_plugin_demo_wasm.sh` 一键构建)
- WASM 契约：[`@0.1.0 plugin.wit`](../../crates/resources/wasm/wit/plugin.wit) · [`@0.2.0 plugin.wit`](../../crates/resources/wasm/wit/v0.2.0/plugin.wit)（规范与版本策略见本文第 4 节）
- hook 决策协议权威:[`crates/abilities/hooks/src/shell.rs`](../../crates/abilities/hooks/src/shell.rs)
