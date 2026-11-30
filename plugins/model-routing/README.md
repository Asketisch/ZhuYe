# `model-routing` 插件

内置默认启用的**自动切换模型**插件（能力本体位于 [`crates/integrations/zhuye-model-routing/`](../../crates/integrations/zhuye-model-routing/)）。

## 提供能力

1. **启发式分级与迟滞防抖（`TierRouter`）**：结合输入复杂度、工具需求与连续失败次数在 `cheap` / `standard` / `flagship` 间自动升降档（默认降档迟滞 `hysteresis = 2` 保护缓存命中）。
2. **思考档位映射（`complexity`）**：支持 `[routing.main.complexity]` 与 `[plugins.config.model-routing.complexity]` 按 `low`..`ultra` 档位指定模型。
3. **跨模型降级（`fallbacks`）**：主模型凭据池耗尽时，按配置的 `fallbacks` 链依次切换到首个可用模型。
4. **配额追踪与冷却（`QuotaTracker`）**：单次调用结束后累计用量、可选调用厂商配额 API，并在耗尽时下发 `CooldownCredential` 触发冷却切凭据与 `QuotaExhausted` 事件。
5. **`models.dev` 后台刷新**：按 24h TTL 后台刷新模型能力目录，随插件卸载自动取消。

## 配置示例

在 `~/.zhuye/config.toml` 中配置（兼容沿用原有 `[routing.main]` 字段，显式 `[plugins.config.model-routing]` 优先覆盖）：

```toml
[plugins.config.model-routing]
auto_tier = true
hysteresis = 2
fallbacks = ["anthropic/claude-sonnet-4", "openai/gpt-4o"]
quota_tracking = true
models_dev_refresh = true

[plugins.config.model-routing.tiers]
cheap = "openai/gpt-4o-mini"
standard = "openai/gpt-5"
flagship = "anthropic/claude-opus-4"

[plugins.config.model-routing.complexity]
low = "openai/gpt-4o-mini"
high = "anthropic/claude-opus-4"
```

## 启用 / 禁用

- 默认启用。如需彻底关闭所有自动切模、跨模型降级与 `models.dev` 刷新（回归核心层纯粹单模型直连）：

```bash
zhuye plugin disable model-routing@inline
```

或在 `~/.zhuye/config.toml` 中配置：

```toml
[plugins]
disabled_plugins = ["model-routing"]
```
