//! `arena` 进程内 `RuntimePlugin` —— 多模型并行盲测对比与胜率榜。
//!
//! 1. `arena_compare`：并发向 2..=4 个候选模型发起同一问询，对模型名称匿名化为
//!    `Model A` / `Model B` / ... 后返回盲测输出；
//! 2. `arena_vote`：记录盲测投票优胜者、揭晓各代号对应的真实模型 spec 并统计累计胜率榜。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::RwLock;
use zhuye_llm::{
    ChatMessage, ChatRequest, ContentBlock as LlmContentBlock, SystemBlock, SystemBlocks,
    UserContent,
};
use zhuye_plugin::{
    PluginContributions, PluginMountContext, PluginToolTrust, PluginUiHintEntry, PluginUiHints,
    PluginUiSlot, RuntimePlugin,
};
use zhuye_protocol::{ContentBlock, PermissionMode, ToolError, ToolOutput};
use zhuye_tools::{Tool, ToolContext};

#[derive(Debug, Clone)]
struct CandidateResult {
    alias: String,
    model_spec: String,
    response: String,
    elapsed_ms: u64,
    is_error: bool,
}

#[derive(Debug, Clone)]
struct ArenaRound {
    round_id: String,
    prompt: String,
    candidates: Vec<CandidateResult>,
    voted_alias: Option<String>,
}

#[derive(Default)]
struct ArenaState {
    next_seq: u64,
    rounds: HashMap<String, ArenaRound>,
    wins: HashMap<String, u64>,
    last_round_id: Option<String>,
}

struct ArenaCompareTool {
    state: Arc<RwLock<ArenaState>>,
    model_registry: zhuye_llm::SharedModelRegistry,
    default_models: Vec<String>,
}

#[async_trait]
impl Tool for ArenaCompareTool {
    fn name(&self) -> &str {
        "arena_compare"
    }

    fn description(&self) -> &str {
        "并发运行多模型对比问答，以匿名代号（Model A/B/...）返回结果用于盲测评估。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string" },
                "models": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 2,
                    "maxItems": 4
                },
                "system": { "type": "string" }
            },
            "required": ["prompt"],
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let prompt = args
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::InvalidArgs {
                message: "prompt 不能为空".into(),
            })?;
        let models: Vec<String> = args
            .get("models")
            .and_then(serde_json::Value::as_array)
            .map_or_else(
                || self.default_models.clone(),
                |arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                },
            );
        if models.len() < 2 {
            return Err(ToolError::InvalidArgs {
                message: "arena_compare 至少需要 2 个模型 spec".into(),
            });
        }
        let system_text = args
            .get("system")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("You are participating in a blind response quality evaluation.");
        let cancel = ctx.cancel.clone();

        let mut join_set = tokio::task::JoinSet::new();
        for (i, spec) in models.into_iter().take(4).enumerate() {
            let reg = Arc::clone(&self.model_registry);
            let prompt_s = prompt.to_string();
            let sys_s = system_text.to_string();
            let c = cancel.clone();
            let alias = format!("Model {}", char::from(b'A' + (i as u8)));
            join_set.spawn(async move {
                let start = Instant::now();
                let Some(next) = reg.next_for(&spec, &[]) else {
                    return (
                        i,
                        CandidateResult {
                            alias,
                            model_spec: spec.clone(),
                            response: format!("未找到可用模型凭据 `{spec}`"),
                            elapsed_ms: 0,
                            is_error: true,
                        },
                    );
                };
                let model_name = spec
                    .split_once('/')
                    .map_or(spec.as_str(), |(_, m)| m)
                    .to_string();
                let req = ChatRequest {
                    response_format: None,
                    model: model_name,
                    messages: vec![ChatMessage::User(UserContent {
                        blocks: vec![LlmContentBlock::text(prompt_s)],
                    })],
                    tools: Vec::new(),
                    system: SystemBlocks(vec![SystemBlock {
                        text: sys_s,
                        cache_control: None,
                        ephemeral: false,
                    }]),
                    temperature: Some(0.3),
                    max_tokens: Some(1536),
                    top_p: None,
                    thinking: None,
                    cache_control: Vec::new(),
                    metadata: HashMap::new(),
                    stop: Vec::new(),
                };
                let timed =
                    tokio::time::timeout(Duration::from_secs(60), next.client.complete(req, c))
                        .await;
                let elapsed_ms = start.elapsed().as_millis() as u64;
                let res = match timed {
                    Ok(Ok(out)) => CandidateResult {
                        alias,
                        model_spec: spec,
                        response: out.text,
                        elapsed_ms,
                        is_error: false,
                    },
                    Ok(Err(e)) => CandidateResult {
                        alias,
                        model_spec: spec,
                        response: e.to_string(),
                        elapsed_ms,
                        is_error: true,
                    },
                    Err(_) => CandidateResult {
                        alias,
                        model_spec: spec,
                        response: "模型响应超时".into(),
                        elapsed_ms,
                        is_error: true,
                    },
                };
                (i, res)
            });
        }

        let mut indexed = Vec::new();
        while let Some(joined) = join_set.join_next().await {
            if let Ok(item) = joined {
                indexed.push(item);
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        let results: Vec<CandidateResult> = indexed.into_iter().map(|(_, r)| r).collect();
        let blind_view: Vec<serde_json::Value> = results
            .iter()
            .map(|r| {
                serde_json::json!({
                    "alias": r.alias,
                    "response": r.response,
                    "elapsed_ms": r.elapsed_ms,
                    "is_error": r.is_error,
                })
            })
            .collect();

        let round_id = {
            let mut guard = self.state.write();
            guard.next_seq += 1;
            let rid = format!("arena-{}", guard.next_seq);
            guard.last_round_id = Some(rid.clone());
            guard.rounds.insert(
                rid.clone(),
                ArenaRound {
                    round_id: rid.clone(),
                    prompt: prompt.to_string(),
                    candidates: results,
                    voted_alias: None,
                },
            );
            rid
        };

        let meta = serde_json::json!({
            "round_id": round_id,
            "blind": true,
            "candidates": blind_view,
        });
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string()),
            )],
            is_error: false,
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

struct ArenaVoteTool {
    state: Arc<RwLock<ArenaState>>,
}

#[async_trait]
impl Tool for ArenaVoteTool {
    fn name(&self) -> &str {
        "arena_vote"
    }

    fn description(&self) -> &str {
        "对最近或指定轮次的匿名模型输出投票并揭晓真实模型 spec 及胜率榜。"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "round_id": { "type": "string" },
                "winner": { "type": "string", "description": "胜出盲测代号，如 'A' 或 'Model A'。" },
                "reveal": { "type": "boolean" }
            },
            "additionalProperties": false
        })
    }

    fn required_permission(&self) -> PermissionMode {
        PermissionMode::Auto
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        _ctx: ToolContext,
        args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let mut guard = self.state.write();
        let rid = args
            .get("round_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| guard.last_round_id.clone())
            .ok_or_else(|| ToolError::Execution("暂无已执行的 arena 对比轮次".into()))?;

        let raw_winner = args
            .get("winner")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut winning_spec: Option<(String, String)> = None;
        if let Some(winner_input) = raw_winner {
            let round = guard
                .rounds
                .get_mut(&rid)
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: format!("未找到轮次 `{rid}`"),
                })?;
            if round.voted_alias.is_some() {
                return Err(ToolError::Execution(format!("轮次 `{rid}` 已完成投票")));
            }
            let normalized = if winner_input.len() == 1 {
                format!("Model {}", winner_input.to_ascii_uppercase())
            } else {
                winner_input.to_string()
            };
            let matched = round
                .candidates
                .iter()
                .find(|c| c.alias.eq_ignore_ascii_case(&normalized))
                .ok_or_else(|| ToolError::InvalidArgs {
                    message: format!("未找到盲测代号 `{winner_input}`"),
                })?;
            round.voted_alias = Some(matched.alias.clone());
            winning_spec = Some((matched.alias.clone(), matched.model_spec.clone()));
        }

        if let Some((_, ref spec)) = winning_spec {
            *guard.wins.entry(spec.clone()).or_insert(0) += 1;
        }

        let round = guard
            .rounds
            .get(&rid)
            .ok_or_else(|| ToolError::InvalidArgs {
                message: format!("未找到轮次 `{rid}`"),
            })?;
        let revealed: Vec<serde_json::Value> = round
            .candidates
            .iter()
            .map(|c| {
                serde_json::json!({
                    "alias": c.alias,
                    "model_spec": c.model_spec,
                    "elapsed_ms": c.elapsed_ms,
                    "is_error": c.is_error,
                })
            })
            .collect();
        let meta = serde_json::json!({
            "round_id": round.round_id,
            "prompt": round.prompt,
            "voted_alias": round.voted_alias,
            "revealed": revealed,
            "leaderboard": guard.wins,
        });
        Ok(ToolOutput {
            content: vec![ContentBlock::text(
                serde_json::to_string_pretty(&meta).unwrap_or_else(|_| meta.to_string()),
            )],
            is_error: false,
            metadata: meta,
            elapsed_ms: 0,
        })
    }
}

/// `arena` 进程内默认开启插件。
#[derive(Default)]
pub struct ArenaPlugin {
    state: Arc<RwLock<ArenaState>>,
}

impl ArenaPlugin {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl RuntimePlugin for ArenaPlugin {
    fn name(&self) -> &str {
        "arena"
    }

    fn default_enabled(&self) -> bool {
        true
    }

    fn ui_hints(&self) -> Option<PluginUiHints> {
        Some(PluginUiHints {
            entries: vec![
                PluginUiHintEntry {
                    id: "arena-compare".into(),
                    slot: PluginUiSlot::ExtensionCenter,
                    label: "多模型盲测竞技场".into(),
                    description: Some("并发调用多模型生成匿名输出并投票揭晓".into()),
                    command: None,
                },
                PluginUiHintEntry {
                    id: "arena-leaderboard".into(),
                    slot: PluginUiSlot::TelemetryTab,
                    label: "竞技场胜率榜".into(),
                    description: Some("汇总各模型盲测胜场记录".into()),
                    command: None,
                },
            ],
        })
    }

    async fn mount(&self, ctx: PluginMountContext) -> Result<PluginContributions, String> {
        let default_models = ctx
            .config
            .get("default_models")
            .and_then(serde_json::Value::as_array)
            .map_or_default(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect()
            });
        Ok(PluginContributions {
            tools: vec![
                (
                    PluginToolTrust::Builtin,
                    Arc::new(ArenaCompareTool {
                        state: Arc::clone(&self.state),
                        model_registry: ctx.model_registry,
                        default_models,
                    }),
                ),
                (
                    PluginToolTrust::Builtin,
                    Arc::new(ArenaVoteTool {
                        state: Arc::clone(&self.state),
                    }),
                ),
            ],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zhuye_llm::providers::{MockClient, MockReply};
    use zhuye_llm::{CredentialPool, ModelRegistry, PoolEntry};

    #[tokio::test]
    async fn arena_compare_is_blind_until_vote_reveals_and_tallies_wins() {
        let reg = Arc::new(ModelRegistry::new());
        for (prov, reply) in [("mocka", "reply from A"), ("mockb", "reply from B")] {
            reg.register_pool(
                prov,
                CredentialPool {
                    entries: vec![PoolEntry {
                        client: Arc::new(MockClient::with_script(vec![MockReply::Text {
                            text: reply.into(),
                        }])),
                        label: "default".into(),
                        weight: 1,
                    }],
                },
            );
        }
        let state = Arc::new(RwLock::new(ArenaState::default()));
        let cmp_tool = ArenaCompareTool {
            state: Arc::clone(&state),
            model_registry: reg,
            default_models: Vec::new(),
        };
        let vote_tool = ArenaVoteTool { state };

        let out = cmp_tool
            .execute(
                ToolContext::default(),
                serde_json::json!({
                    "prompt": "Compare outputs",
                    "models": ["mocka/alpha", "mockb/beta"]
                }),
            )
            .await
            .unwrap();
        let text = match &out.content[0] {
            ContentBlock::Text { text } => text.as_str(),
            _ => "",
        };
        assert!(!text.contains("mocka/alpha"), "盲测阶段绝不可泄漏模型 spec");
        assert!(text.contains("Model A") && text.contains("Model B"));

        let round_id = out.metadata["round_id"].as_str().unwrap().to_string();
        let voted = vote_tool
            .execute(
                ToolContext::default(),
                serde_json::json!({"round_id": round_id, "winner": "B"}),
            )
            .await
            .unwrap();
        assert_eq!(voted.metadata["voted_alias"], serde_json::json!("Model B"));
        assert_eq!(
            voted.metadata["leaderboard"]["mockb/beta"],
            serde_json::json!(1)
        );
    }
}
