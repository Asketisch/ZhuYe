# goal-queue 插件

<p align="center">  <b>中文</b> · <a href="README.en.md">English</a>  </p>

FIFO 队列模式的门控交付插件（默认关；常规自验证 goal 循环已独立为默认开启的 `goal-mode` 内置运行时插件）。

## 功能

- **queue(队列模式)**:`queue` 工具(`add` / `list` / `remove` /
  `clear` / `start` / `pause` / `status`)。FIFO 任务队列,driver 串行
  消费:前一条任务的 turn 结束(`TurnComplete`)后自动把下一条作为新
  turn 注入。持久化 `~/.zhuye/queue/<session>.json`,重启后未完成任务
  自动重新排队。
- **目标/队列 slash 命令**:保留 `/goal-queue:goal` / `/goal-queue:queue`
  提示命令；其中常规 `goal` 工具与自验证循环由默认开启的内置插件
  `goal-mode` 注册（如需关闭可 `zhuye plugin disable goal-mode`）。

## 安装 / 启用

```bash
zhuye plugin install plugins/goal-queue --scope user
zhuye plugin enable goal-queue@inline
```

启用后 headless(`zhuye exec`)/ serve / SDK 会话即注册 `queue` 工具并启动
队列 driver；slash 命令 `/goal-queue:goal` / `/goal-queue:queue` 引导模型使用
对应能力。

## 设计说明

- **与 `goal-mode` 分离**:常规自校验目标循环（`goal` 工具、`Op::EnterGoalMode` / `Op::ExitGoalMode` 与 `GoalController` 回合收敛续作）位于默认开启的内置插件 `goal-mode`；本插件 `goal-queue` 默认关闭，只门控 `queue` FIFO 队列工具及队列 driver（在 `Pure` profile 下禁用 `goal-queue` 也会跳过队列工具）。
- **事件驱动完成信号**:driver 订阅 thread 事件流,收到 `TurnComplete` 时结清当前 active 任务(`Success` → done,否则 failed 带 note)并立即尝试出队下一条。
