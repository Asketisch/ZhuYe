# OS 沙箱、路径守卫与审批管线

本参考描述命令语义分类、声明式工具风险、路径沙箱、人工审批以及 macOS Seatbelt / Linux Landlock+seccomp / Windows AppContainer 隔离的跨模块边界。

## 职责与源码事实源

| 环节 | 核心职责与不变式 | 源码 |
|---|---|---|
| 命令语义单一事实源 | `CommandSemantics`、`classify_command` / `classify_shell_access`（`hooks` 与 `tools` 共用） | [`command_semantics.rs`](../../crates/resources/permissions/src/command_semantics.rs) |
| 路径沙箱与写根审批 | `resolve_writable_path_with_approval`（允许根 + `.git`/`.agents`/`.aws` + `PROTECTED_ZHUYE_CHILDREN`） | [`sandbox.rs`](../../crates/abilities/tools/src/sandbox.rs) |
| 授权与夹紧管线 | `ToolAuthorizer`、`FloorEnforcingTool` 与 `dispatch_post_tool_hooks` / `forward_emitted_hook_events` | [`authorizer.rs`](../../crates/abilities/tools/src/approval/authorizer.rs) |
| 审批门路由 | `ApprovalGate`、`ask_tool_forced`（never-auto）与 `ApproveEdited` 改参重验 | [`gate.rs`](../../crates/abilities/tools/src/approval/gate.rs) |
| 询问档与外部 Hook | `classify_ask_mode_tool`（Prompt 档共享判定）与 `ShellHook` fail-closed | [`ask_mode.rs`](../../crates/abilities/hooks/src/builtins/ask_mode.rs)、[`shell.rs`](../../crates/abilities/hooks/src/shell.rs) |
| 进程组回收 | `GroupedChild` 取消/超时/丢弃时先杀 Unix 独立进程组再回收子进程 | [`child_process.rs`](../../crates/abilities/tools/src/execution/child_process.rs) |
| OS 沙箱（Unix） | Seatbelt / Landlock ABI v3 + seccomp；只要启用沙箱，安装失败严禁裸执行 | [`os_sandbox.rs`](../../crates/resources/sandbox/src/os_sandbox.rs) |
| OS 沙箱（Linux 网络） | `network_filter` 与空目录跳过逻辑（强制检查 workspace 与 `/dev/null`） | [`network_filter.rs`](../../crates/resources/sandbox/src/network_filter.rs) |
| OS 沙箱（Windows） | `windows_ffi` + `windows_acl` 实现按工作区隔离的 AppContainer Profile、句柄式 ACL（防重解析点/跨进程锁/NULL DACL 拒绝/含 `DELETE` 不含 `FILE_DELETE_CHILD`）、`PROC_THREAD_ATTRIBUTE_JOB_LIST` 原子入 Job 与 `run_windows_cmd_captured`，已接通前/后台 bash、`goal-verifier` 与 `GroupedChild`（strict 下失败关闭） | [`windows_ffi.rs`](../../crates/resources/sandbox/src/windows_ffi.rs)、[`windows_acl.rs`](../../crates/resources/sandbox/src/windows_acl.rs) |
| 会话安全与密钥审计 | `apply_permission_layers` / `apply_sandbox_config`、`resolve_secret_reference` 记账 | [`config_map.rs`](../../crates/runtime/session/src/config_map.rs) |

## 主运行路径

- **工具授权与执行**：`ToolExecutionQueue` 按输入顺序切分连续并发安全区间，对非安全工具加串行屏障；先经 `ToolAuthorizer` 合并声明式 `risk_level` / `action_permission_in_mode`、权限规则与 `PreToolUse` hook，命中 `ApproveEdited` 时重写参数并**重跑**沙箱/安全校验。
- **前后台 Bash 同源**：前台 `bash` 与 [`background_tasks.rs`](../../crates/runtime/core/src/background_tasks.rs) 后台 bash 复用同一份 OS 沙箱策略、`network_allowlist` / `strict_network` / `EgressProxyHandle` 协作式本机回环代理与 `GroupedChild` 进程组管理。
- **跨进程壳钩子隔离**：[`shell.rs`](../../crates/abilities/hooks/src/shell.rs) 剥离敏感环境变量，路径式可执行直接拉起，命令串在 Unix 走 `sh -c`、Windows 按 `PATH` 存在 `sh` 时沿用否则回退 `%ComSpec% /D /S /C`；外部 hook JSON 返回未知 `action`/`decision`/`type` 时统一 fail-closed 拒绝（`Deny`），空输出与 shell 非 JSON 信息性输出保持 `Allow`。

## 硬约束与故障语义

- **失败即未知（fail-closed）**：权限/沙箱配置读取失败不得退回「允许」；OS 沙箱启用后若初始化失败，绝不回退裸执行（`unopenable_workspace` 等真失败场景必拒）。
- **子代理沙箱不随父权限扩大**：`ToolContext.subagent_scope == true` 时越界写一律 `PathEscape` 硬拒，不进入 `ask_tool_forced` 询问门。
- **完全访问（FullAccess）不绕过显式 `.git` 保护与子代理隔离**：仅当 `!subagent_scope`、`allow_git_write != Some(false)`（未开启 `[sandbox].protect_git = true`）且同时下发 `ApprovalPolicy::FullAccess` + `SandboxPolicy::FullAccess`（`os_sandbox = Some(false)`）时，前后台 bash 方可跳过 `UntrustedGate` 并透传 `zhuye_sandbox::collect_full_access_env` 环境变量。
- **密钥访问必留脱敏审计**：[`security.rs`](../../crates/runtime/session/src/security.rs) 的 `try_open_session_audit_log` 在持久化会话（`exec`/`serve` 与 `rollout_enabled=true` 的 `Builder`）打开审计目录失败时直接 fail-closed 拒启；解析 `secret://` 引用经 `AuditLog` 记录指纹，严禁将明文写进日志或诊断错误。

## 验证命令

```bash
cargo test -p permissions -p sandbox -p tools -p hooks
```
