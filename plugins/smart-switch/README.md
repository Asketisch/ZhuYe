# smart-switch(智能切换)

模型组额度耗尽的智能切换编排器 —— 门控型 bundled 插件,能力本体在
`crates/abilities/zhuye-llm/src/smart_switch.rs`,默认启用。

## 做什么

对 config 里声明了 `[quota]`(`check_via = "kimi" / "zhipu" / "deepseek" …`)
的凭据,**周期轮询**(默认 5 分钟)厂商余额 / 套餐 API:

1. **提前冷却**:额度耗尽的凭据立即 `mark_cooldown(QuotaExhausted)`,
   不必等下一次请求先失败一轮;池内其余凭据 / fallback 链无缝接管。
2. **恢复解除**:充值或窗口重置后(快照显示不再耗尽)自动
   `clear_cooldown`,凭据回归轮换 —— 此前 QuotaExhausted 冷却只能等
   到期,充值不生效。
3. **组级信号**:某模型组全部凭据冷却时发
   `Routing { kind: group_drained }` 事件,宿主(GUI / TUI)据此持久化
   迁移 `[active].group`、标红组列表。

## 不做什么

请求级的耗尽切换(错误体耗尽分类 → 长冷却 → spec fallback)是
`zhuye-core` model_call 的常驻行为,不受本插件门控 —— 关闭本插件只是
失去**主动轮询**面,被动切换照常工作。

## 配置入口

- 凭据级:`[[model_group.credentials]]` 的 `[quota]` 子表
  (`window_secs` / `max_tokens` / `check_via`),钱包类厂商
  (deepseek / moonshot / siliconflow / stepfun / openrouter / novita /
  zhipu_balance / aihubmix / newapi)填 `window_secs = 86400`、
  `max_tokens = 0` 即可(钱包判定走余额,本地窗口统计不参与)。
- 插件级:`zhuye plugin disable smart-switch@inline` 或
  `[plugins].disabled_plugins = ["smart-switch"]`(需重启会话)。
