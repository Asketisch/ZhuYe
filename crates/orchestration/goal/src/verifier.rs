//! Goal 校验器 —— LLM 自校验(参考同类 agent 的目标完成度校验 +
//! 严格基于证据的校验 prompt)。
//!
//! 发起一次独立 LLM 调用(query_source = `goal_verification`),prompt 强制
//! 结构化 JSON 输出 `{verdict, evidence/remaining/reason}`,解析为 [`GoalVerdict`]。
//!
//! prompt 核心(参考设计规范):
//! > 只当每条需求都有**当前**证据支持才标 met;证据不完整 / 间接 / 仅
//! > consistent → 标 unmet 继续工作;遇到外部阻塞标 blocked。
//!
//! 可选命令校验(复用 hooks verification 的 run_command 思路):
//! exit 0 作为 AND 条件 —— LLM 判 met 且命令通过才算真完成。

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use zhuye_llm::client::ModelClient;
use zhuye_llm::request::{ChatRequest, SystemBlock, SystemBlocks};
use zhuye_llm::{ChatMessage, ContentBlock, UserContent};

use crate::state::GoalVerdict;

/// verify_command 的超时(对齐 hooks VerificationHook 的 5 分钟)。
const VERIFY_CMD_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// 校验一个目标是否达成。发起 LLM 自校验(必须),可选跑 verify_command。
///
/// `work_context` 是本轮 agent 的工作摘要(assistant 的最后文本),供
/// verifier 参考「做了什么」。`client` 是校验用的 LLM client(可与主 agent
/// 不同,如指定更便宜的模型)。`telemetry` 非空时落 model-io 记录
/// (query_source = `goal_verification`)。
pub async fn verify(
    goal: &str,
    work_context: &str,
    client: &dyn ModelClient,
    cancel: &CancellationToken,
    telemetry: Option<&Arc<zhuye_telemetry::TelemetrySink>>,
) -> Result<GoalVerdict, VerifyError> {
    verify_with_model(goal, work_context, client, None, cancel, telemetry).await
}

/// 校验目标是否达成（可显式传入 API model id，避免兼容网关拒绝空 `model` 字段）。
pub async fn verify_with_model(
    goal: &str,
    work_context: &str,
    client: &dyn ModelClient,
    model: Option<&str>,
    cancel: &CancellationToken,
    telemetry: Option<&Arc<zhuye_telemetry::TelemetrySink>>,
) -> Result<GoalVerdict, VerifyError> {
    let resolved_model = model.map_or_default(str::trim).to_string();
    let prompt = build_verification_prompt(goal, work_context);
    let request = ChatRequest {
        model: resolved_model.clone(),
        messages: vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::Text { text: prompt }],
        })],
        system: SystemBlocks(vec![SystemBlock {
            text: verifier_system_prompt(),
            cache_control: None,
            ephemeral: false,
        }]),
        tools: vec![],
        // v1.4 B1/B2:声明 JsonObject 结构化输出 + 走非流式便捷接口。
        // provider 支持时由服务端约束 JSON(Anthropic 侧经内部强制工具
        // 透明实现);不支持/解析失败的容错仍由 `parse_verdict` 的
        // extract 逻辑兜底 —— 双保险,行为向后兼容。
        response_format: Some(zhuye_llm::ResponseFormat::JsonObject),
        ..Default::default()
    };
    // v1.2 P1:整体调用计时 + provider 名(供落库)。
    let call_started = std::time::Instant::now();
    let provider = client.name().to_string();
    // v1.4 B2:非流式收集委托给 `ModelClient::complete`(默认实现内部
    // 走 stream 拼接 delta 并捕获最后 Usage 快照)—— 校验器不再自带
    // 一份流收集循环。中途流错误在 complete 内部即为 Err。
    let out = client
        .complete(request.clone(), cancel.clone())
        .await
        .map_err(|e| VerifyError::Llm(e.to_string()))?;
    let text = out.text;
    // 记录实际传给 API 的 model_id（由 GoalController / submission_loop 解析后传入）。
    if let Some(sink) = telemetry
        && sink.enabled()
    {
        let model_ref = zhuye_telemetry::ModelRef {
            model_id: resolved_model,
            provider_id: Some(provider.clone()),
            role: Some("goal".into()),
            source: Some("goal_verification".into()),
        };
        let req_record = serde_json::json!({
            "messages": serde_json::to_value(&request.messages).unwrap_or(serde_json::Value::Null),
            "system": serde_json::to_value(&request.system).unwrap_or(serde_json::Value::Null),
        });
        let resp_record = serde_json::json!({
            "finish_reason": "stop",
            "text": text,
        });
        let usage = out.usage.unwrap_or_default();
        let (usage_input, usage_output) = (usage.input_tokens as u64, usage.output_tokens as u64);
        sink.record_model_call(
            None,
            None,
            model_ref,
            req_record,
            resp_record,
            zhuye_telemetry::UsageSnapshot {
                input_tokens: usage_input,
                output_tokens: usage_output,
                cached_tokens: usage.cached_tokens as u64,
                cache_write_tokens: usage.cache_write_tokens as u64,
                total_tokens: usage_input + usage_output,
                cost_usd: None,
            },
            call_started.elapsed().as_millis() as u64,
            1,
            zhuye_telemetry::SpanStatus::Completed,
            "goal_verification",
        );
    }
    parse_verdict(&text)
}

/// 跑 verify_command,返回 exit 是否 0(= passed)。失败/超时 → false。
pub async fn run_verify_command(cmd: &str) -> bool {
    let cancel = CancellationToken::new();
    run_verify_command_with_cancel(cmd, &cancel).await
}

/// 在 OS 沙箱约束下执行 verify_command，并发排空 stdout/stderr，响应取消令牌与默认超时。
pub async fn run_verify_command_with_cancel(cmd: &str, cancel: &CancellationToken) -> bool {
    run_verify_command_with_cancel_and_timeout(cmd, cancel, VERIFY_CMD_TIMEOUT).await
}

/// 在 OS 沙箱约束下执行 verify_command，并发排空 stdout/stderr，支持自定义超时时间。
pub async fn run_verify_command_with_cancel_and_timeout(
    cmd: &str,
    cancel: &CancellationToken,
    cmd_timeout: std::time::Duration,
) -> bool {
    if cmd.trim().is_empty() || cancel.is_cancelled() {
        return !cancel.is_cancelled();
    }
    let sandbox = zhuye_sandbox::OsSandbox::from_env();
    if let Err(reason) = sandbox.enforce_or_fail() {
        tracing::warn!(reason = %reason, "goal verify command rejected by sandbox policy");
        return false;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let mut command = match sandbox.status() {
        zhuye_sandbox::OsSandboxStatus::Seatbelt => match sandbox.seatbelt_argv(&cwd, cmd) {
            Ok((bin, args)) => {
                let mut c = Command::new(bin);
                c.args(args);
                c
            }
            Err(e) => {
                tracing::warn!(error = %e, "goal verify command seatbelt build failed");
                return false;
            }
        },
        _ => build_verify_shell_command(cmd),
    };
    #[cfg(target_os = "linux")]
    if sandbox.status() == zhuye_sandbox::OsSandboxStatus::Landlock {
        let mut pre = sandbox.landlock_pre_exec(cwd.clone());
        unsafe {
            command.pre_exec(move || pre());
        }
    }
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, cmd, "goal verify command spawn failed");
            return false;
        }
    };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let collect = async {
        let stdout_fut = async {
            if let Some(ref mut s) = stdout {
                let mut buf = Vec::new();
                let _ = s.read_to_end(&mut buf).await;
            }
        };
        let stderr_fut = async {
            if let Some(ref mut s) = stderr {
                let mut buf = Vec::new();
                let _ = s.read_to_end(&mut buf).await;
            }
        };
        let ((), ()) = tokio::join!(stdout_fut, stderr_fut);
        child.wait().await
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            tracing::info!("goal verify command cancelled");
            false
        }
        res = timeout(cmd_timeout, collect) => {
            match res {
                Ok(Ok(status)) => status.success(),
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "goal verify command wait failed");
                    false
                }
                Err(_) => {
                    let _ = child.kill().await;
                    tracing::warn!("goal verify command timed out");
                    false
                }
            }
        }
    }
}

/// 根据平台特征纯函数式构造校验命令 `(program, args)`（便于跨平台单测覆盖）。
fn build_verify_shell_args_for(
    is_windows: bool,
    has_sh: bool,
    comspec: Option<&str>,
    cmd: &str,
) -> (String, Vec<String>) {
    if !is_windows || has_sh {
        return ("sh".to_string(), vec!["-c".to_string(), cmd.to_string()]);
    }
    let shell = comspec
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cmd.exe");
    (
        shell.to_string(),
        vec![
            "/D".to_string(),
            "/S".to_string(),
            "/C".to_string(),
            cmd.to_string(),
        ],
    )
}

#[cfg(windows)]
fn has_sh_on_path() -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        dir.join("sh").is_file()
            || (!std::env::consts::EXE_SUFFIX.is_empty()
                && dir
                    .join(format!("sh{}", std::env::consts::EXE_SUFFIX))
                    .is_file())
    })
}

/// 构造跨平台校验命令：Unix 走 `sh -c`；Windows 优先复用 `PATH` 上的 `sh`，否则回退 `%ComSpec% /D /S /C`。
///
/// 修复原因/依据：此前非 Seatbelt 分支无条件硬编码 `Command::new("sh")`，
/// Windows 环境未安装 Git Bash 时即使配置了合法 `verify_command` 也会直接 `spawn failed`。
fn build_verify_shell_command(cmd: &str) -> Command {
    #[cfg(windows)]
    let (program, args) = {
        let comspec = std::env::var("ComSpec").ok();
        build_verify_shell_args_for(true, has_sh_on_path(), comspec.as_deref(), cmd)
    };
    #[cfg(not(windows))]
    let (program, args) = build_verify_shell_args_for(false, true, None, cmd);

    let mut c = Command::new(program);
    c.args(args);
    c
}

/// verifier 的 system prompt —— 强制 evidence-based, requirement-by-requirement。
/// 采用严格措辞。
///
/// v1.6:文案外置为提示词库 `goal.verifier` section(可经
/// `.zhuye/prompts/*.md` 按模型覆盖);本常量保留作缺失回落。
const VERIFIER_SYSTEM_PROMPT: &str = "\
You are a strict goal-completion verifier. You judge whether a coding goal \
has been FULLY achieved based on the work performed.\n\n\
CRITICAL RULES:\
1. Only mark the goal `met` when EVERY requirement has current, direct evidence \
of completion. Inspect the actual work output, not the agent's claims.\
2. If evidence is incomplete, weak, indirect, merely consistent with completion, \
or leaves ANY requirement missing/incomplete/unverified → mark `unmet`.\
3. Mark `blocked` ONLY for external blockers (missing permissions, unavailable \
dependencies, environment issues) — NOT for hard work you think is too difficult.\
4. Respond as STRICT JSON, no prose outside the JSON object.";

/// v1.6:按库解析 verifier prompt(空 spec → default 层;goal 模式的
/// 子代理若指定了模型,由调用方传入该 spec)。
fn verifier_system_prompt() -> String {
    zhuye_prompt::library()
        .resolve("")
        .get_or("goal.verifier", VERIFIER_SYSTEM_PROMPT)
        .to_string()
}

/// 构造 user prompt,要求结构化 JSON 输出。
fn build_verification_prompt(goal: &str, work_context: &str) -> String {
    format!(
        "\
<goal>{goal}</goal>\n\n\
<latest_work>\n{work_context}\n</latest_work>\n\n\
Judge whether the goal above is fully achieved based on the work performed. \
Respond as a single JSON object with this exact shape:\n\
- {{\"verdict\":\"met\",\"evidence\":[\"req1: <proof>\",\"req2: <proof>\"]}}\n\
- {{\"verdict\":\"unmet\",\"remaining\":[\"<what still needs doing>\"]}}\n\
- {{\"verdict\":\"blocked\",\"reason\":\"<external blocker>\"}}\n\n\
JSON only, no markdown fences, no explanation outside the object."
    )
}

/// 解析 LLM 返回的 JSON 为 GoalVerdict。容错:提取首个 {...} 块再解析。
fn parse_verdict(text: &str) -> Result<GoalVerdict, VerifyError> {
    let json_str = extract_json_object(text);
    let v: serde_json::Value = serde_json::from_str(&json_str)
        .map_err(|e| VerifyError::Parse(format!("invalid JSON: {e}; raw: {text}")))?;
    let verdict = v
        .get("verdict")
        .and_then(|x| x.as_str())
        .ok_or_else(|| VerifyError::Parse(format!("missing 'verdict' field; raw: {text}")))?;
    match verdict {
        "met" => {
            let evidence = v.get("evidence").and_then(|x| x.as_array()).map_or_else(
                || Default::default(),
                |arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                },
            );
            Ok(GoalVerdict::Met { evidence })
        }
        "unmet" => {
            let remaining = v.get("remaining").and_then(|x| x.as_array()).map_or_else(
                || Default::default(),
                |arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                },
            );
            Ok(GoalVerdict::Unmet { remaining })
        }
        "blocked" => {
            let reason = v
                .get("reason")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown blocker")
                .to_string();
            Ok(GoalVerdict::Blocked { reason })
        }
        other => Err(VerifyError::Parse(format!(
            "unknown verdict '{other}'; raw: {text}"
        ))),
    }
}

/// 从可能含 markdown fence / 前后噪声的文本里提取首个 {...} 块。
fn extract_json_object(text: &str) -> String {
    let trimmed = text.trim();
    // 去掉 ```json ... ``` fence。
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed)
        .trim()
        .trim_end_matches("```")
        .trim();
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}'))
        && start <= end
    {
        return stripped[start..=end].to_string();
    }
    stripped.to_string()
}

/// 校验错误。
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error("LLM stream init failed: {0}")]
    StreamInit(String),
    #[error("LLM error during verification: {0}")]
    Llm(String),
    #[error("verification cancelled")]
    Cancelled,
    #[error("verdict parse error: {0}")]
    Parse(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_met_verdict() {
        let v =
            parse_verdict(r#"{"verdict":"met","evidence":["tests pass","lint clean"]}"#).unwrap();
        match v {
            GoalVerdict::Met { evidence } => assert_eq!(evidence.len(), 2),
            _ => panic!("expected met"),
        }
    }

    #[test]
    fn parse_unmet_verdict() {
        let v = parse_verdict(r#"{"verdict":"unmet","remaining":["fix test_auth","add docs"]}"#)
            .unwrap();
        match v {
            GoalVerdict::Unmet { remaining } => assert_eq!(remaining.len(), 2),
            _ => panic!("expected unmet"),
        }
    }

    #[test]
    fn parse_blocked_verdict() {
        let v = parse_verdict(r#"{"verdict":"blocked","reason":"no DB access"}"#).unwrap();
        match v {
            GoalVerdict::Blocked { reason } => assert_eq!(reason, "no DB access"),
            _ => panic!("expected blocked"),
        }
    }

    #[test]
    fn parse_strips_markdown_fence() {
        let raw = "```json\n{\"verdict\":\"met\",\"evidence\":[]}\n```";
        let v = parse_verdict(raw).unwrap();
        assert!(v.is_met());
    }

    #[test]
    fn parse_extracts_json_from_noise() {
        let raw = "Here is my judgment:\n{\"verdict\":\"unmet\",\"remaining\":[\"x\"]}\nThanks!";
        let v = parse_verdict(raw).unwrap();
        assert!(matches!(v, GoalVerdict::Unmet { .. }));
    }

    #[test]
    fn parse_rejects_invalid() {
        assert!(parse_verdict("not json at all").is_err());
        assert!(parse_verdict(r#"{"verdict":"wat"}"#).is_err());
    }

    #[tokio::test]
    async fn run_verify_command_empty_is_pass() {
        assert!(run_verify_command("").await);
        assert!(run_verify_command("   ").await);
    }

    #[tokio::test]
    async fn run_verify_command_exit_zero() {
        assert!(run_verify_command("exit 0").await);
    }

    #[tokio::test]
    async fn run_verify_command_exit_nonzero() {
        assert!(!run_verify_command("exit 1").await);
    }

    #[test]
    fn build_verify_shell_args_supports_unix_and_windows_fallbacks() {
        assert_eq!(
            build_verify_shell_args_for(false, false, Some("cmd.exe"), "echo ok"),
            ("sh".into(), vec!["-c".into(), "echo ok".into()])
        );
        assert_eq!(
            build_verify_shell_args_for(
                true,
                true,
                Some(r"C:\Windows\System32\cmd.exe"),
                "echo ok"
            ),
            ("sh".into(), vec!["-c".into(), "echo ok".into()])
        );
        assert_eq!(
            build_verify_shell_args_for(true, false, Some(r"C:\Windows\System32\cmd.exe"), "dir"),
            (
                r"C:\Windows\System32\cmd.exe".into(),
                vec!["/D".into(), "/S".into(), "/C".into(), "dir".into()]
            )
        );
        assert_eq!(
            build_verify_shell_args_for(true, false, Some("   "), "dir"),
            (
                "cmd.exe".into(),
                vec!["/D".into(), "/S".into(), "/C".into(), "dir".into()]
            )
        );
    }

    #[tokio::test]
    async fn verify_with_model_forwards_model_name_into_chat_request() {
        use async_trait::async_trait;
        use futures::stream;
        use parking_lot::Mutex;
        use std::pin::Pin;
        use zhuye_llm::client::ModelClient;
        use zhuye_llm::error::LlmError;
        use zhuye_llm::{Capabilities, ChatEvent};

        struct ProbeModelClient {
            seen_model: Mutex<String>,
        }

        #[async_trait]
        impl ModelClient for ProbeModelClient {
            fn name(&self) -> &str {
                "anthropic"
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
            async fn stream(
                &self,
                request: ChatRequest,
                _cancel: CancellationToken,
            ) -> Result<
                Pin<Box<dyn futures::Stream<Item = Result<ChatEvent, LlmError>> + Send>>,
                LlmError,
            > {
                *self.seen_model.lock() = request.model;
                let events = vec![
                    Ok(ChatEvent::ContentDelta(
                        r#"{"verdict":"unmet","remaining":["apply edits"]}"#.into(),
                    )),
                    Ok(ChatEvent::MessageStop),
                ];
                Ok(Box::pin(stream::iter(events)))
            }
        }

        let client = ProbeModelClient {
            seen_model: Mutex::new(String::new()),
        };
        let verdict = verify_with_model(
            "upgrade submodule",
            "plan only",
            &client,
            Some("minimax-code/MiniMax-M3.1-Flash"),
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(*client.seen_model.lock(), "minimax-code/MiniMax-M3.1-Flash");
        assert!(matches!(verdict, GoalVerdict::Unmet { .. }));
    }
}
