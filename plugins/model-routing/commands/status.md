---
description: 查看当前模型自动路由（TierRouter / complexity / fallbacks / 配额冷却）配置说明与诊断建议
---

请检查当前会话或 `~/.zhuye/config.toml` 中的 `model-routing` 插件配置（包括 `[plugins].disabled_plugins`、`[plugins.config.model-routing]` 以及兼容段 `[routing.main]`），向用户摘要说明：
1. `model-routing` 插件是否启用；
2. 当前已配置的 `tiers` / `complexity` / `fallbacks` 路由表与 `hysteresis` 迟滞阈值；
3. 最近一轮是否发生过模型切换或凭据冷却事件，如有额外查询需求（参数 `$ARGUMENTS`）一并解答。
