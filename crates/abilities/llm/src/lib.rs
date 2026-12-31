//! llm — ModelClient trait, Capabilities, provider 实现,以及 v1.0
//! 多 Provider 路由(`ModelRegistry` credential pool / `Credential` /
//! `RoutingPolicy` / `CooldownEntry`)。
//!
//! 内置 provider:OpenAI(Chat Completions)、Anthropic(Messages)、
//! Ollama(原生 `/api/chat` NDJSON 流)、OpenAI Responses、
//! Google AI(Gemini `streamGenerateContent`)。
//! Responses API / MCP 推迟至 v1+ 引入。
//!
//! v1.0: 新增 `Credential` / `CredentialPool` / `RoutingPolicy` /
//! `CooldownEntry` 支持 round-robin credentials + cooldown + per-role
//! 路由。`ModelRegistry` 从单值 `HashMap<name, client>` 升级为
//! `HashMap<name, CredentialPool>` 池化结构,旧 `register` / `get` /
//! `resolve` / `list` API 保留(部分 `#[deprecated]`)。

/// 动态凭据解析与请求鉴权辅助。
pub mod auth;
/// 计费与用量记账（账号池 / 熔断器 / 配额 / 成本账本 / 凭证冷却）。
pub mod billing;
pub use billing::circuit_breaker::{
    CircuitBreakerConfig, CircuitBreakerSnapshot, CircuitState, ProviderCircuitRegistry,
};
/// v1.x:prompt cache 保温(cache warming)决策 —— 纯函数,零 I/O。
pub mod cache_warming;
pub mod capabilities;
pub mod client;
pub mod error;
pub mod event;
pub mod model_catalog;
/// models.dev 社区模型目录(窗口 / 输出上限 / 视觉 / 思考档位)。
pub mod models_dev;
pub mod output_budget;
pub mod policy;
pub mod providers;
pub mod reasoning_effort;
pub mod registry;
pub mod request;
/// F43:动态选模(回合分类 + 迟滞 + 角色绑定 + 能力槽位)。
pub mod routing;
/// v1.x:strict schema 折叠(不支持约束写进 description,双保险)。
pub mod schema_fold;
/// v1.12 智能切换编排器(smart-switch 门控型 bundled 插件的能力本体)。
pub mod smart_switch;
/// 结构化 JSON 输出统一原语（名称清洗、平衡括号提取、Schema 校验与降级判定）。
pub mod structured_json;
/// 任务树共享预算的原子预留与结算。
pub mod task_budget;
/// VCR 录制与离线确定性回放客户端。
pub mod vcr;

pub use auth::{AuthRequestProfile, CredentialAuthResolver, ResolvedCredentialAuth};
pub use billing::accounts;
pub use billing::cooldown;
pub use billing::credential;
pub use billing::context_overflow::{
    MINIMAX_2013_OVERFLOW_MIN_TOKENS, is_context_overflow_error,
    is_context_overflow_or_likely_2013,
};
pub use billing::exhaustion::{ExhaustionKind, classify_exhaustion};
pub use billing::quota;
pub use billing::spend::{
    self, BudgetCheck, BudgetScope, CostAttribution, OverBudgetAction, SpendEntry, SpendLedger,
};
pub use cache_warming::{
    CacheObservation, CacheWarmingDecision, CacheWarmingSettings, METADATA_WARM_REPLAY,
    METADATA_WARM_REPLAY_VALUE, SkipReason, WarmingAction, WarmingPhase, effective_ttl_secs,
    evaluate, refresh_delay, refresh_delay_secs,
};
pub use capabilities::{Capabilities, ProviderKind};
pub use client::{BoxedModelClient, CompleteOutput, ModelClient};
pub use cooldown::{CooldownEntry, CooldownErrorKind, CooldownKey, CooldownReason};
pub use credential::Credential;
pub use error::LlmError;
pub use event::ChatEvent;
pub use model_catalog::{
    DEFAULT_ALWAYS_FREE, DEFAULT_FREE_ID_PATTERNS, FreeModelRules, FreeTierInfo, ModelInfo,
    free_tier_hint,
};
pub use models_dev::{
    CACHE_TTL_SECS, DevCatalog, LEAST_WINDOW, MODELS_DEV_URL, ModelAbilities, ModelCost,
    abilities_for, cost_for, enrich_model_info, install_catalog, refresh, refresh_if_stale,
    with_snapshot_catalog, with_test_catalog,
};
pub use policy::{Role, RoutingPolicy, RoutingStrategy, SpecSlot};
pub use providers::{
    AihubmixQuotaProvider, AnthropicClient, AnthropicConfig, CursorClient, CursorConfig,
    DEFAULT_MOCK_MODEL, DEFAULT_MOCK_REPLY, DeepseekQuotaProvider, ENV_MOCK_SCRIPT, GoogleClient,
    GoogleConfig, KimiQuotaProvider, MinimaxQuotaProvider, MockClient, MockReply, ModelPricing,
    MoonshotQuotaProvider, NewapiQuotaProvider, NovitaQuotaProvider, OllamaClient, OllamaConfig,
    OpenAIClient, OpenAIConfig, OpenAIResponsesClient, OpenAIResponsesConfig,
    OpenrouterQuotaProvider, QuotaError, QuotaProvider, QuotaSnapshot, RateCard, ResolvedPricing,
    SiliconflowQuotaProvider, StepfunQuotaProvider, ZenmuxQuotaProvider, ZhipuBalanceQuotaProvider,
    ZhipuQuotaProvider, context_window_for, context_window_override_for, cumulative_cost_usd,
    detect_wallet_provider, is_priced, normalize_model_spec, price, pricing_for, pricing_table,
    rate_card, rate_cards, resolve_pricing, set_context_window_overrides,
    set_model_pricing_overrides,
};
pub use quota::{
    CredentialKey, DEFAULT_API_EXHAUSTION_COOLDOWN, MIN_SNAPSHOT_COOLDOWN, QuotaConfig,
    QuotaCooldownDecision, QuotaSource, QuotaTracker, SharedQuotaTracker,
    cooldown_duration_from_snapshot,
};
pub use reasoning_effort::{
    DEFAULT_MAX_EFFORT, clamp_effort_for_model, effort_menu_for_model, effort_wire_str,
    max_effort_for_model, supported_efforts_for_model,
};
pub use registry::{CredentialPool, ModelRegistry, NextClient, PoolEntry, SharedModelRegistry};
pub use request::{
    AssistantContent, CacheBreak, CacheControl, CacheControlKind, CacheTtl, ChatMessage,
    ChatRequest, ContentBlock, ReasoningEffort, ResponseFormat, SystemBlock, SystemBlocks,
    ThinkingConfig, ToolCallRequest, ToolResult, ToolSpec, UserContent,
};
pub use schema_fold::{
    FoldedRequestSchema, FoldedSchema, fold_schema_with_strict, fold_schema_with_strict_opts,
    fold_to_strict, notes_to_description,
};
pub use smart_switch::{SMART_SWITCH_POLL_SECS, SmartSwitchController, cooldown_from_snapshot};
pub use structured_json::{
    extract_json_object, extract_json_value, format_schema_prompt_instruction, has_json_keyword,
    is_response_format_unsupported_error, is_structured_format, sanitize_schema_name,
    validate_json_schema, validate_response_json,
};
pub use vcr::{VcrCassette, VcrClient, VcrEntry, VcrMode};
