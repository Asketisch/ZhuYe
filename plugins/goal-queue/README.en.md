# goal-queue plugin

<p align="center">  <a href="README.md">中文</a> · <b>English</b>  </p>

The gated delivery plugin for FIFO queue mode (off by default; the standard self-verified goal loop is now provided by the default-ON bundled `goal-mode` plugin).

## Features

- **queue (queue mode)**: the `queue` tool (`add` / `list` / `remove` /
  `clear` / `start` / `pause` / `status`). A FIFO task queue consumed
  serially by a driver: after the current task's turn ends
  (`TurnComplete`), the next task is automatically injected as a new
  turn. Persisted to `~/.zhuye/queue/<session>.json`; unfinished tasks
  are automatically re-queued after a restart.
- **Goal / queue slash commands**: ships `/goal-queue:goal` and
  `/goal-queue:queue` guidance commands, while the core `goal` tool and
  self-verified continuation loop live in the default-ON bundled
  `goal-mode` plugin (disable via `zhuye plugin disable goal-mode`).

## Install / enable

```bash
zhuye plugin install plugins/goal-queue --scope user
zhuye plugin enable goal-queue@inline
```

Once enabled, headless (`zhuye exec`) / serve / SDK sessions register
the `queue` tool and start the queue driver; `/goal-queue:goal` /
`/goal-queue:queue` guide the model accordingly.

## Design notes

- **Split from `goal-mode`**: the regular self-verified goal loop (`goal` tool, `Op::EnterGoalMode` / `Op::ExitGoalMode`, and `GoalController` end-of-turn continuation) lives in the default-ON bundled `goal-mode` plugin. `goal-queue` remains off by default and gates only the `queue` tool + FIFO queue driver (disabled in `Pure` profile as well).
- **Event-driven completion**: the driver subscribes to the thread event stream, and on receiving `TurnComplete` settles the current active task (`Success` → done, otherwise failed with a note) and immediately tries to dequeue the next one.
