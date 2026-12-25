//! `zhuye pipeline ...` —— v1.1.0 Phase 5 CLI:运行 DAG 流水线。
//!
//! 镜像 `zhuye discussion run` 的设计 —— 读 TOML config + 调
//! `zhuye_pipeline::Pipeline::from_toml` + 跑 `Pipeline::run` + 打印报告。
//!
//! ## 与 `zhuye discussion run` 的区别
//!
//! - `discussion` 用 `DiscussionConfig`(顺序 / 并发 + 共识 round-based),
//!   `pipeline` 用 DAG 拓扑(任意 `depends_on`)。
//! - `discussion` 调 `DiscussionOrchestrator`;`pipeline` 调
//!   `zhuye_pipeline::Pipeline`。
//! - 持久化:discussion transcript 写到 rollout JSONL;pipeline report
//!   写到 `--output` 文件(默认 stdout)。

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use tokio_util::sync::CancellationToken;
use zhuye_llm::ModelRegistry;
use zhuye_protocol::ThreadId;
use zhuye_task::{FileTaskStore, FileTeamStore, TaskManager, TeamFile};

use zhuye_pipeline::{FailurePolicy, Pipeline, PipelineContext, PipelineReport};
use zhuye_subagent::SubAgentFactory;

/// `zhuye pipeline run -c <config.toml> --topic <topic> [--failure-policy abort|continue_collect] [--output <path>] [--input k=v ...]`。
///
/// 流程:
/// 1. 读 TOML config。
/// 2. 用 `runner_for` 闭包为每个 label 选 runner(默认走 4 阶段预设)。
/// 3. 构造 `SubAgentFactory` + `TaskManager` + `CancellationToken`。
/// 4. `pipeline.run(ctx)` → `PipelineReport`。
/// 5. 打印人类可读报告,JSON 序列化写到 `--output`(可选)。
///
/// v1.6:`--input key=value`(可重复)填充 `PipelineContext.inputs`,
/// 模板 `{{input.<key>}}` 可引用 —— 此前 inputs 恒空,引用即渲染失败。
pub async fn run(
    config: &std::path::Path,
    topic: &str,
    failure_policy: Option<&str>,
    output: Option<&std::path::Path>,
    inputs: &[String],
) -> anyhow::Result<()> {
    if topic.trim().is_empty() {
        return Err(anyhow!("--topic must be non-empty"));
    }
    let parsed_inputs = parse_inputs(inputs)?;
    let toml_src = std::fs::read_to_string(config)
        .with_context(|| format!("read config {}", config.display()))?;

    // 构造 manager(读 ~/.zhuye 已有 team)与 factory。
    let manager = Arc::new(build_manager()?);
    let factory = Arc::new(build_factory(manager.clone()).await?);

    // 预加载所有 team 到本地 HashMap —— `from_toml` 的 runner_for 闭包
    // 签名是同步的,无法直接 `await manager.get_team`。
    let team_index = build_team_index(&manager).await?;
    if team_index.is_empty() {
        eprintln!(
            "warn: no teams found under ~/.zhuye/teams/ — \
             create teams first with `zhuye task team create <name>`"
        );
    }

    // runner 闭包:按 runner 类型分发("shell" 直跑命令;team 类节点按
    // label 选预设)。`TeamNodeRunner` 需要 team 文件,实际
    // `factory.add_spec` 在 runner.run 阶段完成,这里只构造 runner 实例。
    // 修复原因/依据(L77):此前在调用 `default_runner_for` 前就急切查 `team_index` 并
    // return None,导致 `runner = "shell"` 等不依赖 team 的流水线在空 team 环境下被误拒;
    // 下沉到 `team_for_label` 延迟回调,仅实际使用预设 team 的节点缺 team 时报错。
    let pipeline = build_pipeline_from_toml(&toml_src, &team_index)?;

    let mut pipeline = pipeline;
    if let Some(p) = failure_policy {
        pipeline = pipeline.with_failure_policy(
            FailurePolicy::parse(p).map_err(|e| anyhow!("invalid --failure-policy: {e}"))?,
        );
    }

    let ctx = PipelineContext {
        topic: topic.to_string(),
        inputs: parsed_inputs,
        factory: factory.clone(),
        manager: manager.clone(),
        cancel: CancellationToken::new(),
        human_gate: None,
    };

    let report: PipelineReport = pipeline
        .run(ctx)
        .await
        .map_err(|e| anyhow!("pipeline run failed: {e}"))?;

    // 1. stdout:人类可读报告。
    print_report_human(&report);

    // 2. `--output` 写 JSON(若指定)。
    if let Some(out_path) = output {
        let json = serde_json::to_string_pretty(&report)?;
        std::fs::write(out_path, json)
            .with_context(|| format!("write report {}", out_path.display()))?;
        eprintln!("report written to {}", out_path.display());
    }

    // 整体 status 非 success 时,exit code = 1(便于 CI 调用)。
    if report.status != "success" {
        std::process::exit(1);
    }
    Ok(())
}

/// 把 `--input key=value` 参数列表解析为模板 inputs 映射。
///
/// 格式:`key=value`(首个 `=` 分割,value 可再含 `=`)。key 为空报错;
/// 重复 key 后者覆盖前者。
fn parse_inputs(inputs: &[String]) -> anyhow::Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    for raw in inputs {
        let (k, v) = raw
            .split_once('=')
            .ok_or_else(|| anyhow!("invalid --input '{raw}' (expected key=value)"))?;
        let k = k.trim();
        if k.is_empty() {
            return Err(anyhow!("invalid --input '{raw}' (empty key)"));
        }
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

/// 构造 `SubAgentFactory` —— 不带 recorder(headless CLI 不写 rollout)。
///
/// v1.6:registry 从配置引导(含 `ZHUYE_MODEL=mock` 离线注册),默认
/// model 用 resolved spec —— 此前空 registry + 硬编码 `"openai/gpt-4o"`
/// 使 team 节点 spawn 在任何配置下都无法命中客户端(测试只能断言
/// 渲染失败路径)。mock 下整条 plan→prd→exec→verify 可离线跑通。
///
/// `model = "free"`(运行时从 provider 清单里挑免费模型)在此解析成
/// 具体 id —— 子 agent 拿到的必须是真实模型名。
async fn build_factory(_manager: Arc<TaskManager>) -> anyhow::Result<SubAgentFactory> {
    let cfg = zhuye_config::load_default();
    let registry = Arc::new(ModelRegistry::new());
    cfg.apply_to_registry(&registry)
        .map_err(|e| anyhow!("build provider from config: {e}"))?;
    let model = zhuye_config::resolve_model_spec(&cfg, &registry)
        .await
        .map_err(|e| anyhow!("resolve model: {e}"))?
        .unwrap_or_else(|| "openai/gpt-4o".to_string());
    let parent_tools = zhuye_exec::pipeline_default_tools(&cfg);
    Ok(SubAgentFactory::new(
        ThreadId::new(),
        model,
        registry,
        None, // child_registry: 回退父级 registry
        parent_tools,
        CancellationToken::new(),
        None,
    ))
}

/// 解析并构建 pipeline;team 索引延迟到具体 node runner 解析时按需查询,
/// 避免纯 `"shell"` 流水线被空 `team_index` 拦截。
fn build_pipeline_from_toml(
    toml_src: &str,
    team_index: &HashMap<String, TeamFile>,
) -> anyhow::Result<Pipeline> {
    Pipeline::from_toml(toml_src, |label, runner, params| {
        zhuye_pipeline::nodes::default_runner_for(label, runner, params, |team_name| {
            match team_index.get(team_name) {
                Some(t) => Some(t.clone()),
                None => {
                    eprintln!(
                        "warn: pipeline node '{label}' requires team '{team_name}' (use `zhuye task team create`)"
                    );
                    None
                }
            }
        })
    })
    .map_err(Into::into)
}

/// CLI 自带的 TaskManager —— 走 `~/.zhuye/tasks/` 与 `~/.zhuye/teams/`。
fn build_manager() -> anyhow::Result<TaskManager> {
    let task_store =
        FileTaskStore::with_default_home().map_err(|e| anyhow!("FileTaskStore init: {e}"))?;
    let team_store =
        FileTeamStore::with_default_home().map_err(|e| anyhow!("FileTeamStore init: {e}"))?;
    Ok(TaskManager::new(Arc::new(task_store), Arc::new(team_store)))
}

/// `zhuye pipeline team <name> --topic <topic>` —— 用已注册团队跑四阶段
/// 预设 pipeline(plan → prd → exec → verify)。v1.x:接线此前孤儿的
/// `run_team_pipeline` / `TEAM_PIPELINE_TOML`。
pub async fn run_team(team_name: &str, topic: &str) -> anyhow::Result<()> {
    let manager = Arc::new(build_manager()?);
    let factory = Arc::new(build_factory(manager.clone()).await?);
    let cancel = CancellationToken::new();
    let report =
        zhuye_pipeline::run_team_pipeline(manager, team_name, topic.to_string(), factory, cancel)
            .await
            .map_err(|e| anyhow!("team pipeline failed: {e}"))?;
    let has_failed = report.nodes.iter().any(|n| n.status != "success");
    println!(
        "Team pipeline '{team_name}' completed: {} ({} ms)",
        report.status, report.total_elapsed_ms
    );
    // v1.6:逐节点打印状态(此前仅失败时打印;mock 全链成功后无任何
    // 节点输出,e2e 与用户都无法确认各阶段结果)。
    for n in &report.nodes {
        println!("  - {:<8} [{:<7}] {:>6}ms", n.name, n.status, n.elapsed_ms);
        if let Some(err) = &n.error {
            println!("      error: {err}");
        }
    }
    if has_failed {
        std::process::exit(1);
    }
    Ok(())
}

/// 把 manager 中所有 team 拉到一个 `HashMap<name, TeamFile>`。
///
/// `Pipeline::from_toml` 的 runner_for 闭包签名是同步的(`FnMut`),
/// 不能 `await`,因此先把 `team_store` 里的内容拍扁到内存里。
/// team 数量在实践中是 O(10),一次性加载无开销。
async fn build_team_index(manager: &TaskManager) -> anyhow::Result<HashMap<String, TeamFile>> {
    let mut idx = HashMap::new();
    for team in manager
        .list_teams()
        .await
        .map_err(|e| anyhow!("list teams: {e}"))?
    {
        idx.insert(team.name.clone(), team);
    }
    Ok(idx)
}

/// stdout 上的报告格式(非 JSON):
///
/// ```text
/// pipeline: <topic>                  # pipeline 主题
/// status: success | partial | failed # 运行状态
/// failure_policy: abort | continue_collect  # 失败策略
/// total_elapsed_ms: <ms>             # 总耗时(毫秒)
///
/// nodes:                             # 节点执行结果
///   - plan    [success]   123ms  result="Plan for: build CLI..."
///   - prd     [success]   456ms  result="PRD from plan: ..."
///   - exec    [failed ]   789ms  error="..."
/// ```
fn print_report_human(report: &PipelineReport) {
    println!("pipeline: {}", report.topic);
    println!("status: {}", report.status);
    println!("failure_policy: {}", report.failure_policy);
    println!("total_elapsed_ms: {}", report.total_elapsed_ms);
    println!();
    println!("nodes:");
    for n in &report.nodes {
        let badge = match n.status.as_str() {
            "success" => "[success]",
            "failed" => "[failed ]",
            "skipped" => "[skipped]",
            other => {
                // 修复原因/依据：单个未知节点状态不应中断后续节点报告的打印。
                println!("  - {:<8} [unknown({})]", n.name, other);
                continue;
            }
        };
        println!("  - {:<8} {} {:>6}ms", n.name, badge, n.elapsed_ms);
        if let Some(err) = &n.error {
            println!("      error: {}", err);
        } else if let Some(result) = n.outputs.get("result") {
            let result_str = match result {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let truncated = truncate_chars(&result_str, 80);
            println!(
                "      result: {}{}",
                truncated,
                if result_str.chars().count() > 80 {
                    "..."
                } else {
                    ""
                }
            );
        }
    }
}

/// 按字符截断(避免切 UTF-8 边界)。
fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_handles_ascii_and_unicode() {
        assert_eq!(truncate_chars("hello", 3), "hel");
        assert_eq!(truncate_chars("你好世界", 2), "你好");
        // 不足 max_chars 时原样返回。
        assert_eq!(truncate_chars("hi", 10), "hi");
    }

    #[test]
    fn parse_inputs_accepts_kv_and_rejects_malformed() {
        let m = parse_inputs(&["audience=engineers".into(), "x=a=b".into()]).unwrap();
        assert_eq!(m.get("audience").map(String::as_str), Some("engineers"));
        assert_eq!(m.get("x").map(String::as_str), Some("a=b"), "首个 = 分割");
        // 重复 key 后者覆盖。
        let m = parse_inputs(&["k=1".into(), "k=2".into()]).unwrap();
        assert_eq!(m.get("k").map(String::as_str), Some("2"));
        // 缺 = / 空 key 报错。
        assert!(parse_inputs(&["nokey".into()]).is_err());
        assert!(parse_inputs(&["=v".into()]).is_err());
        // 空列表 → 空映射。
        assert!(parse_inputs(&[]).unwrap().is_empty());
    }

    /// 回归测试(L77):纯 `"shell"` pipeline 在没有任何 team 时仍可构造,
    /// 仅 preset team 节点缺 team 时报错。
    #[test]
    fn build_pipeline_allows_shell_without_teams() {
        let toml = r#"
[nodes.build]
runner = "shell"

[nodes.build.params]
command = "echo ok"
"#;
        let p = build_pipeline_from_toml(toml, &HashMap::new()).unwrap();
        assert_eq!(p.node_count(), 1);
    }
}
