//! 插件 slash 命令注册表与用户输入展开。
//!
//! Commands capability 与其它四类不同:它不注册工具、不改变模型可见面,
//! 而是**用户输入层的 prompt 模板** —— `/demo:hello world` 这类输入在
//! 提交前被展开为 `commands/hello.md` 的正文(`$ARGUMENTS` / `$1`..`$9`
//! 替换参数)。注册表由 `loader::register` / `unregister` 维护,展开由
//! exec / serve / 门面调用方在 submit 前触发。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use parking_lot::RwLock;

use crate::capabilities::commands::{LoadedCommand, extract_description};

/// 全量参数占位符 —— 展开时替换为命令名后的全部参数文本。
const ARGUMENTS_PLACEHOLDER: &str = "$ARGUMENTS";

/// 用户级命令在注册表里的键(非 plugin_id;`add_plugin` / `remove_plugin`
/// 不触碰它)。
const USER_COMMANDS_KEY: &str = "__user__";

/// 插件 slash 命令注册表 —— 以 `plugin_id` 为键整体挂/卸,按命令全名查询。
///
/// 线程安全:`Arc<CommandRegistry>` 可跨 exec / serve / reload task 共享。
#[derive(Default)]
pub struct CommandRegistry {
    entries: RwLock<HashMap<String, Vec<LoadedCommand>>>,
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 挂载一个插件的全部命令(同 id 整体替换,幂等)。
    pub fn add_plugin(&self, plugin_id: &str, commands: Vec<LoadedCommand>) {
        self.entries.write().insert(plugin_id.to_string(), commands);
    }

    /// 反挂载一个插件,返回被移除的命令数。
    pub fn remove_plugin(&self, plugin_id: &str) -> usize {
        self.entries
            .write()
            .remove(plugin_id)
            .map_or(0, |cmds| cmds.len())
    }

    /// 按命令全名精确查找(`plugin:name` 或 `plugin:ns:name`)。
    pub fn lookup(&self, name: &str) -> Option<LoadedCommand> {
        self.entries
            .read()
            .values()
            .flatten()
            .find(|c| c.name == name)
            .cloned()
    }

    /// 用户级 slash 命令单目录发现(B4):等价于 `register_user_dirs(&[dir])`。
    /// 键 [`USER_COMMANDS_KEY`] 整体替换(重复调用幂等);返回挂载数。
    /// 目录不存在 → 0(用户没有自定义命令是常态,不算错)。
    pub fn register_user_dir(&self, dir: &Path) -> usize {
        self.register_user_dirs(&[dir])
    }

    /// 按优先级顺序扫描并合并多个用户级 slash 命令目录(如 `[<ws>/.zhuye/commands, ~/.zhuye/commands]`)。
    ///
    /// 修复原因/依据:此前 `PluginRuntime::register_user_commands` 对每个目录逐次调用
    /// `register_user_dir`,而后者对固定键 `USER_COMMANDS_KEY` 直接 `.insert(...)` 整体覆盖,
    /// 导致后扫描的 `~/.zhuye/commands`(即便目录不存在或为空)把工作区 `.zhuye/commands`
    /// 已扫出的命令全部抹掉。现改为一次遍历全部目录、按传入顺序保留首个同名命令(工作区优先于
    /// 用户目录,对齐 `default_skill_dirs`),再单次原子替换 `USER_COMMANDS_KEY`,兼顾多目录共存与重载幂等。
    pub fn register_user_dirs<P: AsRef<Path>>(&self, dirs: &[P]) -> usize {
        let mut merged = Vec::new();
        let mut seen_names = HashSet::new();
        for dir in dirs {
            let mut dir_cmds = Vec::new();
            scan_user_dir(dir.as_ref(), &mut dir_cmds);
            // 单目录内按 (命令名, 路径) 排序,消除文件系统 read_dir 顺序不确定性。
            dir_cmds.sort_by(|a, b| {
                a.name
                    .cmp(&b.name)
                    .then_with(|| a.file_path.cmp(&b.file_path))
            });
            for cmd in dir_cmds {
                if seen_names.insert(cmd.name.clone()) {
                    merged.push(cmd);
                }
            }
        }
        let n = merged.len();
        self.entries
            .write()
            .insert(USER_COMMANDS_KEY.to_string(), merged);
        n
    }

    /// 当前已挂载的全部命令快照(跨插件,按命令名排序便于展示)。
    pub fn list(&self) -> Vec<LoadedCommand> {
        let mut all: Vec<LoadedCommand> = self.entries.read().values().flatten().cloned().collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all
    }
}

/// 递归扫描用户命令目录:`*.md` → 命令(stem 裸名 + frontmatter 描述)。
fn scan_user_dir(current: &Path, out: &mut Vec<LoadedCommand>) {
    let entries = match std::fs::read_dir(current) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_user_dir(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("md") {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let description = extract_description(&path).ok().flatten();
            out.push(LoadedCommand {
                name: stem.to_string(),
                file_path: path,
                description,
                inline_body: None,
            });
        }
    }
}

/// 命中命令但展开失败的原因。
#[derive(Debug, thiserror::Error)]
pub enum ExpandError {
    #[error("读取命令文件失败: {0}")]
    ReadFile(#[from] std::io::Error),
}

/// 展开成功的结果:命令全名 + 展开后的 prompt 正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedCommand {
    /// 命中的命令全名(`plugin:name` 或 `plugin:ns:name`),供
    /// `Submission::source_command` 做来源标注。
    pub name: String,
    /// 展开后的 prompt 正文(替换进 `Op::UserInput` 的 Text)。
    pub body: String,
}

/// 把形如 `/plugin:ns:name args...` 的用户输入展开为命令 markdown 正文。
///
/// 返回值语义:
/// - `None` —— 输入不是命令调用(不以 `/` 开头,或首 token 未命中任何
///   已挂载命令),调用方应原文透传;
/// - `Some(Ok(expanded))` —— 展开成功,用 `expanded.body` 替换原输入提交;
/// - `Some(Err(e))` —— 命中命令但文件读取失败,调用方应向用户报错。
pub fn expand_user_input(
    input: &str,
    registry: &CommandRegistry,
) -> Option<Result<ExpandedCommand, ExpandError>> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim()),
        None => (rest, ""),
    };
    let command = registry.lookup(name)?;
    Some(expand_command(&command, args).map(|body| ExpandedCommand {
        name: command.name,
        body,
    }))
}

/// 展开单个命令:优先使用 `inline_body`，否则读 md → 剥 frontmatter → 替换参数占位符。
pub fn expand_command(command: &LoadedCommand, args: &str) -> Result<String, ExpandError> {
    if let Some(inline) = command.inline_body.as_deref() {
        let body = strip_frontmatter(inline);
        return Ok(substitute_args(body, args));
    }
    let raw = std::fs::read_to_string(&command.file_path)?;
    let body = strip_frontmatter(&raw);
    Ok(substitute_args(body, args))
}

/// 剥离 YAML frontmatter(`---` 包裹的头部块);无 frontmatter 时原样返回。
fn strip_frontmatter(text: &str) -> &str {
    let trimmed = text.trim_start();
    if !trimmed.starts_with("---") {
        return text;
    }
    let rest = &trimmed[3..];
    let Some(end) = rest.find("\n---") else {
        return text;
    };
    // 跳过收尾 `---` 所在行,正文从下一行开始。
    let after_marker = &rest[end + 1..];
    after_marker.split_once('\n').map_or("", |(_, body)| body)
}

/// 单遍扫描替换 `$ARGUMENTS`(全量参数)与 `$1`..`$9`(位置参数)。
///
/// 单遍而非先 replace 后 replace,是为了避免参数文本里恰好含 `$1`
/// 被二次替换。`$1` 仅在后随字符不是数字时命中(不吃掉 `$12` 字面量);
/// 缺失的位置参数替换为空串。
fn substitute_args(body: &str, args: &str) -> String {
    let positionals: Vec<&str> = args.split_whitespace().collect();

    // 正文没有任何占位符且参数非空:参数以空行追加在末尾(对齐主流
    // harness 的 slash command 惯例,写入 docs/plugins/overview.md)。
    let has_placeholder =
        body.contains("$ARGUMENTS") || (1..=9).any(|i| body.contains(&format!("${i}")));
    if !has_placeholder {
        if args.is_empty() {
            return body.to_string();
        }
        let mut out = body.to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(args);
        out.push('\n');
        return out;
    }

    let mut out = String::with_capacity(body.len());
    let mut chars = body.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        if ch != '$' {
            out.push(ch);
            continue;
        }
        let rest = &body[i..];
        if rest.starts_with(ARGUMENTS_PLACEHOLDER) {
            out.push_str(args);
            // `$` 已在循环中消费;这里再消费剩余的 "ARGUMENTS" 字符
            // (占位符为纯 ASCII,字符数 == 字节数)。
            for _ in 1..ARGUMENTS_PLACEHOLDER.len() {
                chars.next();
            }
            continue;
        }
        // 位置参数:$N 仅当 N 为 1..=9 且其后不是更多数字。
        let mut it = rest[1..].chars();
        if let Some(d) = it.next()
            && ('1'..='9').contains(&d)
            && !it.next().is_some_and(|n| n.is_ascii_digit())
        {
            let value = positionals
                .get(d as usize - '1' as usize)
                .copied()
                .unwrap_or("");
            out.push_str(value);
            chars.next(); // 消费数字字符
            continue;
        }
        out.push(ch);
    }
    out
}

// ── 单元测试 ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(name: &str, content: &str) -> (tempfile::TempDir, LoadedCommand) {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("cmd.md");
        std::fs::write(&path, content).unwrap();
        (
            tmp,
            LoadedCommand {
                name: name.to_string(),
                file_path: path,
                description: None,
                inline_body: None,
            },
        )
    }

    #[test]
    fn registry_add_lookup_remove_roundtrip() {
        let registry = CommandRegistry::new();
        let (_t1, c1) = cmd("demo:hello", "# hi");
        let (_t2, c2) = cmd("demo:utils:lint", "# lint");

        registry.add_plugin("demo", vec![c1.clone(), c2]);
        assert_eq!(registry.list().len(), 2);
        assert_eq!(registry.lookup("demo:hello").unwrap().name, "demo:hello");
        assert!(registry.lookup("demo:nope").is_none());
        // 同 id 重挂 = 整体替换(幂等)。
        registry.add_plugin("demo", vec![c1]);
        assert_eq!(registry.list().len(), 1);
        assert_eq!(registry.remove_plugin("demo"), 1);
        assert_eq!(registry.remove_plugin("demo"), 0);
        assert!(registry.lookup("demo:hello").is_none());
    }

    #[test]
    fn expand_replaces_arguments_and_positionals() {
        let (_t, c) = cmd(
            "demo:greet",
            "---\ndescription: greet\n---\nHello $1 and $2!\nAll: $ARGUMENTS\n",
        );
        let out = expand_command(&c, "alice bob").unwrap();
        assert_eq!(out, "Hello alice and bob!\nAll: alice bob\n");
    }

    #[test]
    fn expand_missing_positional_becomes_empty() {
        let (_t, c) = cmd("demo:greet", "Hi $1!$2!");
        assert_eq!(expand_command(&c, "alice").unwrap(), "Hi alice!!");
    }

    #[test]
    fn expand_args_literal_dollar_not_double_replaced() {
        // 参数文本里含 `$1` 字面量时不得被二次替换。
        let (_t, c) = cmd("demo:echo", "cost: $ARGUMENTS");
        assert_eq!(expand_command(&c, "$1").unwrap(), "cost: $1");
    }

    #[test]
    fn expand_twelve_literal_survives() {
        let (_t, c) = cmd("demo:lit", "value $12 and $1");
        assert_eq!(expand_command(&c, "x y").unwrap(), "value $12 and x");
    }

    #[test]
    fn expand_appends_args_when_no_placeholder() {
        let (_t, c) = cmd("demo:plain", "# do things\n");
        assert_eq!(
            expand_command(&c, "with care").unwrap(),
            "# do things\n\nwith care\n"
        );
        // 无占位符且无参数 = 原文。
        assert_eq!(expand_command(&c, "").unwrap(), "# do things\n");
    }

    #[test]
    fn expand_user_input_passthrough_for_non_commands() {
        let registry = CommandRegistry::new();
        let (_t, c) = cmd("demo:hello", "hi $ARGUMENTS");
        registry.add_plugin("demo", vec![c]);

        // 非命令输入 / 未命中命令 → None(原文透传)。
        assert!(expand_user_input("plain question", &registry).is_none());
        assert!(expand_user_input("/unknown args", &registry).is_none());
        assert!(expand_user_input("/", &registry).is_none());

        // 命中 → 展开。
        let expanded = expand_user_input("/demo:hello world", &registry)
            .unwrap()
            .unwrap();
        assert_eq!(expanded.name, "demo:hello");
        assert_eq!(expanded.body, "hi world");
        // 无参数命令名也要能命中。
        let expanded = expand_user_input("/demo:hello", &registry)
            .unwrap()
            .unwrap();
        assert_eq!(expanded.body, "hi ");
    }

    #[test]
    fn strip_frontmatter_variants() {
        assert_eq!(
            strip_frontmatter("---\ndescription: x\n---\nbody\n"),
            "body\n"
        );
        assert_eq!(strip_frontmatter("# no fm\n"), "# no fm\n");
        assert_eq!(strip_frontmatter("---\nno closing\n"), "---\nno closing\n");
    }

    /// B4:用户级命令目录发现 —— 裸名命中(`/review` 直达)、嵌套目录
    /// 递归、非 md 跳过、目录不存在返 0、重复调用幂等(整体替换)。
    #[test]
    fn register_user_dir_scans_and_replaces_idempotently() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("review.md"), "# review body\n").unwrap();
        std::fs::create_dir(dir.path().join("ns")).unwrap();
        std::fs::write(dir.path().join("ns").join("lint.md"), "body\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "非 md 不收\n").unwrap();

        let r = CommandRegistry::default();
        let n = r.register_user_dir(dir.path());
        assert_eq!(n, 2, "review + ns/lint(裸名):got {n}");

        // 裸名直达:lookup("review") 命中(无需 user: 前缀)。
        assert!(r.lookup("review").is_some(), "裸名应命中");
        assert!(r.lookup("lint").is_some(), "嵌套目录按 stem 裸名");
        assert!(r.lookup("notes").is_none(), "非 md 不注册");

        // 幂等:重复调用整体替换,不翻倍。
        let n2 = r.register_user_dir(dir.path());
        assert_eq!(n2, 2);
        assert_eq!(r.list().len(), 2);

        // 与 plugin 命令同表共存:plugin 名带前缀,互不影响。
        r.add_plugin(
            "demo",
            vec![LoadedCommand {
                name: "demo:hello".into(),
                file_path: dir.path().join("hello.md"),
                description: None,
                inline_body: None,
            }],
        );
        assert!(r.lookup("demo:hello").is_some());
        assert!(r.lookup("review").is_some(), "plugin 挂载不清用户命令");

        // 目录不存在 → 0(常态,不算错)。
        let r2 = CommandRegistry::default();
        assert_eq!(r2.register_user_dir(&dir.path().join("missing")), 0);
    }

    /// 回归:多目录合并(`[<ws>/.zhuye/commands, ~/.zhuye/commands]`)——
    /// 后置空/缺失目录不得抹掉前置工作区命令,且同名命令以前置工作区目录为准。
    #[test]
    fn register_user_dirs_merges_multiple_dirs_and_respects_priority() {
        let ws_dir = tempfile::tempdir().expect("ws tempdir");
        let home_dir = tempfile::tempdir().expect("home tempdir");
        std::fs::write(ws_dir.path().join("ws_only.md"), "WS_ONLY_BODY\n").unwrap();
        std::fs::write(ws_dir.path().join("shared.md"), "WS_SHARED_WINS\n").unwrap();

        let r = CommandRegistry::default();
        // 场景 A:后置用户目录尚不存在时,工作区命令不得被空覆盖抹掉。
        let missing_home = home_dir.path().join("not_created_yet");
        let n1 = r.register_user_dirs(&[ws_dir.path().to_path_buf(), missing_home]);
        assert_eq!(n1, 2);
        assert!(r.lookup("ws_only").is_some());
        assert!(r.lookup("shared").is_some());

        // 场景 B:两目录均有命令且含同名 `shared` —— 工作区优先,非重名共存。
        std::fs::write(home_dir.path().join("home_only.md"), "HOME_ONLY_BODY\n").unwrap();
        std::fs::write(home_dir.path().join("shared.md"), "HOME_SHARED_LOSES\n").unwrap();
        let n2 = r.register_user_dirs(&[ws_dir.path(), home_dir.path()]);
        assert_eq!(n2, 3, "ws_only + shared + home_only 去重后共 3 条");
        assert!(r.lookup("ws_only").is_some());
        assert!(r.lookup("home_only").is_some());
        let expanded = expand_user_input("/shared", &r)
            .expect("命中 /shared")
            .expect("读取成功");
        assert_eq!(expanded.body, "WS_SHARED_WINS\n");

        // 幂等:重复注册数量不变。
        assert_eq!(r.register_user_dirs(&[ws_dir.path(), home_dir.path()]), 3);
    }
}
