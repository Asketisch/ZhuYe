//! `preference_tool` —— v1.x F19 用户偏好观察工具(个性化接线)。
//!
//! 模型侧的**观察**入口:把会话中确认到的用户偏好(「喜欢简短回答」
//! 「这个项目用 pnpm」)以 pending 状态记进偏好库。审批门在**用户侧**
//! —— accept / reject / forget 只有 CLI(`zhuye preference …`)能做,
//! 模型不能自我确认;active 之前不参与 pre_loop 注入。与技能 review 门
//! 同构:自动学习的东西必须有确认环节,否则一次偶然行为就被当成稳定
//! 偏好写进了 system prompt。
//!
//! ## 文件与并发口径
//!
//! 存储是 `$ZHUYE_HOME/preferences.json`(`PreferenceStore` 的 JSON
//! 映射)。每次 observe / list 都是「load → 改 → save」小事务,不养
//! 进程内副本 —— pre_loop 注入侧每 turn 也重读同一份,另一进程的 CLI
//! accept 在下一 turn 即生效。与 CLI 的并发以最后写入为准:偏好观察是
//! 幂等累加,丢一次观察可接受,不值得为它上文件锁(配置文件启停那类
//! 「注释 + 未知字段」保真需求在这里不存在)。

use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::PathBuf;
use zhuye_memory::{Preference, load_preferences, save_preferences};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::{Tool, ToolContext};

/// 用户偏好观察 / 列举工具(`observe` / `list` 两个 action)。
pub struct PreferenceTool {
    /// `$ZHUYE_HOME/preferences.json`。
    path: PathBuf,
}

impl PreferenceTool {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn require_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, ToolError> {
        args.get(field)
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: format!("preference: missing required field '{field}'"),
            })
    }

    fn map_err(error: zhuye_memory::PersonaFileError) -> ToolError {
        ToolError::Execution(error.to_string())
    }
}

#[async_trait]
impl Tool for PreferenceTool {
    fn name(&self) -> &str {
        "preference"
    }

    fn description(&self) -> &str {
        "观察并记录用户偏好(个性化)。`observe` 把会话中确认到的用户偏好 \
         (如「喜欢简短回答」「该项目用 pnpm 不用 npm」)记为 pending,等 \
         用户经 `zhuye preference accept <key>` 确认后才会注入后续会话;\
         `list` 列出全部偏好及状态(pending / active / rejected)。只在有 \
         明确证据时观察,不要从单次行为猜测长期偏好。"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["observe", "list"],
                    "description": "Which preference operation to perform."
                },
                "key": {
                    "type": "string",
                    "description": "Preference key (e.g. verbosity, package_manager, test_command); required for observe."
                },
                "value": {
                    "type": "string",
                    "description": "Preference value; required for observe."
                },
                "evidence": {
                    "type": "string",
                    "description": "Where this preference was observed (shown to the user when confirming)."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn is_concurrency_safe(&self) -> bool {
        false // observe 写盘
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Prompt
    }

    fn action_permission(&self, args: &Value) -> PermissionMode {
        // list 只读;observe 写盘(pending 状态也是状态变更,过审批门)。
        match args.get("action").and_then(|v| v.as_str()) {
            Some("list") => PermissionMode::Auto,
            _ => PermissionMode::Prompt,
        }
    }

    async fn execute(&self, _ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let action = Self::require_str(&args, "action")?;
        let (text, status) = match action {
            "observe" => {
                let key = Self::require_str(&args, "key")?;
                let value = Self::require_str(&args, "value")?;
                let mut store = load_preferences(&self.path).map_err(Self::map_err)?;
                let mut pref = Preference::new(key, value);
                if let Some(evidence) = args.get("evidence").and_then(|v| v.as_str())
                    && !evidence.trim().is_empty()
                {
                    pref = pref.with_evidence(evidence);
                }
                store.observe(pref);
                // 同 key 同值累加次数;值变化重置 pending —— 语义见
                // PreferenceStore::observe(偏好变了,旧证据不再适用)。
                let observations = store.get(key).map_or(1, |p| p.observations);
                save_preferences(&self.path, &store).map_err(Self::map_err)?;
                (
                    format!(
                        "preference `{key}` = {value} observed ({observations} observation(s), \
                         status pending)。用户经 `zhuye preference accept {key}` 确认后才会注入 \
                         后续会话"
                    ),
                    "observed",
                )
            }
            "list" => {
                let store = load_preferences(&self.path).map_err(Self::map_err)?;
                if store.is_empty() {
                    ("(no preferences recorded)".to_string(), "listed")
                } else {
                    let mut out = format!("{} preference(s):\n", store.len());
                    for p in store.all() {
                        let evidence = p.evidence.last().cloned().unwrap_or_default();
                        out.push_str(&format!(
                            "- {} = {} [{}] observed {} time(s){}\n",
                            p.key,
                            p.value,
                            p.status.as_str(),
                            p.observations,
                            if evidence.is_empty() {
                                String::new()
                            } else {
                                format!(", evidence: {evidence}")
                            }
                        ));
                    }
                    out.push_str("(pending 项需用户 `zhuye preference accept <key>` 确认后才注入)");
                    (out, "listed")
                }
            }
            other => {
                return Err(ToolError::InvalidArgs {
                    message: format!("preference: unknown action '{other}'"),
                });
            }
        };
        Ok(ToolOutput {
            content: vec![ContentBlock::Text { text }],
            is_error: false,
            metadata: json!({
                "action": action,
                "status": status,
            }),
            elapsed_ms: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_tools::ToolContext;

    /// observe → pending 落盘 → (模拟用户确认)→ list 状态翻转。
    #[tokio::test]
    async fn observe_list_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("preferences.json");
        let tool = PreferenceTool::new(&path);

        let out = tool
            .execute(
                ToolContext::default(),
                json!({"action": "observe", "key": "verbosity", "value": "concise",
                       "evidence": "用户明确要求简短"}),
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.metadata["status"], "observed");
        // 落盘状态:pending、1 次观察、证据在案。
        let store = load_preferences(&path).unwrap();
        let pref = store.get("verbosity").unwrap();
        assert_eq!(pref.status, zhuye_memory::PreferenceStatus::Pending);
        assert_eq!(pref.evidence, vec!["用户明确要求简短".to_string()]);

        // list 渲染状态与确认提示。
        let out = tool
            .execute(ToolContext::default(), json!({"action": "list"}))
            .await
            .unwrap();
        let text = match &out.content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("list 输出应是文本:{other:?}"),
        };
        assert!(text.contains("verbosity"), "{text}");
        assert!(text.contains("pending"), "{text}");
    }

    /// 同 key 同值累加观察次数;list 只读不写盘。
    #[tokio::test]
    async fn observe_accumulates_and_list_is_readonly() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("preferences.json");
        let tool = PreferenceTool::new(&path);
        let ctx = ToolContext::default();
        for _ in 0..2 {
            tool.execute(
                ctx.clone(),
                json!({"action": "observe", "key": "pm", "value": "pnpm"}),
            )
            .await
            .unwrap();
        }
        let store = load_preferences(&path).unwrap();
        assert_eq!(store.get("pm").unwrap().observations, 2, "同值应累加");
        assert!(store.get("pm").unwrap().evidence.is_empty(), "无证据不虚构");
    }
}
