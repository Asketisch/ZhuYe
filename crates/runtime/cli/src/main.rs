//! zhuye —— 顶层 CLI 路由器。分发 `exec` / `discussion` /
//! `login` / `version` 等子命令。
//!
//! 注:交互式 TUI / CLI 已拆分至独立仓库 ZhuYe-CLI
//! (https://github.com/Asketisch/ZhuYe-CLI),核心仓库的 `zhuye` 二进制
//! 不再含 `tui` 子命令。headless / CLI 工具类子命令仍在此提供。

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use zhuye_exec::ExecArgs;
use zhuye_exec::serve::ServeArgs;
use zhuye_plugin::state::PluginScope;

mod commands;
mod plugin;

#[cfg(test)]
mod test_home;

#[derive(Debug, Parser)]
#[command(
    name = "zhuye",
    version,
    about = "ZhuYe — Rust agent runtime CLI (subcommands: exec, serve, eval, discussion, login, init, mcp, config, session, traces, secrets, doctor, models, plugin, lsp, hooks, preference, skill, task, pipeline, security, workspace, update, version). 交互式 TUI 见独立仓库 ZhuYe-CLI.",
    propagate_version = true
)]
struct Cli {
    /// 工作目录(默认:当前目录)。`global = true` 使其对所有子命令生效
    /// (`zhuye --cwd X exec`)。在 dispatch 前通过 `std::env::set_current_dir`
    /// 应用,使子命令内部的 `current_dir()` 调用一致。
    #[arg(long, short = 'C', value_name = "PATH", global = true)]
    cwd: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 执行单轮 headless 对话,并以 JSONL Event 流输出。
    Exec {
        #[command(flatten)]
        args: ExecArgs,
    },
    /// 常驻 stdio JSONL 会话服务(Python / TS SDK 的协议入口)。
    /// stdin 逐行读 Submission,stdout 逐行写 Event;多轮共享同一 session。
    Serve {
        #[command(flatten)]
        args: ServeArgs,
    },
    /// 将 Zhuye 工作区只读检索/图谱/记忆/任务能力作为标准 MCP Server 通过 stdio 暴露。
    #[command(name = "mcp-serve")]
    McpServe {
        /// 允许暴露写类 MCP 工具（必须同时通过 `--token` 提供非空鉴权令牌）。
        #[arg(long)]
        allow_write: bool,
        /// 自暴露 MCP 工具白名单（可重复；缺省暴露全部只读工具）。
        #[arg(long = "tool", value_name = "NAME")]
        tools: Vec<String>,
        /// 写模式鉴权令牌（开启 `--allow-write` 时必填）。
        #[arg(long)]
        token: Option<String>,
    },
    /// 按 TOML 配置文件运行多 agent 讨论。
    Discussion {
        #[command(subcommand)]
        action: DiscussionAction,
    },
    /// 配置 provider 凭据(OpenAI / Anthropic / Ollama):将 API key 写入
    /// `~/.zhuye/config.toml`。
    Login {
        /// Provider 名,默认 `anthropic`。可取值:anthropic | openai
        /// | ollama(`local` 为 `ollama` 的别名)。
        #[arg(long, default_value = "anthropic")]
        provider: String,
        /// 通过 flag 而非 stdin 传入 API key(便于脚本调用)。
        /// 若 flag 与 stdin 都不可用,调用报错。
        #[arg(long)]
        api_key: Option<String>,
        /// 跳过「key 过短」的告警(CI / 脚本化登录场景)。
        #[arg(long)]
        force: bool,
    },
    /// 列出 / 新增 / 删除 / 测试 / 显示 MCP server 配置。
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// 查看或编辑 `~/.zhuye/config.toml`(show / set / unset / edit / ls)。
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// 列出 / 查看 / 删除持久化 session。
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// 列出 / 查看本地 LLM 调用记录(`~/.zhuye/traces/model-io/`)。
    Traces {
        #[command(subcommand)]
        action: TracesAction,
    },
    /// 尽力而为的环境自检(config / rollout / mcp / rustc)。
    Doctor {
        /// 同时对当前 provider 发一次 1 token 请求探测(会消耗 token)。
        #[arg(long)]
        check_network: bool,
        /// v1.11 F6 组合透明性:打印当前**生效**配置的 JSON 快照
        /// (provider / model / 路由 / hooks / MCP / LSP / 插件 / 沙箱 /
        /// 预算;密钥只出 label 不出值),对齐 DSH `--dump-config` 的
        /// 「组合透明性」语义。给出本 flag 时跳过其余诊断。
        #[arg(long)]
        dump_config: bool,
    },
    /// 列出 / 挑选 provider 当前可用的模型(清单实时取自 provider 接口)。
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// 离线评测（断言/Schema/pass@k 打分、场景脚本回放与 VCR 磁带检查）。
    Eval {
        #[command(subcommand)]
        action: EvalAction,
    },
    /// 安装 / 列出 / 启用 / 禁用 / 卸载插件。
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// 列出 / 查看 LSP server 配置。
    Lsp {
        #[command(subcommand)]
        action: LspAction,
    },
    /// 内置 hook 启停管理(状态持久化在 `[hooks].disabled`)。
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },
    /// 用户偏好确认与查看(个性化审批门;状态持久化在 `preferences.json`)。
    Preference {
        #[command(subcommand)]
        action: PreferenceAction,
    },
    /// 结构化任务 + 团队管理(TaskCreate / TaskList / TeamCreate 等)。
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// 运行 DAG 流水线(team-plan → team-prd → team-exec → team-verify)。
    Pipeline {
        #[command(subcommand)]
        action: PipelineAction,
    },
    /// P2:安全扫描(cargo audit)。
    Security {
        #[command(subcommand)]
        action: SecurityAction,
    },
    /// P3:workspace 的 git clone / sync。
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// 打印升级说明(不联网)。
    Update {
        /// 仅打印检查说明,不联网。
        #[arg(long)]
        check_only: bool,
    },
    /// 在当前目录生成 AGENTS.md 项目说明(agent 上下文锚点)。
    Init {
        /// 已存在时覆盖(默认跳过,保护手工维护的内容)。
        #[arg(long)]
        force: bool,
    },
    /// 加密密钥存储(set / get / list / delete;AES-256-GCM + machine key)。
    Secrets {
        #[command(subcommand)]
        action: SecretsAction,
    },
    /// v1.11 桌面#1:Skill 市场 —— 从 GitHub 仓库安装技能到用户级
    /// `~/.zhuye/skills/`(装完即被既有扫描链发现)。
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// 打印版本号并退出。
    Version,
    /// 打印本二进制的协议能力清单(`Op` / `EventMsg` / `RolloutRecord` 线格式
    /// 变体全集,编译期取自协议源码;`--json` 供脚本与下游消费)。
    Capabilities {
        /// 以 JSON 输出机器可读清单。
        #[arg(long)]
        json: bool,
    },
}

/// `zhuye skill` 子命令。
#[derive(Debug, Subcommand)]
enum SkillAction {
    /// 从 GitHub 仓库(`owner/repo`,根含 SKILL.md)安装技能。
    Install {
        /// GitHub 仓库(owner/repo 或完整 URL)。
        repo: String,
        /// 安装目标目录(缺省 `~/.zhuye/skills`;ZHUYE_HOME 可重定向)。
        #[arg(long)]
        dir: Option<String>,
    },
    /// 为已安装技能目录生成 `skills.lock.json` 完整性锁文件。
    Lock {
        /// 技能根目录（默认 `$ZHUYE_HOME/skills`）。
        #[arg(long)]
        dir: Option<PathBuf>,
        /// 锁文件输出路径（默认 `<dir>/skills.lock.json`）。
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 依据 `skills.lock.json` 执行 frozen 完整性校验。
    VerifyLock {
        /// 技能根目录（默认 `$ZHUYE_HOME/skills`）。
        #[arg(long)]
        dir: Option<PathBuf>,
        /// 锁文件路径（默认 `<dir>/skills.lock.json`）。
        #[arg(long)]
        lock_file: Option<PathBuf>,
    },
}

/// `zhuye secrets` 子命令。
#[derive(Debug, Subcommand)]
enum SecretsAction {
    /// 加密存储一条密钥(明文从 stdin 读入,argv 不落密钥)。
    Set {
        /// 条目名(如 provider 名 / 服务名)。
        name: String,
    },
    /// 解密并输出一条密钥到 stdout。
    Get { name: String },
    /// 列出条目名(不输出任何值)。
    List,
    /// 删除一条密钥(默认确认,`--yes` 跳过)。
    Delete {
        name: String,
        /// 跳过确认(CI / 脚本场景)。
        #[arg(long)]
        yes: bool,
    },
}

/// `zhuye mcp` 子命令。
#[derive(Debug, Subcommand)]
enum McpAction {
    /// 列出已配置的 MCP server。
    Ls,
    /// 新增 MCP server。`--command`(stdio)与 `--url`(http)互斥。
    Add {
        /// Server 名(`[mcp_servers]` 下的 key)。
        name: String,
        /// stdio 模式:要派生的命令。
        #[arg(long, conflicts_with = "url")]
        command: Option<String>,
        /// stdio 模式:命令参数。
        #[arg(long, num_args = 0..)]
        args: Vec<String>,
        /// http 模式:server URL。
        #[arg(long, conflicts_with = "command")]
        url: Option<String>,
        /// http 模式:`Key: Value` 形式的额外 header(可重复)。
        #[arg(long, num_args = 0..)]
        header: Vec<String>,
        /// 单次工具调用超时(毫秒)。
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,
    },
    /// 删除已配置的 MCP server。
    Remove { name: String },
    /// P3:浏览精选 MCP registry catalog。
    Registry {
        #[command(subcommand)]
        action: McpRegistryAction,
    },
    /// 启动 server 并列出它的工具(超时 3 秒;用于验证配置可用)。
    Test { name: String },
    /// 为远程 HTTP/SSE MCP server 执行 OAuth PKCE 登录并保存令牌至 secrets。
    Auth { name: String },
    /// 美化输出某个 server 的完整配置。
    Show { name: String },
    /// 作为标准 MCP Server (stdio) 暴露 Zhuye 工作区只读检索/图谱/记忆/任务能力。
    Serve {
        /// 允许暴露写类 MCP 工具（必须同时通过 `--token` 提供非空鉴权令牌）。
        #[arg(long)]
        allow_write: bool,
        /// 自暴露 MCP 工具白名单（可重复；缺省暴露全部只读工具）。
        #[arg(long = "tool", value_name = "NAME")]
        tools: Vec<String>,
        /// 写模式鉴权令牌（开启 `--allow-write` 时必填）。
        #[arg(long)]
        token: Option<String>,
    },
}

/// `zhuye mcp registry` 子命令 —— 精选 catalog stub。
#[derive(Debug, Subcommand)]
enum McpRegistryAction {
    /// 列出精选 MCP server 模板。
    Ls,
    /// 显示某个 catalog id 的安装提示。
    Show { id: String },
}

/// `zhuye security` 子命令。
#[derive(Debug, Subcommand)]
enum SecurityAction {
    /// 在 workspace 中运行 `cargo audit`。
    Audit {
        /// workspace 根目录(默认:当前目录)。
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// 校验审计日志 (`audit.jsonl`) 的 SHA-256 防篡改哈希链。
    AuditVerify {
        /// `audit.jsonl` 文件或目录路径（默认 `$ZHUYE_HOME/audit.jsonl`）。
        #[arg(long)]
        path: Option<PathBuf>,
        /// 以 JSON 格式输出验证报告。
        #[arg(long)]
        json: bool,
    },
}

/// `zhuye workspace` 子命令。
#[derive(Debug, Subcommand)]
enum WorkspaceAction {
    /// 显示 workspace sync 状态提示。
    Ls,
    /// 将 git 仓库克隆到本地目录。
    Clone {
        url: String,
        /// 目标目录。
        #[arg(long, short = 'd')]
        dest: PathBuf,
        /// 分支或 tag。
        #[arg(long, short = 'b')]
        branch: Option<String>,
        /// 浅克隆深度(0 = 全量克隆)。
        #[arg(long, default_value_t = 0)]
        depth: u32,
    },
}

/// `zhuye models` 子命令。
///
/// 模型清单**实时取自 provider 接口** —— 免费模型池的成员集合由上游决定,
/// 随时可能增删,写死在配置里必然腐烂。
#[derive(Debug, Subcommand)]
enum ModelsAction {
    /// 列出 provider 当前可用的模型(含免费标记与上下文窗口)。
    List {
        /// provider 名(默认:配置里的 active provider)。
        #[arg(long)]
        provider: Option<String>,
        /// 只列免费模型。
        #[arg(long)]
        free_only: bool,
        /// 以 JSON 输出(供脚本 `jq` 消费)。
        #[arg(long)]
        json: bool,
        /// 清单接口超时(秒)。
        #[arg(long)]
        timeout_secs: Option<u64>,
    },
    /// 挑一个模型并只打印它的 id(供 `$(...)` 消费)。
    Pick {
        /// provider 名(默认:配置里的 active provider)。
        #[arg(long)]
        provider: Option<String>,
        /// 只在免费模型里挑。
        #[arg(long)]
        free_only: bool,
        /// id 子串偏好(优先挑含该子串的模型)。
        #[arg(long)]
        prefer: Option<String>,
        /// 清单接口超时(秒)。
        #[arg(long)]
        timeout_secs: Option<u64>,
    },
}

/// `zhuye config` 子命令。
#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// 打印生效配置(除非 `--reveal`,否则 api_key 会脱敏)。
    Show {
        /// 以明文打印 api_key。
        #[arg(long)]
        reveal: bool,
    },
    /// 设置单个配置项,例如 `anthropic.model claude-3-haiku-20240307`。
    Set { key: String, value: String },
    /// 将配置项重置为默认值(None / 空)。
    Unset { key: String },
    /// 用 `$EDITOR` 打开 `~/.zhuye/config.toml`(回退到 `vi`)。
    Edit,
    /// 列出已知配置项及其当前值(api_key 脱敏)。
    Ls,
}

/// `zhuye session` 子命令。
#[derive(Debug, Subcommand)]
enum SessionAction {
    /// 列出 `~/.zhuye/sessions/` 下的近期 session。
    Ls {
        /// 最多显示行数。
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: usize,
        /// 仅显示 `model` 字段包含此子串的行。
        #[arg(long)]
        model: Option<String>,
    },
    /// 显示单个 session 的元数据 + 前几条消息(支持完整 UUID 或前 N 字符)。
    Show { id: String },
    /// 删除一个 session 文件(除非 `--yes`,否则先确认)。
    Rm {
        id: String,
        /// 跳过 y/N 确认提示。
        #[arg(long)]
        yes: bool,
    },
    /// fork 一个 session:把完整历史复制到一个新子 session(v1.2 P2)。
    /// 用 `zhuye exec --resume <child_id>` 继续子 session。
    Fork {
        /// 父 session id(完整 UUID 或唯一前缀)。
        id: String,
        /// 写入 Fork 标记中的可选分支名(默认 "manual")。
        #[arg(long)]
        branch: Option<String>,
    },
    /// 重命名 session:在 `ls`/`show` 中显示一个可读名称
    ///(覆盖自动派生的标题)。v1.x S5b。
    Rename {
        /// Session id(完整 UUID 或唯一前缀)。
        id: String,
        /// session 的新名称。
        name: String,
    },
    /// 将 session 导出为可读 markdown(输出到 stdout 或 `--out <file>`)。
    /// v1.x S3:渲染完整对话(用户 + 助手 + 工具调用)。
    Export {
        /// Session id(完整 UUID 或唯一前缀)。
        id: String,
        /// 写入该文件而非 stdout。
        #[arg(long, short = 'o')]
        out: Option<std::path::PathBuf>,
    },
    /// v1.5 新功能:跨会话全文搜索 —— 在全部本地 session 的消息内容里
    /// 找回"上次那个报错 / 修法出现在哪个 session"。纯读,按最近活跃
    /// 优先;输出可直接配合 `zhuye exec --resume <id>` 续跑。
    Search {
        /// 搜索词(大小写不敏感子串)。
        query: String,
        /// 最多显示条数。
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: usize,
        /// 以 JSON 行输出(每条命中一行,便于脚本消费)。
        #[arg(long)]
        json: bool,
    },
    /// v1.x:跨会话按模型汇总 token 用量(每个模型的使用量一览)。
    /// 不带 `--workspace` 统计全部会话;带则只统计归属该工作区的会话。
    Stats {
        /// 只统计 `SessionMeta.workspace` 等于该路径的会话。
        #[arg(long)]
        workspace: Option<String>,
    },
}

/// `zhuye traces ...` —— 列 / 看本地 LLM 调用记录。
///
/// 数据来自 `telemetry` 的 model-io JSONL(每次 LLM 调用一条记录)。
/// 与 `zhuye session`(rollout 会话记录)正交 —— 一个会话可能产生多次
/// LLM 调用,traces 关注的是「模型 I/O 明细」。
#[derive(Debug, Subcommand)]
enum TracesAction {
    /// 列出 `~/.zhuye/traces/model-io/` 下的近期 LLM trace session。
    Ls {
        /// 最多显示行数。
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: usize,
    },
    /// 显示一个 session 内的全部 LLM 调用(支持完整 UUID 或前 N 字符)。
    Show { id: String },
}

/// `zhuye task ...` —— 结构化任务 + 团队管理 CLI(v1.1.0 落地)。
///
/// 直接连 `TaskManager`(FileTaskStore + FileTeamStore),不经过 Tool execute
/// 路径,与 `zhuye session` / `zhuye mcp` 等设计对称。
#[derive(Debug, Subcommand)]
enum TaskAction {
    /// 列出 list 下的任务(默认扫所有 list)。
    Ls {
        /// 限定到单一 list(worker 视角 = session id)。
        #[arg(long)]
        list: Option<String>,
        /// 包含软删除的任务。
        #[arg(long)]
        include_deleted: bool,
    },
    /// 显示单条任务详情。
    Show {
        /// 列表 id。
        #[arg(long)]
        list: String,
        /// 任务 id。
        task_id: u32,
    },
    /// 创建任务。
    Create {
        /// 简短标题(必填)。
        #[arg(long)]
        subject: String,
        /// 详细描述。
        #[arg(long, default_value = "")]
        description: String,
        /// List id;默认 = 当前 session id(由环境推断)。
        #[arg(long, default_value = "")]
        list: String,
        /// 进行时形态(如 "Implementing")。
        #[arg(long)]
        active_form: Option<String>,
    },
    /// 更新任务字段(目前支持 status / subject)。
    Update {
        /// 任务 id。
        task_id: u32,
        /// 列表 id。
        #[arg(long)]
        list: String,
        /// 新状态(pending / in_progress / completed / deleted)。
        #[arg(long)]
        status: Option<String>,
        /// 新标题(subject 字段)。
        #[arg(long)]
        subject: Option<String>,
    },
    /// 物理删除 task 文件(不可恢复;软删除请用 `update --status deleted`)。
    Stop {
        /// 任务 id。
        task_id: u32,
        /// 列表 id。
        #[arg(long)]
        list: String,
    },
    /// 级联清理 task 文件。`TeamDelete` 不删 tasks,留待本命令显式清理。
    Purge {
        /// 删除 `<home>/tasks/<team>/` 整个目录。
        #[arg(long)]
        team: Option<String>,
        /// `--team` 别名(同语义,优先 team)。
        #[arg(long)]
        list: Option<String>,
        /// 跳过 y/N 确认。
        #[arg(long)]
        yes: bool,
    },
    /// 团队子命令。
    Team {
        #[command(subcommand)]
        action: TeamAction,
    },
}

/// `zhuye task team ...` 子命令。
#[derive(Debug, Subcommand)]
enum TeamAction {
    /// 列出所有 team(按 name 字典序)。
    Ls,
    /// 显示单个 team 详情。
    Show { name: String },
    /// 创建一个 team(仅 lead,默认)。
    Create {
        /// Team 名(字符集 `[a-z0-9_-]+`)。
        name: String,
        /// 描述。
        #[arg(long)]
        description: Option<String>,
    },
    /// 物理删除 team 文件(不级联删 tasks —— 用 `zhuye task purge --team <name>`)。
    Delete {
        /// Team 名。
        name: String,
        /// 跳过 y/N 确认。
        #[arg(long)]
        yes: bool,
    },
    /// 把所有 team 成员 spec 同步到 SubAgentFactory(`--list-specs` 仅打印 list_specs)。
    Sync {
        /// 同步后只列出 factory.list_specs(),不打印 sync 摘要。
        #[arg(long)]
        list_specs: bool,
    },
}

/// `zhuye discussion` 子命令:`run` 主跑流程,`ls` 列已完成的讨论。
#[derive(Debug, Subcommand)]
enum DiscussionAction {
    /// 端到端运行一次讨论,并打印 transcript 与结果。
    Run {
        /// discussion.toml 的路径。
        #[arg(long, short = 'c')]
        config: PathBuf,
        /// 可选输出文件(默认:stdout)。
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },
    /// v0.2.4:从 JSONL rollout 列出历史讨论。带 `--discussion-id` 时
    /// 仅列包含该 discussion id 的 session;不带时列出至少含一条
    /// `DiscussionTranscript` 记录的所有 session。
    Ls {
        /// 可选:仅列出包含该 discussion id(UUID)的 session。
        #[arg(long)]
        discussion_id: Option<String>,
    },
}

/// `zhuye pipeline` 子命令(v1.1.0 Phase 5):运行 DAG 流水线。
#[derive(Debug, Subcommand)]
enum PipelineAction {
    /// 端到端运行 DAG 流水线,并打印报告(可选写入文件)。
    Run {
        /// pipeline.toml 的路径。
        #[arg(long, short = 'c')]
        config: PathBuf,
        /// 流水线主题;模板 `{{topic}}` 可引用之。
        #[arg(long)]
        topic: String,
        /// 覆盖失败策略(`abort` / `continue_collect`)。
        /// 缺省 = config 中指定,默认 `abort`。
        #[arg(long)]
        failure_policy: Option<String>,
        /// 可选 JSON 输出路径(默认:仅人可读 stdout)。
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
        /// 模板附加输入 `key=value`(可重复);模板 `{{input.<key>}}` 可引用。
        #[arg(long = "input", value_name = "KEY=VALUE")]
        inputs: Vec<String>,
    },
    /// 为指定 team 运行预设流水线(plan → prd → exec → verify)。
    /// v1.x:接入此前孤儿的 `run_team_pipeline` / `TEAM_PIPELINE_TOML`。
    Team {
        /// Team 名(必须存在于 ~/.zhuye/teams/)。
        name: String,
        /// 流水线主题;模板 `{{topic}}` 可引用之。
        #[arg(long)]
        topic: String,
    },
}

/// `zhuye plugin` 主体的 7 条子命令 + marketplace 3 条 stub。
#[derive(Debug, Subcommand)]
enum PluginAction {
    /// 从本地目录安装插件(manifest + payload)。
    Install {
        /// 插件源码目录路径。
        path: PathBuf,
        /// 安装作用域(默认:user)。
        #[arg(long, value_enum, default_value_t = CliPluginScope::User)]
        scope: CliPluginScope,
    },
    /// 从 GitHub Release 直装平台匹配的插件包:自动选 triple、下载,并按同批发布的
    /// `SHA256SUMS.txt` 强制校验(不一致即拒绝)。
    InstallRelease {
        /// 插件名(kebab-case),如 `shell` / `kms` / `git-tools`。
        name: String,
        /// Release 所在仓库 `owner/repo`(缺省取 `$ZHUYE_PLUGIN_REPO` 或 `Asketisch/ZhuYe-Plugins`)。
        #[arg(long)]
        repo: Option<String>,
        /// Release tag;缺省优先从浮动 `catalog` 索引解析插件独立 tag,否则回退 latest。
        #[arg(long)]
        tag: Option<String>,
        /// 目标 triple;缺省为当前宿主。
        #[arg(long)]
        triple: Option<String>,
        /// GitHub API 根(GitHub Enterprise 或测试桩);缺省 `https://api.github.com`。
        #[arg(long)]
        api_base: Option<String>,
        /// 安装作用域(默认:user)。
        #[arg(long, value_enum, default_value_t = CliPluginScope::User)]
        scope: CliPluginScope,
    },
    /// 列出已安装插件(与 config 中的 enabled_plugins 合并)。
    List,
    /// 显示某个插件的元数据(scope / version / install_path / status)。
    Info {
        /// `<name>@<marketplace>` 形式的 plugin id。
        id: String,
    },
    /// 将 plugin id 加入 `config.toml#plugins.enabled_plugins`。
    Enable {
        /// `<name>@<marketplace>` 形式的 plugin id。
        id: String,
    },
    /// 从 `config.toml#plugins.enabled_plugins` 移除 plugin id。
    Disable {
        /// `<name>@<marketplace>` 形式的 plugin id。
        id: String,
    },
    /// 从 `installed_plugins.json` 与启用列表移除条目。
    Uninstall {
        /// `<name>@<marketplace>` 形式的 plugin id。
        id: String,
        /// 要移除的作用域(必须与最初安装作用域一致)。
        #[arg(long, value_enum, default_value_t = CliPluginScope::User)]
        scope: CliPluginScope,
        /// 跳过 y/N 确认提示。
        #[arg(long)]
        yes: bool,
    },
    /// 美化输出某个插件的 `plugin.toml`(manifest 内容)。
    Show {
        /// `<name>@<marketplace>` 形式的 plugin id。
        id: String,
    },
    /// 静态校验插件目录 manifest（未知字段、越界路径、重复 ID 与默认值约束）。
    Validate {
        /// 插件目录路径。
        path: PathBuf,
        /// 将警告也视为失败（非零退出）。
        #[arg(long)]
        strict: bool,
    },
    /// 创建插件开发脚手架目录（declarative / wasm-rust / mcp）。
    New {
        /// 插件名称（小写字母、数字、`-` 或 `_`）。
        name: String,
        /// 模板类型：declarative | wasm-rust | mcp。
        #[arg(long, default_value = "declarative")]
        template: String,
        /// 父输出目录（默认当前目录）。
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// 管理已知 marketplace(Phase D stub:暂不执行 fetch)。
    Marketplace {
        #[command(subcommand)]
        action: MarketplaceAction,
    },
}

/// `zhuye hooks` 的三条子命令。
#[derive(Debug, Subcommand)]
enum HooksAction {
    /// 列全部已注册 hook 与启停状态。
    Ls,
    /// 禁用 hook(写入 `config.toml#hooks.disabled`)。
    Disable {
        /// hook 名(内置短名或 `plugin:<id>:<event>#<i>`)。
        name: String,
    },
    /// 启用 hook(从 `config.toml#hooks.disabled` 移除)。
    Enable {
        /// hook 名(内置短名或 `plugin:<id>:<event>#<i>`)。
        name: String,
    },
}

/// `zhuye preference` 的四条子命令(个性化审批门的用户侧)。
#[derive(Debug, Subcommand)]
enum PreferenceAction {
    /// 列全部偏好与状态(pending 项待用户确认,active 项参与注入)。
    Ls,
    /// 确认偏好(pending → active;模型经 preference 工具观察的项在此放行)。
    Accept {
        /// 偏好 key。
        key: String,
    },
    /// 拒绝偏好(该 key 不再被学习)。
    Reject {
        /// 偏好 key。
        key: String,
    },
    /// 删除偏好(「忘掉这条」)。
    Forget {
        /// 偏好 key。
        key: String,
    },
}

/// `zhuye lsp` 子命令(v0.5 Phase A:list + status)。
#[derive(Debug, Subcommand)]
enum LspAction {
    /// 列出已配置的 LSP server。
    List,
    /// 显示某个 LSP server 的完整配置。
    Status { name: String },
}

/// `zhuye eval` 子命令。
#[derive(Debug, Subcommand)]
enum EvalAction {
    /// 对评测用例集 JSON（或分离的 --outputs 文件）执行确定性评分与 pass@k 汇总。
    Score {
        /// 评测集 JSON 文件路径（支持单一 `{cases, outputs}`/`{cases, trials}` 或 `Vec<EvalCase>`）。
        suite: PathBuf,
        /// 可选的独立输出 JSON 文件（与 `Vec<EvalCase>` 配对）。
        #[arg(long)]
        outputs: Option<PathBuf>,
        /// 指定试验采样 k，启用 `pass@k` / `pass^k` 统计输出。
        #[arg(long)]
        k: Option<usize>,
        /// 以结构化 JSON 输出报告。
        #[arg(long)]
        json: bool,
    },
    /// 在临时隔离工作区运行 `EvalScenario` 端到端离线回放。
    Scenario {
        /// 场景 JSON 文件路径。
        scenario: PathBuf,
        /// 以结构化 JSON 输出报告。
        #[arg(long)]
        json: bool,
    },
    /// 检查 VCR 离线磁带文件格式与录制条目摘要。
    VcrCheck {
        /// VCR 磁带 JSON 文件路径。
        cassette: PathBuf,
        /// 以结构化 JSON 输出磁带内容。
        #[arg(long)]
        json: bool,
    },
}

/// `zhuye plugin marketplace` 子命令(Phase D:Git/File/Directory 真接通,Phase E:Url/Github/refresh)。
#[derive(Debug, Subcommand)]
enum MarketplaceAction {
    /// 列出已知 marketplace。
    Ls,
    /// 新增已知 marketplace。Phase D 真 fetch(Git/File/Directory),
    /// Phase E:Url/Github 也真接通。
    Add {
        /// marketplace 名(小写 kebab-case)。
        name: String,
        /// source 类型。
        #[arg(long, value_enum)]
        from: MarketplaceSourceKind,
        /// `--from github`:owner/name(例 `anthropics/claude-plugins-official`)。
        #[arg(long)]
        repo: Option<String>,
        /// `--from git` / `--from url`:远程 URL。
        #[arg(long)]
        url: Option<String>,
        /// `--from git`:branch / tag 名(可选,默认走 HEAD)。
        #[arg(long)]
        r#ref: Option<String>,
        /// `--from git`:精确 commit sha(可选,与 --ref 互斥语义)。
        #[arg(long)]
        sha: Option<String>,
        /// `--from file` / `--from directory`:本地路径。
        #[arg(long)]
        path: Option<String>,
    },
    /// 删除已知 marketplace(Phase D:真删 cache)。
    Remove {
        /// marketplace 名。
        name: String,
    },
    /// Phase E:触发一个或全部 marketplace 的增量刷新(覆盖已知 cache)。
    /// 不传 name = 刷全部 `auto_update = true` 的 marketplace。
    Refresh {
        /// 不传 = 刷全部 `auto_update = true` 的 marketplace。
        #[arg(long)]
        name: Option<String>,
    },
    /// v1.11 基建#13:按 GitHub topic 发现插件仓库(默认 `zhuye-plugin`)。
    /// 每条结果自带 `marketplace add ... --from github --repo` 现成命令,
    /// 复制执行即接入既有五源拉取链路。
    Discover {
        /// GitHub topic(默认 zhuye-plugin)。
        #[arg(long, default_value = "zhuye-plugin")]
        topic: String,
        /// 返回条数上限(1~100,GitHub per_page 上限)。
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

/// CLI 镜像 `zhuye_plugin::state::PluginScope`,给 clap derive。
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum CliPluginScope {
    Managed,
    User,
    Project,
    Local,
}

impl From<CliPluginScope> for PluginScope {
    fn from(s: CliPluginScope) -> Self {
        match s {
            CliPluginScope::Managed => PluginScope::Managed,
            CliPluginScope::User => PluginScope::User,
            CliPluginScope::Project => PluginScope::Project,
            CliPluginScope::Local => PluginScope::Local,
        }
    }
}

/// `--from` 的镜像 enum。Phase D:Git/File/Directory 真接通,Github/Url 报 Phase E stub。
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum MarketplaceSourceKind {
    Github,
    Git,
    Url,
    File,
    Directory,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // 全局 `--cwd` / `-C`:最早应用,后续 `current_dir()` / 配置路径都基于此。
    // 失败给出可读错误而非裸 IO 错误。
    if let Some(p) = &cli.cwd {
        std::env::set_current_dir(p).map_err(|e| anyhow::anyhow!("--cwd {}: {e}", p.display()))?;
    }
    // 无子命令时提示用法 —— 交互式 TUI / CLI 已拆分至独立仓库 ZhuYe-CLI。
    let command = match cli.command {
        Some(c) => c,
        None => {
            println!("ZhuYe agent runtime CLI。可用子命令见 `zhuye --help`。");
            println!();
            println!("交互式 TUI 已独立:见 https://github.com/Asketisch/ZhuYe-CLI");
            println!("headless 单轮对话:`zhuye exec \"你的问题\"`");
            return Ok(());
        }
    };
    let rt = tokio::runtime::Runtime::new()?;
    match command {
        Command::Exec { args } => zhuye_exec::run(args),
        Command::Serve { args } => zhuye_exec::serve::run_serve(args),
        Command::McpServe {
            allow_write,
            tools,
            token,
        } => rt.block_on(commands::mcp_serve::run(allow_write, token, tools)),
        Command::Discussion { action } => match action {
            DiscussionAction::Run { config, output } => rt
                .block_on(zhuye_discussion::cli::run(&config, output.as_deref()))
                .map_err(anyhow::Error::from),
            DiscussionAction::Ls { discussion_id } => {
                let base = zhuye_rollout::path::default_base();
                let sessions = if let Some(id) = discussion_id.as_deref() {
                    zhuye_rollout::index::list_sessions_with_discussion(&base, id)?
                } else {
                    // 未指定时 fallback 到普通 list_sessions(v0.2.4 简化为"列所有
                    // session"语义,因为 list_sessions_with_discussion 至少需要
                    // 一个 DiscussionTranscript 才匹配)。
                    zhuye_rollout::index::list_sessions(&base)?
                };
                if sessions.is_empty() {
                    println!("(no sessions found under {})", base.display());
                    return Ok(());
                }
                println!(
                    "{:<36}  {:<32}  {:<12}  {:>6}",
                    "session_id", "model", "started", "msgs"
                );
                for s in &sessions {
                    let model = truncate(&s.model, 32);
                    println!(
                        "{:<36}  {:<32}  {:<12}  {:>6}",
                        s.session_id.to_string(),
                        model,
                        s.started_at.format("%Y-%m-%d"),
                        s.message_count
                    );
                }
                Ok(())
            }
        },
        Command::Login {
            provider,
            api_key,
            force,
        } => commands::login::run(&provider, api_key, force),
        Command::Mcp { action } => match action {
            McpAction::Ls => commands::mcp::ls(),
            McpAction::Add {
                name,
                command,
                args,
                url,
                header,
                timeout_ms,
            } => commands::mcp::add(&name, command, args, url, header, timeout_ms),
            McpAction::Remove { name } => commands::mcp::remove(&name),
            McpAction::Registry { action } => match action {
                McpRegistryAction::Ls => commands::mcp::registry_ls(),
                McpRegistryAction::Show { id } => commands::mcp::registry_show(&id),
            },
            McpAction::Show { name } => commands::mcp::show(&name),
            McpAction::Auth { name } => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(commands::mcp::auth(&name))
            }
            McpAction::Test { name } => {
                let rt = tokio::runtime::Runtime::new()?;
                rt.block_on(commands::mcp::test(&name))
            }
            McpAction::Serve {
                allow_write,
                tools,
                token,
            } => rt.block_on(commands::mcp_serve::run(allow_write, token, tools)),
        },
        Command::Config { action } => match action {
            ConfigAction::Show { reveal } => commands::config::show(reveal),
            ConfigAction::Set { key, value } => commands::config::set(&key, &value),
            ConfigAction::Unset { key } => commands::config::unset(&key),
            ConfigAction::Edit => commands::config::edit(),
            ConfigAction::Ls => commands::config::ls(),
        },
        Command::Session { action } => match action {
            SessionAction::Ls { limit, model } => commands::session::ls(limit, model.as_deref()),
            SessionAction::Show { id } => commands::session::show(&id),
            SessionAction::Rm { id, yes } => commands::session::rm(&id, yes),
            SessionAction::Fork { id, branch } => commands::session::fork(&id, branch.as_deref()),
            SessionAction::Rename { id, name } => commands::session::rename(&id, &name),
            SessionAction::Export { id, out } => {
                rt.block_on(commands::session::export(&id, out.as_deref()))
            }
            SessionAction::Search { query, limit, json } => {
                commands::session::search(&query, limit, json)
            }
            SessionAction::Stats { workspace } => commands::session::stats(workspace.as_deref()),
        },
        Command::Secrets { action } => match action {
            SecretsAction::Set { name } => commands::secrets::set(&name),
            SecretsAction::Get { name } => commands::secrets::get(&name),
            SecretsAction::List => commands::secrets::list(),
            SecretsAction::Delete { name, yes } => commands::secrets::delete(&name, yes),
        },
        Command::Skill { action } => match action {
            SkillAction::Install { repo, dir } => {
                // 异步安装(reqwest);一次性 runtime,与 marketplace add 同款。
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?;
                rt.block_on(plugin::skill_install(&repo, dir.as_deref()))
            }
            SkillAction::Lock { dir, out } => {
                let skills_dir = match dir {
                    Some(d) => d,
                    None => zhuye_fs::data_dir()
                        .ok_or_else(|| anyhow::anyhow!("无法解析用户数据目录，请传入 --dir"))?
                        .join("skills"),
                };
                let lock_path = out.unwrap_or_else(|| skills_dir.join("skills.lock.json"));
                let lock =
                    zhuye_skills::market::supply_chain::generate_lock_for_directory(&skills_dir)
                        .map_err(|e| anyhow::anyhow!(e))?;
                lock.save_to_file(&lock_path)?;
                println!(
                    "已写入技能锁文件：{}（共 {} 项）",
                    lock_path.display(),
                    lock.len()
                );
                Ok(())
            }
            SkillAction::VerifyLock { dir, lock_file } => {
                let skills_dir = match dir {
                    Some(d) => d,
                    None => zhuye_fs::data_dir()
                        .ok_or_else(|| anyhow::anyhow!("无法解析用户数据目录，请传入 --dir"))?
                        .join("skills"),
                };
                let lock_path = lock_file.unwrap_or_else(|| skills_dir.join("skills.lock.json"));
                let lock =
                    zhuye_skills::market::supply_chain::SkillsLock::load_from_file(&lock_path)
                        .map_err(|e| anyhow::anyhow!(e))?
                        .ok_or_else(|| anyhow::anyhow!("锁文件不存在：{}", lock_path.display()))?;
                let mismatches = lock
                    .verify_directory(&skills_dir)
                    .map_err(|e| anyhow::anyhow!(e))?;
                if mismatches.is_empty() {
                    println!(
                        "技能完整性校验通过：{}（共 {} 项）",
                        lock_path.display(),
                        lock.len()
                    );
                    Ok(())
                } else {
                    for m in &mismatches {
                        eprintln!(
                            "锁不一致 {}: expected={}, actual={:?}",
                            m.name, m.expected, m.actual
                        );
                    }
                    anyhow::bail!("技能完整性校验失败（{} 项不一致）", mismatches.len());
                }
            }
        },
        Command::Traces { action } => match action {
            TracesAction::Ls { limit } => commands::traces::ls(limit),
            TracesAction::Show { id } => commands::traces::show(&id),
        },
        Command::Doctor {
            check_network,
            dump_config,
        } => rt.block_on(commands::doctor::run(check_network, dump_config)),
        Command::Models { action } => {
            let code = match action {
                ModelsAction::List {
                    provider,
                    free_only,
                    json,
                    timeout_secs,
                } => rt.block_on(commands::models::list(commands::models::ListArgs {
                    provider,
                    free_only,
                    json,
                    timeout_secs,
                }))?,
                ModelsAction::Pick {
                    provider,
                    free_only,
                    prefer,
                    timeout_secs,
                } => rt.block_on(commands::models::pick(commands::models::PickArgs {
                    provider,
                    free_only,
                    prefer,
                    timeout_secs,
                }))?,
            };
            // 退出码约定:0 成功;2 provider 无清单能力;3 无匹配模型。
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Init { force } => {
            let existed = std::env::current_dir()
                .ok()
                .is_some_and(|d| d.join("AGENTS.md").exists());
            let path = commands::init::run(force)?;
            if existed && !force {
                println!("AGENTS.md 已存在,跳过(用 --force 覆盖):{}", path.display());
            } else {
                println!("已生成 {}:请按项目实际情况填充 TODO 段落。", path.display());
            }
            Ok(())
        }
        Command::Update { check_only } => commands::update::run(check_only),
        Command::Plugin { action } => match action {
            PluginAction::Install { path, scope } => {
                rt.block_on(plugin::install(&path, scope.into()))
            }
            PluginAction::InstallRelease {
                name,
                repo,
                tag,
                triple,
                api_base,
                scope,
            } => rt.block_on(plugin::install_release(
                &name,
                repo.as_deref(),
                tag.as_deref(),
                triple.as_deref(),
                api_base.as_deref(),
                scope.into(),
            )),
            PluginAction::List => plugin::list(),
            PluginAction::Info { id } => plugin::info(&id),
            PluginAction::Enable { id } => plugin::enable(&id),
            PluginAction::Disable { id } => plugin::disable(&id),
            PluginAction::Uninstall { id, scope, yes } => plugin::uninstall(&id, scope.into(), yes),
            PluginAction::Show { id } => plugin::show_manifest(&id),
            PluginAction::Validate { path, strict } => plugin::validate(&path, strict),
            PluginAction::New {
                name,
                template,
                dir,
            } => plugin::scaffold_new(&name, &template, &dir).map(|_| ()),
            PluginAction::Marketplace { action: ma } => match ma {
                MarketplaceAction::Ls => plugin::marketplace_ls(),
                MarketplaceAction::Add {
                    name,
                    from,
                    repo,
                    url,
                    r#ref,
                    sha,
                    path,
                } => rt.block_on(plugin::marketplace_add(
                    &name,
                    from,
                    repo.as_deref(),
                    url.as_deref(),
                    r#ref.as_deref(),
                    sha.as_deref(),
                    path.as_deref(),
                )),
                MarketplaceAction::Remove { name } => plugin::marketplace_remove(&name),
                MarketplaceAction::Refresh { name } => {
                    rt.block_on(plugin::marketplace_refresh(name.as_deref()))
                }
                MarketplaceAction::Discover { topic, limit } => {
                    rt.block_on(plugin::marketplace_discover(&topic, limit))
                }
            },
        },
        Command::Lsp { action } => match action {
            LspAction::List => commands::lsp::list(),
            LspAction::Status { name } => commands::lsp::status(&name),
        },
        Command::Hooks { action } => match action {
            HooksAction::Ls => commands::hooks::ls(),
            HooksAction::Disable { name } => commands::hooks::disable(&name),
            HooksAction::Enable { name } => commands::hooks::enable(&name),
        },
        Command::Preference { action } => match action {
            PreferenceAction::Ls => commands::preference::ls(),
            PreferenceAction::Accept { key } => commands::preference::accept(&key),
            PreferenceAction::Reject { key } => commands::preference::reject(&key),
            PreferenceAction::Forget { key } => commands::preference::forget(&key),
        },
        Command::Task { action } => match action {
            TaskAction::Ls {
                list,
                include_deleted,
            } => rt.block_on(commands::task::ls(list.as_deref(), include_deleted)),
            TaskAction::Show { list, task_id } => rt.block_on(commands::task::show(&list, task_id)),
            TaskAction::Create {
                subject,
                description,
                list,
                active_form,
            } => {
                // 空 list → fallback 到 "$USER" 或 "default"(CLI 无 session 上下文)。
                let list_id = if list.is_empty() {
                    std::env::var("USER")
                        .or_else(|_| std::env::var("USERNAME"))
                        .unwrap_or_else(|_| "default".to_string())
                } else {
                    list
                };
                rt.block_on(commands::task::create(
                    &subject,
                    &description,
                    &list_id,
                    active_form.as_deref(),
                ))
            }
            TaskAction::Update {
                task_id,
                list,
                status,
                subject,
            } => rt.block_on(commands::task::update(
                task_id,
                &list,
                status.as_deref(),
                subject.as_deref(),
            )),
            TaskAction::Stop { task_id, list } => rt.block_on(commands::task::stop(&list, task_id)),
            TaskAction::Purge { team, list, yes } => {
                commands::task::purge(team.as_deref(), list.as_deref(), yes)
            }
            TaskAction::Team { action: ta } => match ta {
                TeamAction::Ls => rt.block_on(commands::task::team_ls()),
                TeamAction::Show { name } => rt.block_on(commands::task::team_show(&name)),
                TeamAction::Create { name, description } => {
                    rt.block_on(commands::task::team_create(&name, description.as_deref()))
                }
                TeamAction::Delete { name, yes } => {
                    rt.block_on(commands::task::team_delete(&name, yes))
                }
                TeamAction::Sync { list_specs } => {
                    rt.block_on(commands::task::team_sync(list_specs))
                }
            },
        },
        Command::Pipeline { action } => match action {
            PipelineAction::Run {
                config,
                topic,
                failure_policy,
                output,
                inputs,
            } => rt.block_on(commands::pipeline::run(
                &config,
                &topic,
                failure_policy.as_deref(),
                output.as_deref(),
                &inputs,
            )),
            PipelineAction::Team { name, topic } => {
                rt.block_on(commands::pipeline::run_team(&name, &topic))
            }
        },
        Command::Security { action } => match action {
            SecurityAction::Audit { path } => commands::security::run_audit(path),
            SecurityAction::AuditVerify { path, json } => {
                commands::security::run_audit_verify(path, json)
            }
        },
        Command::Workspace { action } => match action {
            WorkspaceAction::Ls => commands::workspace::run_ls_hint(),
            WorkspaceAction::Clone {
                url,
                dest,
                branch,
                depth,
            } => commands::workspace::run_clone(url, dest, branch, depth),
        },
        Command::Eval { action } => match action {
            EvalAction::Score {
                suite,
                outputs,
                k,
                json,
            } => commands::eval::run_score(&suite, outputs.as_deref(), k, json),
            EvalAction::Scenario { scenario, json } => {
                rt.block_on(commands::eval::run_scenario(&scenario, json))
            }
            EvalAction::VcrCheck { cassette, json } => {
                commands::eval::check_vcr_cassette(&cassette, json)
            }
        },
        Command::Version => {
            println!("zhuye {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Capabilities { json } => commands::capabilities::run(json),
    }
}

/// 字符串按 UTF-8 字符边界截断到 `max_chars`,超出追加 `…`。
fn truncate(s: &str, max_chars: usize) -> String {
    // 恰好等于上限时不截断(此前 off-by-one:丢最后一个字符换 '…')。
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out = String::new();
    for (count, c) in s.chars().enumerate() {
        if count >= max_chars.saturating_sub(1) {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}
