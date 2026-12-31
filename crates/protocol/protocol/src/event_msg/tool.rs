//! 工具调用生命周期载荷。

use serde::{Deserialize, Serialize};

use crate::item::ToolOutput;

/// 恢复时发现工具执行结果无法确认。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionUncertainEvent {
    /// 产生调用的会话。
    pub session_id: crate::ThreadId,
    /// 产生调用的回合。
    pub turn_id: crate::TurnId,
    /// 模型调用标识。
    pub call_id: String,
    /// 工具名称。
    pub tool_name: String,
}

/// 工具调用开始:模型开始生成某个 tool_use 时即发出(早于参数增量与执行)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallBeginEvent {
    /// 工具调用标识(LLM tool_use id),与同一调用的 `ToolCallArgsDelta` /
    /// `ToolCallOutputDelta` / `ToolCallEnd` 配对。
    pub call_id: String,
    /// 被调用的工具名。
    pub tool_name: String,
    /// 调用参数(JSON);core 流式路径在参数生成前即发出本事件,此处为
    /// `null`(参数增量见 `ToolCallArgsDelta`)。
    pub args: serde_json::Value,
    /// B1/B2:子 agent 会话 id(嵌套工具调用链追踪)。`None` = 直接工具调用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
}

/// 流式工具参数增量(v1.5 additive 变体,Protocol v0 冻结规则下新增 = 兼容)。
///
/// 模型生成 tool_use 参数期间,把 LLM 层的 `ChatEvent::ToolUseDelta`
/// 原样转发给客户端:call_id 由首个未终结的 ToolUseStart 提供。客户端
/// (TUI / SDK)可在**模型仍在生成时**渐进渲染 write / edit 等长参数
/// 工具的输入,不再面对 `ToolCallBegin(args 恒 null)` 的黑盒等待。
///
/// 兼容策略:`#[serde(default)]` 的字段形态与其它事件一致;老客户端
/// 收到未知 `type` 按 PROTOCOL.md 约定忽略即可。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallArgsDeltaEvent {
    /// 进行中的 tool_use 调用标识(与后续 `ToolCallBegin` 的工具对应)。
    pub call_id: String,
    /// 本次增量追加的原始 JSON 参数片段(未解析,由消费方累积)。
    pub delta: String,
}

/// 工具调用结束:工具执行完毕(成功或失败)后发出,携带完整输出。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallEndEvent {
    /// 工具调用标识(与 `ToolCallBegin.call_id` 配对)。
    pub call_id: String,
    /// 工具完整输出(内容块 + 错误标记 + 耗时)。
    pub output: ToolOutput,
    /// 工具执行是否失败(同 `output.is_error`)。
    pub is_error: bool,
    /// 工具执行耗时(毫秒,同 `output.elapsed_ms`)。
    pub elapsed_ms: u64,
    /// B1/B2:与 `ToolCallBeginEvent.child_id` 对应。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    /// 本次调用的完整参数(解析后的 JSON)。`ToolCallBegin.args` 恒为
    /// `null`(begin 只声明工具名,参数由 delta/落盘补齐),GUI 若只听
    /// begin+end 就永远拿不到参数 —— 工具卡摘要会退化成工具名(实机
    /// 实证)。end 携带解析后的完整参数,消费方可回填展示。可选 +
    /// skip 序列化,老消费方零感知(Protocol v0 additive)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    /// 与 `ToolCallBeginEvent.tool_name` 配对的工具名（可选 + skip 序列化，
    /// 供活动日志与终态消费方在无状态流中直接关联工具身份，Protocol v0 additive）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// v1.3 SDK:core → 客户端(serve 模式)的**远程工具执行请求**。
///
/// 客户端通过 `Op::RegisterTools` 注册的自定义工具被 LLM 调用时,
/// core 侧 `RemoteTool` 发出本事件;客户端在本地执行 handler 后用
/// `Op::ToolExecutionResponse { call_id, output }` 回执(同一 `call_id`
/// 配对)。等待语义与 `ApprovalRequest` 同构:超时 / 取消 / 通道关闭
/// 均会让工具调用以错误收尾。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionRequestEvent {
    /// 与 `Op::ToolExecutionResponse.call_id` 配对的请求标识(uuid)。
    pub call_id: String,
    /// 工具名(与 `Op::RegisterTools` 注册的 `RemoteToolSpec.name` 一致)。
    pub tool: String,
    /// LLM 发起的调用参数(已解析的 JSON 对象)。
    pub args: serde_json::Value,
}

/// 宿主通知客户端取消进行中的远程工具调用（超时或父回合已中断）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionCancelEvent {
    /// 与 [`ToolExecutionRequestEvent`] 对应的调用标识。
    pub call_id: String,
    /// 取消原因说明（如 `"cancelled"` / `"timeout"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// v1.4 A3:工具输出流式增量 —— 长时间运行的工具(bash 构建 / 测试等)
/// 在执行期间逐段上报输出,客户端无需等 `ToolCallEnd` 才能看到进展。
///
/// 与 `ToolCallEndEvent` 的关系:增量是**预览**,最终完整输出(含
/// elapsed_ms / metadata / 脱敏)仍以 End 事件为准;增量不做脱敏(内容
/// 只是进程原样 stdout/stderr 分片,持久化层照常在 End 后脱敏落盘)。
/// `call_id` 与 Begin/End 配对;`is_stderr` 区分流(界面可着色)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallOutputDeltaEvent {
    /// 工具调用标识(与 `ToolCallBegin` / `ToolCallEnd` 的 `call_id` 配对)。
    pub call_id: String,
    /// 本段增量文本(按行或按块,由工具侧决定粒度)。
    pub delta: String,
    /// 本段是否来自标准错误流。
    #[serde(default)]
    pub is_stderr: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v1.4 A3:增量事件 serde 往返 —— `is_stderr` 缺省反序列化为 false
    /// (旧 payload / 简化写入方兼容)。
    #[test]
    fn tool_call_output_delta_serde_roundtrip() {
        let ev = ToolCallOutputDeltaEvent {
            call_id: "call-42".into(),
            delta: "compiling foo...\n".into(),
            is_stderr: true,
        };
        let json = serde_json::to_string(&ev).unwrap();
        let back: ToolCallOutputDeltaEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back.call_id, "call-42");
        assert!(back.is_stderr);
        assert_eq!(back.delta, "compiling foo...\n");
    }

    /// `is_stderr` 字段缺省 → false(#[serde(default)] 兼容性)。
    #[test]
    fn tool_call_output_delta_is_stderr_defaults_false() {
        let back: ToolCallOutputDeltaEvent =
            serde_json::from_str(r#"{"call_id":"c","delta":"d"}"#).unwrap();
        assert!(!back.is_stderr);
    }
}
