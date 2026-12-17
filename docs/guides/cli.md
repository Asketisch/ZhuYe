# CLI 参考

<p align="center">  <b>中文</b> · <a href="cli.en.md">English</a>  </p>

> `zhuye` 二进制的子命令全量一览与用法。单一 `zhuye` 二进制由
> `cli` crate 产出,共 26 个顶层子命令,**不含 `tui` 子命令**
> (TUI 已拆至独立仓库 [ZhuYe-CLI](https://github.com/Demon1019/ZhuYe-CLI) /
> [ZhuYe-Desktop](https://github.com/Demon1019/ZhuYe-Desktop)),
> **也没有 `import` 子命令**。
> 每个命令的完整参数以 `zhuye <命令> --help` 为准。

## 安装与支持平台

预编译 `zhuye` 二进制在 [GitHub Releases](https://github.com/Asketisch/ZhuYe/releases) 随每个 `v*` 版本发布，亦可随 Python / TypeScript SDK（`pip install zhuye` / `npm install zhuye`）开箱自带或从源码（**Rust 1.89+**，edition 2024）编译：

| 操作系统 | CPU 架构 | Target Triple | GitHub Release 归档 | 基线与构建方式 |
|---|---|---|---|---|
| macOS | Apple Silicon (`arm64`) | `aarch64-apple-darwin` | `.dmg`（Finder 拖拽或 `install.sh`） | `macos-15` 原生构建 |
| macOS | Intel (`x86_64`) | `x86_64-apple-darwin` | `.dmg`（Finder 拖拽或 `install.sh`） | `macos-15` 交叉编译 |
| Linux | `x86_64` | `x86_64-unknown-linux-gnu` | `.tar.gz` | `ubuntu-22.04`（glibc ≥ 2.35） |
| Linux | `arm64` (`aarch64`) | `aarch64-unknown-linux-gnu` | `.tar.gz` | `ubuntu-24.04-arm`（glibc ≥ 2.39） |
| Windows | `x86_64` | `x86_64-pc-windows-msvc` | `.zip` | `windows-latest`（MSVC） |
| Windows | `arm64` | `aarch64-pc-windows-msvc` | `.zip` | `windows-11-arm`（MSVC） |

- 其它目标（如 Linux `musl` / Alpine）：运行 `cargo build --release -p cli` 或 `./scripts/dist/build.sh --dist`。

## 总览

| 命令 | 干什么 |
|------|--------|
| `exec` | 跑一轮 headless 对话就走,事件以 JSONL 写 stdout |
| `serve` | 常驻 stdio JSONL 会话服务(Python / TS SDK 的协议入口) |
| `mcp-serve` | 作为标准 stdio MCP Server 自暴露工作区检索 / 图谱 / 记忆 / 任务只读工具 |
| `discussion` | 按 TOML 配置文件运行多 agent 讨论 |
| `task` | 结构化任务 + 团队管理(TaskCreate / TaskList / TeamCreate 等) |
| `pipeline` | 运行 DAG 流水线(team-plan → team-prd → team-exec → team-verify) |
| `plugin` | 安装 / 列出 / 启用 / 禁用 / 卸载插件 + marketplace 管理 |
| `mcp` | 列出 / 新增 / 删除 / 测试 / OAuth 登录 / 显示 MCP server 配置 |
| `lsp` | 列出 / 查看 LSP server 配置 |
| `hooks` | 内置 hook 启停管理(状态持久化在 `[hooks].disabled`) |
| `preference` | 用户偏好确认与查看(个性化审批门;状态持久化在 `preferences.json`) |
| `skill` | Skill 市场:从 GitHub 仓库安装技能到 `~/.zhuye/skills/` |
| `config` | 查看或编辑 `~/.zhuye/config.toml`(show / set / unset / edit / ls) |
| `session` | 列出 / 查看 / 删除持久化 session |
| `traces` | 查看本地 LLM 调用记录(`~/.zhuye/traces/model-io/`) |
| `login` | 配置 provider 凭据(写入 `~/.zhuye/config.toml`) |
| `models` | 列出 / 挑选 provider 当前可用的模型(清单实时取自接口) |
| `eval` | 离线评测打分(`score`)、场景回放(`scenario`)与 VCR 磁带校验(`vcr-check`) |
| `secrets` | 加密密钥存储(set / get / list / delete;AES-256-GCM + machine key) |
| `security` | 安全扫描(cargo audit) |
| `workspace` | workspace 的 git clone / sync |
| `doctor` | 环境自检(config / rollout / mcp / rustc;`--dump-config` 打印生效配置快照) |
| `update` | 打印升级说明(不联网) |
| `init` | 在当前目录生成 AGENTS.md 项目说明(agent 上下文锚点) |
| `version` | 打印版本号并退出 |
| `capabilities` | 打印本二进制的协议能力清单（`Op` / `EventMsg` / `RolloutRecord` 线格式变体全集，编译期取自协议源码；`--json` 供脚本与下游消费） |

## exec —— headless 单轮

跑一轮就退。位置参数 `prompt` 可选(给了 `--resume` / `-c` / `-r` 时
prompt 被忽略,恢复优先)。

| 参数 | 说明 |
|------|------|
| `prompt` | 待执行的用户输入(可选) |
| `--resume <UUID>` | 按 thread id 恢复历史 session(重放 Message 与 Compaction 记录) |
| `-c` / `--continue` | 续最近一次 session |
| `-r <N>` | 按序号恢复(1-indexed,newest first) |
| `--agent <NAME>` | Agent 定义名(`~/.zhuye/agents/` 与 `{workspace}/.zhuye/agents/`,默认 `default`) |
| `--prompt-profile <PROFILE>` | 本次会话的提示词方案:`default`(烛夜默认文案)/ `auto`(按模型选已评测方案)/ 方案标识(固定用指定层,如 `claude`);等价会话内 `/prompt select`,方案库见 [prompts.md](../specs/prompts.md) |
| `--plan-mode` | 启动即进入 Plan mode(只读;与 `--full-auto` 互斥;若禁用 `plan-mode` 或 `--plugin-profile pure` 且未白名单包含则启动即 fail-closed 报错) |
| `--disable-plugin <ID>` | 显式禁用默认/门控或已装插件,可多次传入(如 `--disable-plugin smart-prompt`) |
| `--plugin-profile <PROFILE>` | 插件预设档位:`standard`(默认全开启套件)/ `pure`(仅保留纯基座内核 + 非插件核心能力;别名 `--profile`) |
| `--full-auto` / `--yolo` | 完全托管:以 `PermissionMode::Bubble` 启动,非高危工具自动批准,高危仍强制人工确认 |
| `--ephemeral-tasks` | 任务不持久化(内存 store) |
| `--ephemeral-teams` | 团队不持久化(内存 store) |
| `--auto-root` | 从 cwd 向上探测项目根(首个含 `.git` / `Cargo.toml` / `.zhuye/` 的目录) |
| `--image <PATH>` | 图片附件,可多次传入(png/jpeg/gif/webp/bmp,单张 ≤10MiB;与恢复参数互斥) |

```bash
ZHUYE_MODEL=mock ./target/debug/zhuye exec "重构这个模块"
./target/debug/zhuye exec --resume <UUID> "继续"
./target/debug/zhuye exec -c          # 续最近一次
```

## serve —— 常驻会话(SDK 协议入口)

stdin 逐行读 `Submission`,stdout 逐行写 `Event`,stderr 是日志;
多轮共享同一 session。Python / TS SDK 都在其之上封装(见
[sdk.md](sdk.md))。

| 参数 | 说明 |
|------|------|
| `--agent <NAME>` | 同 exec |
| `--resume` / `-c` / `-r` | 恢复三选一,同 exec |
| `--full-auto` / `--yolo`、`--plan-mode` | 同 exec,两者互斥 |
| `--ephemeral-tasks` / `--ephemeral-teams` / `--auto-root` | 同 exec |
| `--plugin <ID>` | 显式启用的插件 id,可多次;传入时**覆盖** config 的 `[plugins].enabled_plugins`,SDK 嵌入方据此精确加载(`--plugin-profile pure` 下亦作启用白名单) |
| `--disable-plugin <ID>` | 显式禁用的插件 id,可多次传入 |
| `--plugin-profile <PROFILE>` | 插件预设:`standard`(默认)/ `pure`(纯基座内核;别名 `--profile`) |

与 `exec` 的差异:serve **没有** prompt 位置参数、`--image` 与 `--prompt-profile`（运行中请通过 `Op::PromptCommand` 切换提示词方案）。

## plugin / marketplace

`zhuye plugin install <路径或 name@marketplace>`(`--scope` 支持 `user` /
`project` / `local` / `managed`;本地安装 ID 为 `name@inline`)、`list`、
`info <id>`、`enable <id>`、`disable <id>`、`uninstall <id> [--scope ...]
--yes`、`show <id>`。其中 `BUNDLED_PLUGIN_DEFAULTS` 登记的 **24 项**内置与门控插件（如 `plan-mode`、`goal-mode`、`smart-prompt`、`web-search`、`notebook` 等）无需预先 `install` 即可直接 `list`（标注 `[builtin]`）/ `info` / `enable` / `disable`（写入 `[plugins].disabled_plugins`）。

`zhuye plugin install-release <name> [--repo <owner/repo>] [--tag <tag>] [--triple <triple>]
[--api-base <url>] [--scope ...]` 从 GitHub Release 直装平台包（`--repo` 默认 `Asketisch/ZhuYe-Plugins`，可用环境变量 `ZHUYE_PLUGIN_REPO` 覆盖）：未指定 `--tag` 时优先查询 `catalog` Release 中的 `plugins-index.json`，校对 `hosts` 含 `"cli"` 并定位独立插件标签（如 `kms-v0.1.0`），按宿主 triple(或显式
`--triple`)在附件里选 `zhuye-plugin-<name>-<ver>-<triple>.tar.gz`(含通用声明/WASM 包的 `any` 目标；有正式版取最高正式版),
流式下载后**强制**对照同批发布的 `SHA256SUMS.txt` 校验,缺清单或摘要不一致即拒绝且不留痕;
校验通过的摘要记入 `installed_plugins.json` 的 `checksum_sha256`,安装 ID 同本地直装
(`<name>@inline`)。

`zhuye plugin marketplace` 管理插件市场:`add <名> --from
<github|git|url|file|directory>`(`--repo` / `--url` / `--ref` / `--sha` /
`--path`)、`ls`、`refresh [--name <名>]`、`discover [--topic zhuye-plugin]
[--limit 20]`、`remove <名>`。删除 `directory` 源时仅清理已登记元数据索引，
**保留原始源目录本身**。完整使用与发布见 [overview.md](../plugins/overview.md) 与
[marketplace.md](../plugins/marketplace.md)。

## 其余子命令

- **discussion**:`run -c <toml> [-o <file>]` 运行多 agent 讨论，`ls
  [--discussion-id <uuid>]` 列出历史讨论记录；详见
  [features.md](../architecture/features.md) 的编排章节。
- **task / pipeline**:`task`（`ls` / `show` / `create` / `update` /
  `stop` / `purge` 与 `task team ls|show|create|delete|sync`）与
  `pipeline`（`run -c <toml> --topic <TEXT> [--failure-policy
  abort|continue_collect] [-o <json>] [--input KEY=VALUE]`、`team <名>
  --topic <TEXT>`），持久化在 `~/.zhuye/tasks/`、`~/.zhuye/teams/`
  (`--ephemeral-*` 可改用内存)。
- **mcp**:`ls` / `add <名>`(`--command` `--args` stdio 与 `--url`
  `--header` http 互斥；`--timeout-ms` 默认 `30000`)/ `remove <名>` /
  `registry ls|show` / `test <名>`(超时 3 秒) / `auth <名>`(OAuth PKCE 登录并存 secrets) / `show <名>` / `serve`(`[--allow-write --token ...]` `[--tool ...]`,等效顶层 `mcp-serve`);配置在
  `[mcp_servers]`。
- **lsp**:`list` / `status <名>` 查看 LSP server 配置。
- **hooks**:`ls` / `enable <名>` / `disable <名>`,状态持久化在
  `[hooks].disabled`。
- **preference**:`ls` / `accept <key>` / `reject <key>` / `forget <key>` ——
  用户偏好审批门的用户侧。模型经 `preference` 工具观察到的偏好默认
  `pending`(不注入);`accept` 后进入 `active`,下一 turn 起注入 system
  prompt 的 `## 用户偏好` 段;`reject` 之后该 key 不再被学习。状态存
  `$ZHUYE_HOME/preferences.json`,与运行时共用同一份(见
  [configuration.md](configuration.md) 的 Persona / 用户偏好一节)。
- **skill**:`install <repo>`(从 GitHub 仓库安装技能到用户级 `~/.zhuye/skills/`, `--dir` 可改) / `lock [--dir] [--out]`(生成 SHA-256 `skills.lock.json`) / `verify-lock [--dir] [--lock-file]`(执行 frozen 锁完整性校验)。
- **config**:`show [--reveal]` / `set <key> <value>` / `unset <key>` /
  `edit`(调用 `$EDITOR`,回退 `vi`)/ `ls`,操作 `~/.zhuye/config.toml`
  (39 个配置段中 16 个支持运行时热重载,见
  [configuration.md](configuration.md))。
- **session** / **traces**:`session`（`ls [-n] [--model]` / `show` /
  `rm [--yes]` / `fork [--branch]` / `rename` / `export [-o]` /
  `search [-n] [--json]` / `stats [--workspace]`）与 `traces`（`ls [-n]` /
  `show <id>`）查看持久化会话与本地 LLM 调用明细。
- **login**:配置 provider 凭据(`anthropic` / `openai` / `ollama` /
  `google`,`local` 是 `ollama` 别名、`gemini` 是 `google` 别名);
  `--api-key` 直传、`--force` 跳过 key 过短告警。
- **models**:`list [--provider] [--free-only] [--json] [--timeout-secs]`
  与 `pick [--provider] [--free-only] [--prefer] [--timeout-secs]`
  实时取自 provider 接口（退出码：`0` = 成功，`2` = 不支持或未配置，
  `3` = 无匹配模型）。
- **secrets**:`set`(明文从 stdin 读,argv 不落密钥)/ `get` /
  `list` / `delete --yes`;AES-256-GCM + machine key。
- **security**:`audit [--path <DIR>]` 运行 cargo audit 安全扫描;`audit-verify [--path <FILE|DIR>] [--json]` 校验 `audit.jsonl` SHA-256 防篡改哈希链。
- **workspace**:`ls` / `clone <URL> -d <DEST> [-b <BRANCH>] [--depth <N>]`。
- **doctor**:显示可解析模型的上下文窗口、压缩阈值及配置来源；`--check-network` 执行 3 秒 TCP 建连与 `GET /models` 元数据探测(不发 1-token 对话探测);
  `--dump-config` 打印当前生效配置的 JSON 快照(密钥只出 label)。
- **update**:`--check-only` 仅打印检查说明,不联网。
- **init**:`--force` 覆盖已存在的 AGENTS.md(默认跳过)。

## 独立二进制与退出码

- **ZhuYe-CLI / ZhuYe-Desktop**:交互界面位于独立仓库 [ZhuYe-CLI](https://github.com/Demon1019/ZhuYe-CLI) 与 [ZhuYe-Desktop](https://github.com/Demon1019/ZhuYe-Desktop),核心仓库的 `zhuye`
  不含 `tui` 子命令。
- **`exec` 退出码**:`0` = 成功(headless Plan Mode 下完成 `ExitPlanMode` 且 `ManualApprove`,或 `Op::Interrupt` 退出亦为 `0`);`1` = 运行出错;`122` = headless Plan Mode 阻塞(未调 `ExitPlanMode` 直接文本结束或 `Revise` 拒审;见 [plan-mode.md](../architecture/plan-mode.md))。

## 全局参数与环境

- `-C` / `--cwd <DIR>`:切换工作目录(所有子命令可用)。
- 常用环境变量:`ZHUYE_MODEL`(模型 spec,`mock` 为离线)、
  `ZHUYE_PROVIDER`(显式覆盖活跃模型组)、`ZHUYE_BIN`(SDK 二进制路径,
  优先级见 [sdk.md](sdk.md))、`ZHUYE_MOCK_SCRIPT`(脚本化 mock
  回复)、`ZHUYE_HOME`(数据目录重定向)、`ZHUYE_REMOTE_TOOL_TIMEOUT_SECS`
  (远程工具回执上限,默认 120s)、`EDITOR`(`zhuye config edit` 编辑器)。
  完整列表见 [configuration.md](configuration.md)。
