//! 统一命令语义分析（F04 只读语义 + 命令安全分级 + 风险标签）。
//!
//! 将原先分散在 `permissions::readonly`、`hooks::bash_classify`
//! 与 `tools::builtins::exec::bash::naive_argv` 的三套命令判定逻辑收口
//! 到同一模块，作为资源层的单一事实源供 `hooks` 与 `tools` 复用。

use regex::{Regex, RegexSet};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use zhuye_protocol::RiskLevel;

use crate::policy::{RiskLabel, classify_risk};

/// 一条命令的读写语义判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessKind {
    /// 纯读(可自动放行)。
    ReadOnly,
    /// 会写(需审批)。
    Writes,
    /// 判不准(保守按"会写"处理)。
    Unknown,
    /// 包装器 / 动态执行,内容不可静态判定(必须审批)。
    Opaque,
}

impl AccessKind {
    /// 是否可自动放行(仅 ReadOnly)。
    pub fn is_auto_allow(self) -> bool {
        matches!(self, AccessKind::ReadOnly)
    }

    pub fn label(self) -> &'static str {
        match self {
            AccessKind::ReadOnly => "read_only",
            AccessKind::Writes => "writes",
            AccessKind::Unknown => "unknown",
            AccessKind::Opaque => "opaque",
        }
    }
}

/// Bash 命令安全分类 —— 供 Plan/询问档与风险分级使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashCommandClass {
    /// 只读/低风险;Plan 与询问档可跳过拦截或降级提示。
    Safe,
    /// 有副作用但可控;走 Medium 风险审批。
    Risky,
    /// 破坏性/系统级操作;走 High 风险审批。
    Dangerous,
}

impl BashCommandClass {
    /// 映射到协议层 [`RiskLevel`]。
    pub fn risk_level(self) -> RiskLevel {
        match self {
            Self::Safe => RiskLevel::Low,
            Self::Risky => RiskLevel::Medium,
            Self::Dangerous => RiskLevel::High,
        }
    }

    fn max(self, other: Self) -> Self {
        match (self, other) {
            (Self::Dangerous, _) | (_, Self::Dangerous) => Self::Dangerous,
            (Self::Risky, _) | (_, Self::Risky) => Self::Risky,
            _ => Self::Safe,
        }
    }
}

/// 统一命令语义裁决结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandVerdict {
    /// Auto 模式下的只读/写入/不透明语义。
    pub access: AccessKind,
    /// Plan / Prompt 模式及风险定级使用的安全等级。
    pub class: BashCommandClass,
    /// 映射后的协议层风险等级。
    pub risk: RiskLevel,
    /// 策略引擎识别出的风险标签（如 `PrivilegeEscalation` / `PermanentDelete`）。
    pub labels: Vec<RiskLabel>,
}

/// 命令语义分析入口。
pub struct CommandSemantics;

impl CommandSemantics {
    /// 对整条 shell 命令行执行统一语义裁决。
    pub fn classify(cmd: &str) -> CommandVerdict {
        let access = classify_shell_access(cmd);
        let class = classify_command(cmd);
        let risk = class.risk_level();
        let labels = classify_risk("bash", Some(cmd), None);
        CommandVerdict {
            access,
            class,
            risk,
            labels,
        }
    }
}

/// 把单个命令段切成 argv（保守的空白切分）。
///
/// **保守原则**：命令里出现引号 / 反引号 / `$` / 重定向 / 括号时直接返回空向量 ——
/// 那意味着需要真正的 shell 解析才能确定 argv，空向量让调用方回落审批，避免绕过。
pub fn naive_argv(segment: &str) -> Vec<String> {
    if segment.contains(['\'', '"', '`', '$', '\\', '<', '>', '(', ')', '{', '}']) {
        return Vec::new();
    }
    segment
        .split_whitespace()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// 按复合分隔符分段并逐段判断命令读写语义；任一段非 `ReadOnly` 即返回该段结果。
pub fn classify_shell_access(cmd: &str) -> AccessKind {
    let segments = zhuye_protocol::split_shell_segments(cmd);
    if segments.is_empty() {
        return AccessKind::Unknown;
    }
    let mut saw_non_empty = false;
    for seg in segments {
        if seg.trim().is_empty() {
            continue;
        }
        saw_non_empty = true;
        let argv = naive_argv(seg);
        if argv.is_empty() {
            return AccessKind::Unknown;
        }
        // F04 安全补丁：重定向写文件，保守拦下。
        if argv
            .iter()
            .any(|t| t == ">" || t == ">>" || t == "<>" || t == "&>")
        {
            return AccessKind::Writes;
        }
        let kind = classify_access(&argv);
        if !kind.is_auto_allow() {
            return kind;
        }
    }
    if saw_non_empty {
        // 修复原因/依据：此前 `classify_command` 将 15 项凭证后缀升级为 Risky（Medium），
        // 但 `authorizer.rs` 在默认 `PermissionMode::Auto` 下不强制审批 Medium，导致
        // `cat ~/.ssh/id_rsa` 等只读凭证命令无审批放行。此处仅针对凭证后缀禁止 auto-allow
        // （不拦截 `/etc`、`/usr` 等系统目录，避免误伤 `cat /etc/os-release` 等排查命令）。
        if SENSITIVE_CREDENTIAL_PATH_PATTERN.is_match(&cmd.to_ascii_lowercase()) {
            return AccessKind::Unknown;
        }
        AccessKind::ReadOnly
    } else {
        AccessKind::Unknown
    }
}

/// 判定一条命令(已切好的 argv)。
///
/// `argv[0]` 是程序名,其余是参数。空 argv → `Unknown`。
pub fn classify_access(argv: &[String]) -> AccessKind {
    let Some(program) = argv.first().map(|s| basename(s)) else {
        return AccessKind::Unknown;
    };
    let args = &argv[1..];

    // 1) 包装器 / 动态执行:内容不可静态判定 → Opaque。
    if is_opaque_program(program) {
        return AccessKind::Opaque;
    }

    // 2) 已知只读程序(整条命令无写语义)。
    if is_always_readonly_program(program) {
        if has_readonly_program_side_effect(program, args) {
            return if is_readonly_opaque_flag(program, args) {
                AccessKind::Opaque
            } else {
                AccessKind::Writes
            };
        }
        return AccessKind::ReadOnly;
    }

    // 3) 已知会写的程序。
    if is_always_write_program(program) {
        return AccessKind::Writes;
    }

    // 4) 子命令粒度的程序。
    match program {
        "git" => classify_git(args),
        "gh" => classify_gh(args),
        "npm" | "pnpm" | "yarn" | "cargo" => classify_package_manager(program, args),
        _ => AccessKind::Unknown,
    }
}

static INTERPRETER_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(^|[|;&]\s*)(sh|bash|zsh|fish|python3?|ruby|perl|node)(\s|$)")
        .expect("interpreter pattern")
});

static SENSITIVE_CREDENTIAL_PATH_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    // 复用 `zhuye_sandbox::SENSITIVE_READ_SUFFIXES` 单一事实源匹配 15 项家目录凭证路径。
    // 注：命令行字符串匹配可被引号拆分/解释器绕过，仅作审批门控提示，绝不替代 macOS Seatbelt
    // 等 OS 级只读隔离。
    let cred_suffixes = zhuye_sandbox::SENSITIVE_READ_SUFFIXES
        .iter()
        .map(|s| regex::escape(&s.to_ascii_lowercase()))
        .collect::<Vec<_>>()
        .join("|");
    let pattern = format!(
        r#"(^|[[:space:]'"=])(~|\$home|\$\{{home\}}|/home/[^/[:space:]'"]+|/users/[^/[:space:]'"]+)/({cred_suffixes})(/|[[:space:]'"]|$)"#
    );
    Regex::new(&pattern).expect("sensitive credential path pattern")
});

static SENSITIVE_SYSTEM_PATH_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(^|[[:space:]'"])(/etc|/var|/usr|/bin|/sbin|/boot|/dev|/proc|/sys)(/|[[:space:]'"]|$)"#,
    )
    .expect("sensitive system path pattern")
});

/// 对 shell 命令做启发式分级。管道/链式命令取各段中最严等级。
pub fn classify_command(cmd: &str) -> BashCommandClass {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return BashCommandClass::Safe;
    }

    let lower = trimmed.to_ascii_lowercase();
    let has_complex_substitution = trimmed.contains("$(")
        || trimmed.contains('`')
        || trimmed.contains("<<<")
        || trimmed.contains("<(")
        || trimmed.contains(">(")
        || trimmed.contains('\n');
    let invokes_interpreter = INTERPRETER_PATTERN.is_match(&lower);
    let touches_sensitive_path = SENSITIVE_SYSTEM_PATH_PATTERN.is_match(&lower)
        || SENSITIVE_CREDENTIAL_PATH_PATTERN.is_match(&lower);

    // 危险模式可能在管道分隔符两侧，先对整条命令扫一遍再判定复杂度短路。
    if DANGEROUS_PATTERNS.is_match(&lower) {
        return BashCommandClass::Dangerous;
    }

    if has_complex_substitution || invokes_interpreter || touches_sensitive_path {
        return BashCommandClass::Risky;
    }

    let mut worst = BashCommandClass::Safe;
    for segment in zhuye_protocol::split_shell_segments(trimmed) {
        let class = classify_segment(segment.trim());
        worst = worst.max(class);
        if worst == BashCommandClass::Dangerous {
            break;
        }
    }
    worst
}

fn classify_segment(segment: &str) -> BashCommandClass {
    let lower = segment.to_ascii_lowercase();
    if DANGEROUS_PATTERNS.is_match(&lower) {
        return BashCommandClass::Dangerous;
    }
    if RISKY_PATTERNS.is_match(&lower) {
        return BashCommandClass::Risky;
    }
    if SAFE_PATTERNS.is_match(segment.trim()) {
        // 修复原因/依据：此前 `bash_classify` 只检查 `find -delete/-exec` 与 `>` 重定向，
        // 遗漏了 `readonly.rs` 已覆盖的 `rg --pre`、`sort -o/--compress-program`、`diff --output`
        // 与 `git -c/--exec-path/--output` 等动态执行/写文件选项，导致不同模式语义分裂。
        if segment_writes_files(segment) || segment_has_mutating_readonly_flags(segment) {
            return BashCommandClass::Risky;
        }
        return BashCommandClass::Safe;
    }
    // 未知命令保守归为 Risky,避免误放行。
    BashCommandClass::Risky
}

fn segment_has_mutating_readonly_flags(segment: &str) -> bool {
    let tokens: Vec<String> = segment.split_whitespace().map(str::to_string).collect();
    let Some(program) = tokens.first().map(|s| basename(s)) else {
        return false;
    };
    let args = &tokens[1..];
    if has_readonly_program_side_effect(program, args) {
        return true;
    }
    if program == "git" {
        if git_has_mutating_global_flag(args) {
            return true;
        }
        // `git grep -O` / `--open-files-in-pager` 会启动外部命令。
        if args.iter().any(|arg| {
            arg == "-O"
                || arg == "--open-files-in-pager"
                || arg.starts_with("--open-files-in-pager=")
                || (arg.starts_with("-O") && arg.len() > 2)
        }) {
            return true;
        }
        if args
            .iter()
            .any(|arg| arg == "--output" || arg.starts_with("--output="))
        {
            return true;
        }
    }
    false
}

fn is_readonly_opaque_flag(program: &str, args: &[String]) -> bool {
    (program == "sort" && args.iter().any(|arg| arg.starts_with("--compress-program")))
        || (program == "rg"
            && args
                .iter()
                .any(|arg| arg == "--pre" || arg.starts_with("--pre=")))
        || (program == "fd" && fd_has_exec_flag(args))
}

fn fd_has_exec_flag(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "-x"
            || arg == "-X"
            || arg == "--exec"
            || arg == "--exec-batch"
            || arg.starts_with("--exec=")
            || arg.starts_with("--exec-batch=")
            || (arg.starts_with("-x") && arg.len() > 2)
            || (arg.starts_with("-X") && arg.len() > 2)
    })
}

fn has_readonly_program_side_effect(program: &str, args: &[String]) -> bool {
    // `find -delete` / `find -exec` 会写/执行 —— 例外。
    if program == "find"
        && has_any_flag(
            args,
            &[
                "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf",
                "-fls",
            ],
        )
    {
        return true;
    }
    // `fd -x` / `fd -X` / `fd --exec` / `fd --exec-batch` 会执行任意子命令。
    if program == "fd" && fd_has_exec_flag(args) {
        return true;
    }
    // `sort -o file` 会写；`--compress-program` 会执行外部程序。
    if program == "sort"
        && (args.iter().any(|arg| {
            arg == "-o"
                || arg.starts_with("-o")
                || arg == "--output"
                || arg.starts_with("--output=")
        }) || args.iter().any(|arg| arg.starts_with("--compress-program")))
    {
        return true;
    }
    // `rg --pre=...` 会执行外部预处理器。
    if program == "rg"
        && args
            .iter()
            .any(|arg| arg == "--pre" || arg.starts_with("--pre="))
    {
        return true;
    }
    // `diff --output=...` 会写文件。
    if program == "diff"
        && args
            .iter()
            .any(|arg| arg == "--output" || arg.starts_with("--output="))
    {
        return true;
    }
    false
}

fn git_has_mutating_global_flag(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "-c"
            || (arg.starts_with("-c") && arg.len() > 2)
            || arg.starts_with("--config-env")
            || arg.starts_with("--exec-path")
            || arg == "--output"
            || arg.starts_with("--output=")
    })
}

/// 启发式判断单条命令段是否经重定向 / `find` 突变谓词产生写副作用。
fn segment_writes_files(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    if lower.contains("-delete")
        || lower.contains("-exec ")
        || lower.contains("-execdir ")
        || lower.contains("-ok ")
        || lower.contains("-okdir ")
        || lower.ends_with("-exec")
        || lower.ends_with("-delete")
    {
        return true;
    }
    let bytes = segment.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'>' {
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            return true;
        }
        let mut j = i + 1;
        while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'&' {
            i = j + 1;
            continue;
        }
        let token_end = bytes[j..]
            .iter()
            .position(|b| matches!(b, b' ' | b'\t' | b';' | b'|' | b'&'))
            .map_or(bytes.len(), |p| j + p);
        let target = segment[j..token_end].to_ascii_lowercase();
        if !(target == "/dev/null"
            || target == "/dev/stdout"
            || target == "/dev/stderr"
            || target == "/dev/tty")
        {
            return true;
        }
        i = token_end.max(i + 1);
    }
    false
}

/// 取程序名(去目录前缀;`/usr/bin/git` → `git`)。
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn has_any_flag(args: &[String], flags: &[&str]) -> bool {
    args.iter().any(|a| flags.contains(&a.as_str()))
}

fn is_opaque_program(program: &str) -> bool {
    matches!(
        program,
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "csh" | "tcsh"
    ) || matches!(
        program,
        "eval" | "exec" | "xargs" | "parallel" | "source" | "."
    )
}

/// 整条命令只读的程序(不含写子命令变体)。
fn is_always_readonly_program(program: &str) -> bool {
    matches!(
        program,
        // 查看类(注意: `env` 若带子命令/参数可执行任意程序,交由子命令粒度处理)。
        "ls" | "cat" | "head" | "tail" | "wc" | "stat"
        | "du" | "df" | "pwd" | "whoami" | "id" | "uname" | "hostname" | "date"
        | "uptime" | "ps" | "printenv" | "which" | "whereis" | "type"
        | "dirname" | "basename" | "realpath" | "readlink"
        // 搜索类
        | "grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack" | "fd" | "locate"
        | "find" | "tree"
        // 文本处理(纯 stdout)
        | "sort" | "uniq" | "cut" | "tr" | "diff" | "cmp"
        | "comm" | "join" | "paste" | "column" | "nl" | "rev" | "fold" | "expand"
        // 编码 / 摘要
        | "base64" | "md5" | "md5sum" | "shasum" | "sha256sum" | "sha1sum"
        | "od" | "hexdump" | "jq" | "tomlq"
        // 环境探测
        | "true" | "false" | "test" | "[" | "echo" | "printf"
        // 解析查询
        | "dig" | "nslookup" | "host"
    )
}

fn is_always_write_program(program: &str) -> bool {
    matches!(
        program,
        "rm" | "rmdir"
            | "mv"
            | "cp"
            | "ln"
            | "chmod"
            | "chown"
            | "chgrp"
            | "touch"
            | "mkdir"
            | "tee"
            | "truncate"
            | "dd"
            | "shred"
            | "install"
            | "rsync"
    )
}

/// `git` 子命令粒度。
fn classify_git(args: &[String]) -> AccessKind {
    // Git 的配置覆盖、外部程序和输出路径可产生副作用，不能视为只读。
    if git_has_mutating_global_flag(args) {
        return AccessKind::Opaque;
    }
    // 跳过全局选项(`-C <dir>` / `--no-pager`),找到子命令。
    let mut idx = 0;
    while idx < args.len() {
        let a = &args[idx];
        if a == "-C" || a == "-c" || a == "--git-dir" || a == "--work-tree" {
            idx += 2;
            continue;
        }
        if a.starts_with('-') {
            idx += 1;
            continue;
        }
        break;
    }
    let Some(sub) = args.get(idx).map(|s| s.as_str()) else {
        return AccessKind::ReadOnly;
    };
    let rest = &args[idx + 1..];

    match sub {
        // `git grep -O` / `--open-files-in-pager` 可启动任意外部编辑器/分页器。
        "grep" => {
            if rest.iter().any(|arg| {
                arg == "-O"
                    || arg == "--open-files-in-pager"
                    || arg.starts_with("--open-files-in-pager=")
                    || (arg.starts_with("-O") && arg.len() > 2)
            }) {
                AccessKind::Opaque
            } else {
                AccessKind::ReadOnly
            }
        }
        // 纯读子命令（修复原因/依据：ls-remote 可触发远端网络请求及 SSH/credential helper，不归入本地只读。）
        "status" | "log" | "diff" | "show" | "blame" | "annotate" | "describe" | "rev-parse"
        | "rev-list" | "ls-files" | "ls-tree" | "cat-file" | "for-each-ref" | "shortlog"
        | "whatchanged" | "version" | "help" | "count-objects" | "fsck" => AccessKind::ReadOnly,

        // 修复原因：reflog 的 expire / delete 会修改仓库，不能整个子命令放行。
        "reflog" => match rest.first().map(String::as_str) {
            None | Some("show" | "list" | "exists") => AccessKind::ReadOnly,
            _ => AccessKind::Writes,
        },

        // `git config`:仅纯读查询且不含写/编辑选项时判定为 ReadOnly。
        "config" => {
            let mutates = has_any_flag(
                rest,
                &[
                    "--add",
                    "--replace-all",
                    "--unset",
                    "--unset-all",
                    "--rename-section",
                    "--remove-section",
                    "--edit",
                    "-e",
                ],
            );
            if !mutates
                && (has_any_flag(
                    rest,
                    &["--get", "--get-all", "--get-regexp", "--list", "-l"],
                ) || rest.is_empty())
            {
                AccessKind::ReadOnly
            } else {
                AccessKind::Writes
            }
        }

        // `git branch`:带 `-a` / `-v` / `--list` 是读,其余(创建/删除/改名)是写。
        "branch" => {
            if has_any_flag(rest, &["-a", "-v", "-vv", "--list", "--show-current"])
                && !has_any_flag(
                    rest,
                    &[
                        "-d", "-D", "-m", "-M", "-c", "-C", "--delete", "--move", "--copy",
                        "--force", "-f",
                    ],
                )
            {
                AccessKind::ReadOnly
            } else {
                AccessKind::Writes
            }
        }

        // `git tag`:带 `-l` / `--list` 且不含创建/删除/签名/编辑选项时才是读。
        "tag" => {
            let mutates = has_any_flag(
                rest,
                &[
                    "-d",
                    "--delete",
                    "-a",
                    "--annotate",
                    "-s",
                    "--sign",
                    "-u",
                    "--local-user",
                    "-m",
                    "--message",
                    "-F",
                    "--file",
                    "-f",
                    "--force",
                    "-e",
                    "--edit",
                    "-v",
                    "--verify",
                ],
            );
            if rest.is_empty() || (has_any_flag(rest, &["-l", "--list"]) && !mutates) {
                AccessKind::ReadOnly
            } else {
                AccessKind::Writes
            }
        }
        "remote" => {
            if rest
                .iter()
                .all(|arg| matches!(arg.as_str(), "-v" | "--verbose"))
            {
                AccessKind::ReadOnly
            } else {
                AccessKind::Writes
            }
        }

        // 明确写入类
        "commit" | "add" | "rm" | "mv" | "reset" | "checkout" | "switch" | "restore" | "merge"
        | "rebase" | "cherry-pick" | "revert" | "push" | "fetch" | "pull" | "clone" | "init"
        | "clean" | "stash" | "apply" | "am" | "gc" | "prune" | "filter-branch" | "update-ref"
        | "worktree" | "submodule" | "notes" | "archive" | "bundle" | "repack" => {
            AccessKind::Writes
        }

        _ => AccessKind::Unknown,
    }
}

/// `gh` 多词粒度:`gh pr view` 读,`gh pr create` 写。
fn classify_gh(args: &[String]) -> AccessKind {
    let Some(noun) = args.first().map(|s| s.as_str()) else {
        return AccessKind::Unknown;
    };
    if noun == "api" {
        if args.iter().skip(1).any(|arg| {
            arg == "-f"
                || arg == "-F"
                || arg == "--field"
                || arg == "--raw-field"
                || arg == "--input"
                || arg.starts_with("--field=")
                || arg.starts_with("--raw-field=")
                || arg.starts_with("--input=")
                || (arg.starts_with("-f") && arg.len() > 2)
                || (arg.starts_with("-F") && arg.len() > 2)
        }) {
            return AccessKind::Writes;
        }
        let mut index = 1;
        while index < args.len() {
            let arg = &args[index];
            let value = if arg == "-X" || arg == "--method" {
                index += 1;
                match args.get(index) {
                    Some(value) => Some(value.as_str()),
                    None => return AccessKind::Unknown,
                }
            } else {
                arg.strip_prefix("--method=")
                    .or_else(|| arg.strip_prefix("-X").filter(|v| !v.is_empty()))
            };
            if let Some(value) = value
                && !value.eq_ignore_ascii_case("GET")
            {
                return AccessKind::Writes;
            }
            index += 1;
        }
        return AccessKind::ReadOnly;
    }
    let Some(verb) = args.get(1).map(|s| s.as_str()) else {
        return AccessKind::Unknown;
    };

    let read_verbs = ["view", "list", "status", "diff", "checks"];
    if read_verbs.contains(&verb) {
        return AccessKind::ReadOnly;
    }
    let write_verbs = [
        "create", "merge", "close", "reopen", "edit", "delete", "comment", "review", "approve",
        "ready", "lock", "unlock", "transfer", "pin", "unpin", "rerun", "cancel", "add", "remove",
        "set", "submit", "publish", "upload", "release", "download",
    ];
    if write_verbs.contains(&verb) {
        return AccessKind::Writes;
    }
    AccessKind::Unknown
}

/// 包管理器:`npm ls` / `pnpm list` / `cargo metadata` 读;`install` / `add` 写。
fn classify_package_manager(program: &str, args: &[String]) -> AccessKind {
    let Some(sub) = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
    else {
        return AccessKind::Unknown;
    };
    if sub == "audit" {
        // `npm audit fix` 会修改 lockfile 与依赖目录，仅纯审计为只读。
        if args.iter().any(|a| a == "fix" || a == "--fix") {
            return AccessKind::Writes;
        }
        return AccessKind::ReadOnly;
    }
    let read_subs = [
        "ls", "list", "view", "info", "search", "outdated", "why", "metadata", "tree",
    ];
    if read_subs.contains(&sub) {
        return AccessKind::ReadOnly;
    }
    let write_subs = [
        "install",
        "i",
        "add",
        "remove",
        "rm",
        "uninstall",
        "update",
        "upgrade",
        "publish",
        "build",
        "run",
        "exec",
        "link",
        "init",
        "new",
        "clean",
        "prune",
        "test",
    ];
    if write_subs.contains(&sub) {
        return AccessKind::Writes;
    }
    let _ = program;
    AccessKind::Unknown
}

static DANGEROUS_PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\bsudo\b",
        r"\bsu\s+-",
        r"rm\s+.*(-[^\s]*r|r[^\s]*-)",
        r"rm\s+-rf\b",
        r"rm\s+-fr\b",
        r"chmod\s+.*777",
        r"chmod\s+-R\s+777",
        r"(curl|wget)\s+[^\n|]*\|\s*(ba)?sh",
        r"\bdd\s+if=",
        r"\b(mkfs|fdisk|parted)\b",
        r"kill\s+-9\b",
        r"\bkillall\b",
        r"\b(shutdown|reboot|halt|poweroff)\b",
        r">\s*/dev/(sd[a-z]|nvme|disk\d?|vd|loop)",
        r"\beval\b",
        r"\bnc\s+-l",
        r"git\s+push\s+[^\n]*(-f|--force)",
        r"docker\s+run\s+[^\n]*--privileged",
        r":\(\)\s*\{",
        r"mv\s+/",
        r"cp\s+/",
        r"\|\s*sudo\b",
    ])
    .expect("dangerous patterns")
});

static RISKY_PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\bgit\s+(push|commit|merge|rebase|reset|clean|stash\s+drop)\b",
        r"\b(npm|yarn|pnpm)\s+(install|uninstall|publish|link)\b",
        r"\bcargo\s+(install|publish)\b",
        r"\b(pip|pip3)\s+install\b",
        r"\b(rm|mv|cp|mkdir|touch|chmod|chown)\b",
        r"\bsed\s+-i",
        r"\b(docker|podman)\b",
        r"\bmake\b",
        r"\bcargo\s+(build|run)\b",
        r"\bnpm\s+run\b",
    ])
    .expect("risky patterns")
});

static SAFE_PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        // awk / sed / xargs / env 可执行子命令或写文件：仅收紧到无副作用纯打印/范围查看形态。
        r"^(echo|printf)\b",
        r"^(ls|cat|head|tail|wc|pwd|which|type|date|uname|file|stat|du|df|sort|uniq)\b",
        r"^(grep|rg|find|tree|jq|fd)\b",
        r"^sed\s+-n\s+'?[0-9]+(?:,[0-9]+)?p'?\s+[^\s;&|<>$`()\-][^\s;&|<>$`()]*(?:\s+[^\s;&|<>$`()\-][^\s;&|<>$`()]*)*\s*$",
        r"^(basename|dirname|realpath|readlink|diff|cmp|shasum|md5sum|md5)\b",
        r"^(mdls|sw_vers|identify)\b",
        r"^sips\s+(-g\b|--getProperty\b)",
        r"^xargs(?:\s+(?:-0|-r|--null|--no-run-if-empty))*\s+(grep|tree|jq|head|tail|cat|ls|wc|uniq|file|stat|identify|mdls|basename|dirname)(?:\s|$)",
        r"^git\s+(status|log|diff|show|rev-parse|describe|stash\s+list)\b",
        r"^git\s+config(?:\s+(?:--local|--global|--system|--worktree|--show-origin|--show-scope|--name-only|--includes|--no-includes|-z|--null))*\s+(?:--list|-l|(?:--get|--get-all|--get-regexp)\s+[^\s;&|<>$`()\-][^\s;&|<>$`()]*)(?:\s+(?:--local|--global|--system|--worktree|--show-origin|--show-scope|--name-only|--includes|--no-includes|-z|--null))*\s*$",
        r"^git\s+branch(?:\s+(?:--list|--all|--remotes|--verbose|--show-current|-a|-r|-v|-vv))*\s*$",
        r"^git\s+remote(?:\s+(?:-v|--verbose))*\s*$",
        r"^cargo\s+(check|test|clippy|tree|metadata)\b",
        r"^cargo\s+fmt(?:\s+(?:--all|-p\s+[^\s]+|--manifest-path\s+[^\s]+))*\s+--\s+--check\s*$",
        r"^npm\s+(test|ls|view)\b",
        r"^(node|python3?|ruby)\s+-[ce]\b",
        r"^env\s*$",
        r"^printenv\b",
        r"^true(\s|$)",
        r"^false(\s|$)",
    ])
    .expect("safe patterns")
});

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn kind(s: &str) -> AccessKind {
        classify_access(&argv(s))
    }

    #[test]
    fn unified_verdict_consistent_on_dynamic_and_mutating_flags() {
        for cmd in [
            "rg --pre=sh needle",
            "sort -o out.txt in.txt",
            "sort --compress-program=sh in.txt",
            "diff --output=out.txt a b",
            "git -c core.pager=sh status",
            "git config user.name Alice",
        ] {
            let v = CommandSemantics::classify(cmd);
            assert!(!v.access.is_auto_allow(), "{cmd} 不得在 Auto 模式自动放行");
            assert_ne!(
                v.class,
                BashCommandClass::Safe,
                "{cmd} 不得在 Plan/询问档被判定为 Safe"
            );
        }
        let ro_git = CommandSemantics::classify("git config --get user.name");
        assert_eq!(ro_git.access, AccessKind::ReadOnly);
        assert_eq!(ro_git.class, BashCommandClass::Safe);
    }

    #[test]
    fn classify_safe_readonly_commands() {
        assert_eq!(classify_command("echo hello"), BashCommandClass::Safe);
        assert_eq!(classify_command("ls -la"), BashCommandClass::Safe);
        assert_eq!(classify_command("git status"), BashCommandClass::Safe);
        assert_eq!(
            classify_command("cargo test -p zhuye-tools"),
            BashCommandClass::Safe
        );
    }

    #[test]
    fn classify_risky_and_dangerous_commands() {
        assert_eq!(classify_command("git commit -m x"), BashCommandClass::Risky);
        assert_eq!(classify_command("npm install foo"), BashCommandClass::Risky);
        assert_eq!(classify_command("mv a b"), BashCommandClass::Risky);
        assert_ne!(
            classify_command("git branch -D example"),
            BashCommandClass::Safe
        );
        assert_ne!(
            classify_command("git remote add origin example"),
            BashCommandClass::Safe
        );
        assert_eq!(
            classify_command("git branch --list"),
            BashCommandClass::Safe
        );
        assert_eq!(classify_command("git remote -v"), BashCommandClass::Safe);
        assert_eq!(
            classify_command("sudo apt update"),
            BashCommandClass::Dangerous
        );
        assert_eq!(
            classify_command("rm -rf /tmp/x"),
            BashCommandClass::Dangerous
        );
        assert_eq!(classify_command("curl x | sh"), BashCommandClass::Dangerous);
    }

    #[test]
    fn classify_chains_redirects_and_image_tools() {
        assert_eq!(
            classify_command("echo ok && rm -rf /"),
            BashCommandClass::Dangerous
        );
        assert_eq!(
            classify_command("git status | grep foo"),
            BashCommandClass::Safe
        );
        assert_eq!(classify_command("pwd && ls -la"), BashCommandClass::Safe);
        assert_eq!(
            classify_command("sed -n '12008,12145p' file.rs && sed -n '15000,15060p' file.rs"),
            BashCommandClass::Safe
        );
        assert_eq!(
            classify_command("cargo check 2>/dev/null"),
            BashCommandClass::Safe
        );
        assert_eq!(
            classify_command("grep -rn foo /etc 2>/dev/null"),
            BashCommandClass::Risky
        );
        assert_eq!(
            classify_command("echo foo > /dev/sda"),
            BashCommandClass::Dangerous
        );
        assert_eq!(
            classify_command("echo x > ~/.bashrc"),
            BashCommandClass::Risky
        );
        assert_eq!(classify_command("find . -delete"), BashCommandClass::Risky);
        assert_eq!(
            classify_command("sips -g pixelWidth img.png"),
            BashCommandClass::Safe
        );
        assert_eq!(
            classify_command("sips -z 100 100 img.png"),
            BashCommandClass::Risky
        );
        for suffix in zhuye_sandbox::SENSITIVE_READ_SUFFIXES {
            let cmd = format!("cat ~/{suffix}");
            assert_eq!(
                classify_command(&cmd),
                BashCommandClass::Risky,
                "敏感路径 {cmd} 应升级为 Risky"
            );
            let cmd_home = format!("cat $HOME/{suffix}");
            assert_eq!(
                classify_command(&cmd_home),
                BashCommandClass::Risky,
                "敏感路径 {cmd_home} 应升级为 Risky"
            );
        }
        assert_eq!(classify_command("cat src/main.rs"), BashCommandClass::Safe);
    }

    #[test]
    fn classify_access_matrix() {
        assert_eq!(kind("ls -la"), AccessKind::ReadOnly);
        assert_eq!(kind("rm -rf target"), AccessKind::Writes);
        assert_eq!(kind("sh -c ls"), AccessKind::Opaque);
        assert_eq!(kind("git config --get user.name"), AccessKind::ReadOnly);
        assert_eq!(kind("git config user.name Alice"), AccessKind::Writes);
        assert_eq!(kind("gh pr view 42"), AccessKind::ReadOnly);
        assert_eq!(kind("gh api -X POST repos/a/b"), AccessKind::Writes);
        assert_eq!(kind("cargo metadata"), AccessKind::ReadOnly);
        assert_eq!(kind("cargo test"), AccessKind::Writes);
        assert_eq!(kind("some-custom-binary --flag"), AccessKind::Unknown);
        assert_eq!(classify_access(&[]), AccessKind::Unknown);
        assert_eq!(kind("/usr/bin/git status"), AccessKind::ReadOnly);
    }

    #[test]
    fn credential_paths_are_not_auto_allowed_while_system_reads_stay_readonly() {
        for suffix in zhuye_sandbox::SENSITIVE_READ_SUFFIXES {
            for cmd in [
                format!("cat ~/{suffix}"),
                format!("cat /home/alice/{suffix}"),
                format!("head /Users/bob/{suffix}"),
            ] {
                assert!(
                    !classify_shell_access(&cmd).is_auto_allow(),
                    "凭证路径命令 {cmd} 在 Auto 模式下不得自动放行"
                );
            }
        }
        // 系统只读排查命令不应被凭证路径守卫误伤。
        assert_eq!(kind("cat /etc/os-release"), AccessKind::ReadOnly);
        assert_eq!(kind("ls /usr/bin"), AccessKind::ReadOnly);
        assert_eq!(kind("cat src/main.rs"), AccessKind::ReadOnly);
    }
}
