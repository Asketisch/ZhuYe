//! progress-nudge 辅助 + `url_host` host 抽取器(v1.x)。
//!
//! 常量与自由函数,供 `tool_exec` 检测非产出循环(重复相同的工具调用、
//! 重复抓取同一域名、迭代预算近乎耗尽),并注入结构化的
//! `<system-reminder>` 引导模型给出最终答案。

use crate::graph::state::AgentState;

/// v1.6:从注入文案库取 nudge section 并用 minijinja 渲染 `{{ var }}`。
/// 缺失 key 时用 `fallback` 兜底;渲染失败也回落原始模板值。
fn render_nudge(
    set: &zhuye_prompt::PromptSet,
    key: &str,
    fallback: &str,
    vars: &serde_json::Value,
) -> String {
    let template = set.get_or(key, fallback);
    zhuye_prompt::render(template, vars).unwrap_or_else(|_| fallback.to_string())
}

/// progress-nudge:web_fetch 历史条目保留上限(超过则淘汰最早)。
pub(crate) const WEB_HISTORY_CAP: usize = 6;
/// progress-nudge:web_fetch 累计超过此值开始考虑注入结构化摘要。
pub(crate) const WEB_HISTORY_NUDGE_THRESHOLD: usize = 3;
/// progress-nudge:同一域名被访问达到此次数注入「信息已充分」提醒。
pub(crate) const WEB_DOMAIN_REPEAT_THRESHOLD: u32 = 2;
/// progress-nudge:迭代剩余 ≤ 此值时注入「请立即作答」强收口提示。
/// 与 `model_call` 的 max_iterations 安全阀配合:剩余 2 时 tool_exec 注入
/// nudge → model_call 让模型在最后一次迭代产出 `FINAL ANSWER:`。
pub(crate) const MAX_ITERATIONS_REMAINING_THRESHOLD: u32 = 2;

/// auto-continue:单 turn 内因「输出被 `max_tokens` 截断」而自动续作的
/// 次数上限。每次续作追加一条 User "请继续并收口" 消息并回到 `PreLoop`;
/// 续作同时也让 `iteration` +1,所以 `max_iterations` 安全阀仍是硬上限。
/// 3 次足以让需要长推理的题(如 GAIA Rubik's cube)补完作答,又不至于在
/// 模型反复啰嗦时无限烧 token。
pub(crate) const MAX_AUTO_CONTINUATIONS: u32 = 3;

/// 从 URL 中提取 host(netloc,小写)。失败时返回 None。
pub fn url_host(url: &str) -> Option<String> {
    // 避免引入 url crate:轻量解析 scheme://host/...
    let rest = url.split_once("://")?.1;
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.split('@').next_back().unwrap_or(host); // 去掉 userinfo
    let host = host.split(':').next().unwrap_or(host); // 去掉 port
    if host.is_empty() {
        None
    } else {
        Some(host.to_lowercase())
    }
}

/// v1.x progress-nudge:在 tool_exec 末尾根据 web_fetch 历史 + 域名计数
/// + 迭代剩余决定是否注入结构化提示。四个触发条件(任一即注入):
/// 0. 迭代剩余 ≤ `MAX_ITERATIONS_REMAINING_THRESHOLD` → 注入「请立即作答」
/// 1. web_fetch 次数 ≥ WEB_HISTORY_NUDGE_THRESHOLD → 注入「已收集事实」摘要
/// 2. 同一域名 ≥ WEB_DOMAIN_REPEAT_THRESHOLD 次 → 注入「信息已充分」
///
/// 与 `model_call` 的 max_iterations 安全阀配合:剩余 ≤ 2 时本轮 tool_exec
/// 注入 nudge → 回到 model_call 时模型在最后一次迭代被逼收口产出
/// `FINAL ANSWER:`,而非带着 "Let me check ..." 中途用尽迭代。
pub fn maybe_inject_progress_nudge(state: &mut AgentState, max_iterations: u32) {
    let set = zhuye_prompt::library().resolve("");
    maybe_inject_progress_nudge_with_mode(state, max_iterations, &set, true, false);
}

/// 在 `tool_exec` 末尾检查抓取收敛或迭代预算并按需注入提醒；
/// `plan-mode`/`goal-mode` 的迭代收口由插件 `BeforeModelCall` 接管，核心路径仅保留通用默认分支。
#[allow(dead_code)]
pub(crate) fn maybe_inject_progress_nudge_with_set(
    state: &mut AgentState,
    max_iterations: u32,
    set: &zhuye_prompt::PromptSet,
    include_iteration_nudge: bool,
) {
    maybe_inject_progress_nudge_with_mode(
        state,
        max_iterations,
        set,
        include_iteration_nudge,
        false,
    );
}

/// 与 [`maybe_inject_progress_nudge_with_set`] 同源，额外支持在结构化 JSON 输出模式下
/// 避免注入 `FINAL ANSWER: <answer>` 文案（防止破坏裸 JSON 契约）。
pub(crate) fn maybe_inject_progress_nudge_with_mode(
    state: &mut AgentState,
    max_iterations: u32,
    set: &zhuye_prompt::PromptSet,
    include_iteration_nudge: bool,
    structured_json_active: bool,
) {
    maybe_inject_progress_nudge_with_opts(
        state,
        max_iterations,
        set,
        include_iteration_nudge,
        true,
        structured_json_active,
    );
}

/// 完整参数版本：支持按本批工具是否包含 `web_fetch` 门控网页收敛提醒，
/// 避免调研期域名计数在切回代码编辑/测试后持续刷屏 `FINAL ANSWER:`。
pub(crate) fn maybe_inject_progress_nudge_with_opts(
    state: &mut AgentState,
    max_iterations: u32,
    set: &zhuye_prompt::PromptSet,
    include_iteration_nudge: bool,
    include_web_nudge: bool,
    structured_json_active: bool,
) {
    let mut nudge_lines: Vec<String> = Vec::new();
    let json_wrapup_directive =
        "a single valid raw JSON value matching the required schema (no markdown fences or prose)";

    // 触发条件 0:迭代剩余很少 → 必须立即作答(最高优先级,与 web_fetch 无关,
    // 故不再因 web_fetch_history 为空而提前 return)。
    let remaining = max_iterations.saturating_sub(state.iteration);
    if include_iteration_nudge
        && remaining <= MAX_ITERATIONS_REMAINING_THRESHOLD
        && max_iterations > 0
    {
        if structured_json_active {
            nudge_lines.push(format!(
                "You are on iteration {}/{max_iterations} and are about to run out of turns. \
                 Stop calling tools NOW. Give your final answer immediately as {json_wrapup_directive}. \
                 Base it on the information you already have — do not attempt any further tool calls.",
                state.iteration
            ));
        } else {
            let vars = serde_json::json!({
                "iteration": state.iteration,
                "max_iterations": max_iterations,
                "final_answer_template": zhuye_prompt::FINAL_ANSWER_TEMPLATE,
            });
            // v1.6:文案外置为 `runtime.nudge-final` section。
            nudge_lines.push(render_nudge(
                set,
                "runtime.nudge-final",
                "You are on iteration {{ iteration }}/{{ max_iterations }} and are about to run out of turns. \
                 Stop calling tools NOW. Give your final answer immediately using the \
                 template: {{ final_answer_template }}. Base it on the information you \
                 already have — do not attempt any further tool calls.",
                &vars,
            ));
        }
    }

    // 触发条件 1:N 次 web_fetch → 列出已抓 URL + 片段(仅在本批实际调用 web_fetch 时注入)
    if include_web_nudge && !state.web_fetch_history.is_empty() {
        let n = state.web_fetch_history.len();
        if n >= WEB_HISTORY_NUDGE_THRESHOLD {
            // v1.6:标题行外置为 `runtime.nudge-web-fetched` section。
            nudge_lines.push(render_nudge(
                set,
                "runtime.nudge-web-fetched",
                "You have fetched {{ count }} web pages so far. Facts collected (URL → excerpt):",
                &serde_json::json!({ "count": n }),
            ));
            for (i, e) in state.web_fetch_history.iter().enumerate() {
                let domain = url_host(&e.url).unwrap_or_else(|| "?".into());
                let snippet: String = e
                    .snippet
                    .chars()
                    .take(120)
                    .collect::<String>()
                    .replace('\n', " ");
                nudge_lines.push(format!("  [{}] {} — {}…", i + 1, domain, snippet));
            }
            if structured_json_active {
                nudge_lines.push(format!(
                    "Review these facts. If you have enough to answer, stop calling tools \
                     and respond with {json_wrapup_directive}. Do NOT keep searching."
                ));
            } else {
                // v1.6:收尾行外置为 `runtime.nudge-web-review` section。
                nudge_lines.push(render_nudge(
                    set,
                    "runtime.nudge-web-review",
                    "Review these facts. If you have enough to answer, stop calling tools \
                     and respond with: {{ final_answer_template }}. Do NOT keep searching.",
                    &serde_json::json!({
                        "final_answer_template": zhuye_prompt::FINAL_ANSWER_TEMPLATE,
                    }),
                ));
            }
        }

        // 触发条件 2:同域名重复 → 信息已充分
        let repeated: Vec<(&String, &u32)> = state
            .web_domain_counts
            .iter()
            .filter(|(_, c)| **c >= WEB_DOMAIN_REPEAT_THRESHOLD)
            .collect();
        if !repeated.is_empty() {
            let list = repeated
                .iter()
                .map(|(d, c)| format!("{}×{}", d, c))
                .collect::<Vec<_>>()
                .join(", ");
            if structured_json_active {
                nudge_lines.push(format!(
                    "You have already fetched from the same domain(s) multiple times ({list}). \
                     You almost certainly have enough information — respond with \
                     {json_wrapup_directive} now."
                ));
            } else {
                // v1.6:文案外置为 `runtime.nudge-domain-repeat` section。
                nudge_lines.push(render_nudge(
                    set,
                    "runtime.nudge-domain-repeat",
                    "You have already fetched from the same domain(s) multiple times ({{ domains }}). \
                     You almost certainly have enough information — respond with \
                     {{ final_answer_template }} now.",
                    &serde_json::json!({
                        "domains": list,
                        "final_answer_template": zhuye_prompt::FINAL_ANSWER_TEMPLATE,
                    }),
                ));
            }
        }
    }

    if nudge_lines.is_empty() {
        return;
    }

    let nudge = nudge_lines.join("\n");
    state
        .messages
        .messages
        .push(crate::reminder::chat_message(&nudge));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::state::WebFetchEntry;

    #[test]
    fn web_nudge_suppressed_when_include_web_nudge_is_false() {
        let mut state = AgentState::default();
        state.web_fetch_history.push(WebFetchEntry {
            url: "https://docs.bigmodel.cn/a".into(),
            snippet: "doc a".into(),
            bytes: 10,
        });
        state.web_domain_counts.insert("docs.bigmodel.cn".into(), 2);
        let set = zhuye_prompt::PromptSet::embedded_default();

        // 非 web_fetch 批次（如 edit / bash）不应再注入陈旧的同域名收口提醒。
        maybe_inject_progress_nudge_with_opts(&mut state, 32, &set, false, false, false);
        assert!(state.messages.messages.is_empty());

        // 本批实际调用 web_fetch 时仍应注入同域名收敛提醒。
        maybe_inject_progress_nudge_with_opts(&mut state, 32, &set, false, true, false);
        assert_eq!(state.messages.messages.len(), 1);
    }
}
