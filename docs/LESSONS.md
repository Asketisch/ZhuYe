<!-- reviewed-through: 9b4379b (2026-12-23 23:19 +0800) -->
# 工程错题本（Lessons Learned）

修改代码前先核对本文件与 [code-standards.md](code-standards.md)：记录已发生过的真实回归、返工簇与 CI 红灯根因。
每条必须绑定真实 commit / 事故证据与防呆验证动作；同类规则在 **≥ 3 个不同日期** 复现即晋升至 [code-standards.md](code-standards.md) 并收拢至 [已晋升至永久规范](#已晋升至永久规范)，能机器判定的优先下沉为自动化守卫测试。

## 构建、CI 与测试探针同步

**重构测试布局或 release 归档命名时，同步更新 `.github/workflows/` 过滤器与匹配模式。**
- 证据：`dc8c38b`（2026-12-12，nightly 下载发布基线仅按前缀匹配误取独立插件包）、`2256a31`（2026-12-14，集成测试并入 `tests/it` 后 `ci.yml` nightly 过滤参数含空格未加引号触发 YAML 解析错误致零 job 启动）。
- 检查动作：改动 `tests/`、`plugins/` 打包命名或 `scripts/` 后，执行 YAML 校验并核对 `.github/workflows/ci.yml` 与 `release*.yml` 中的 `--exact`/模块过滤与包名通配符。
- L2 守卫：`tests/test_workflow_guards.py`（ci.yml `runner-tests`）——workflow 必须可被 YAML 解析（语法错 = 零 job 静默跳过）、`paths*` 静态前缀指向真实路径、所有 `cargo -p` 包名与 `cargo test --test <目标> <过滤器>` 解析到真实测试（过滤器匹配零测试时 cargo 退出码为 0）、运行时归档 `--pattern` 不命中 `zhuye-plugin-*`。
- Seen 2× (2026-12-12, 2026-12-14).


**依赖裁剪或跨平台 `#[cfg]` 改动须核对各平台编译路径与 Clippy。**
- 证据：`0b4f36d`（2026-12-14，run 49243086420）删 shell 的 tracing 边，但 Job Object 降级日志仅在 `#[cfg(windows)]` 内引用——Unix/macOS 全绿、Windows release 腿 E0433；`49243086474`（2026-12-14）zhuye-win32-arm64 从未建包故 OIDC 首发 PUT 404，手动首发又撞 npm 垃圾检测 403；`454cc765`（2026-12-17）`secrets::provider::is_executable_file` 因 Unix 早退守卫在 Windows `#[cfg(not(unix))]` 退化为 `return true` 触发 `clippy::needless_bool` 致 Windows CI 报红。
- 检查动作：裁剪依赖或修改含平台 `#[cfg]` 分支后跑 `cargo check --target x86_64-pc-windows-gnu -p <crate>` 或全 workspace，并核查 `#[cfg(not(unix))]` / `#[cfg(windows)]` 分支是否存在 `needless_bool` 等平台专属 Clippy 告警；平台门控 crate 引用由 `tests/test_cross_platform_guards.py::test_windows_gated_crate_refs_have_dep_edges` L2 守卫拦截。
- Seen 2× (2026-12-14, 2026-12-17).

**e2e 时序竞态在快机假绿、慢机必红时,须下沉确定性单测而非放宽断言。**
- 证据：`49243085923`（2026-12-14）e2e-gateway 的 steer 两项在 CI FAIL——转向消息在 `tool_call_begin` 后入队错过 step 注入点，`check_stop` 直接收尾丢消息；本地快机 step 回环赶上注入恒绿。
- 检查动作:同类场景的修复须以队列预置的确定性单测锁定(pending_steering_at_stop_is_harvested_and_turn_continues),并做禁用修复必红的反向验证;不得以加 sleep 或放宽断言代替。
- Seen 1× (2026-12-14).

**托管 macOS runner 排队满 15 分钟会被平台直接取消,已拿到 runner 的腿也可能中途失联;两类平台事件都不会自动重试。**
- 证据：run `50179777848`（2026-12-17）`release-sdks` 演练的 `binaries(darwin-arm64)` 排队 900s 后以 `cancelled` 收场 —— 无 step、无 `runner_id`(压根没拿到 runner),不是编译或测试失败。同夜 `release` 演练的 `build(macos-arm64)` 排队 910s 险过,另一次演练 `binaries(darwin-x64)` 排队 619s。根因是平台 macOS 池供给紧张,而两条演练的 cron(19:00 / 19:20 UTC)被平台一起延后到同一时段(22:37 / 23:06),macOS 腿同时抢 runner。
- 新变体：run `50402539189`（2026-12-19）`release` 演练的 `build(macos-arm64)` **已拿到 runner**(`runner_name` 在册),「Build + package」一腿悬停 ~52 分钟(各腿历史 4~14 分钟;同 run 的 `macos-x86_64` 腿在同一 macos-15 镜像上 12 分钟完成)后,平台以「hosted runner lost communication with the server」收场且日志随 runner 一并丢失无从定位卡点 —— 同一提交其余 5 平台全绿,与代码无关。
- 新变体（自动重跑漏筛）：run `51202380512`（2026-12-22 `release-sdks` 定时演练）的 `binaries(darwin-x64)` 排队满 15 分钟以 `cancelled` 收场（`runner_id: 0`、`steps: []`），整条 run 结论为 `failure`，但 `release-retry.yml`（run `51206785387`）仅筛 `.conclusion == "failure"`，误报「未发现失败 job,无需重跑」并静默放过；同夜 `CI`（run `51239660554`）的 `cargo test (macos-latest)` 亦因同样容量告警（`runner_id: 0`、`steps: []`）被平台取消。
- 检查动作:改动发版 workflow 的矩阵 / 调度时,先核对同一时段还有哪些 workflow 也要 macOS runner,并让演练类 workflow **共用同一个仓库级 concurrency group**(跨 workflow 同名即互斥,GitHub 的并发队列按仓库级 group 生效);遇到 `cancelled` 且无 `runner_id` 的 job,或 `failure` 且注解为 runner 失联/容量告警的 job,按平台事件处理(重跑 + 查并发争抢),不要当代码缺陷排查;job 需显式 `timeout-minutes` 截断悬停腿(平台默认 360 分钟)。
- 已落地:`release.yml` 与 `release-sdks.yml` 的演练共用 group `dryrun-release-slot`(tag 发版各自独立),串行后 release-sdks 还能命中 release.yml 落下的 `release-cli` 共享缓存;`release.yml` build/release job 加 `timeout-minutes`;`release-retry.yml`(workflow_run 监听两条发版流水线,失败面——含 `runner_id` 为 0/null 且无 step 的 `cancelled` 排队超时腿——全部是打包矩阵腿且 run_attempt < 3 时自动 `rerun-failed-jobs`,守卫与确定性校验失败不重跑)。
- Seen 3× (2026-12-17, 2026-12-19, 2026-12-22).

**新增 runner-tests 模块必须同轮同步三处清单：ci.yml、release_preflight.sh、docker_ci.sh（Twin Guard 只在本地门禁跑，CI 不覆盖）。**
- 证据：`9f3409f0`（2026-12-18）下沉插件路径守卫时把 `tests.test_plugin_path_guards` 加进了 ci.yml 的 `python -m unittest` runner 行,但 `release_preflight.sh` 与 `docker_ci.sh` 两份本地门禁清单均漏加。ci.yml 的 runner-tests **不含** Twin Guard(`tests.test_verify_scripts`)自身,远端 CI 全绿掩盖了漂移;2026-12-19 发版跑 preflight 第 2/4 步时守卫才以「release_preflight.sh 缺少 runner-tests 模块: tests.test_plugin_path_guards」连红拦下。
- 检查动作:改 ci.yml 的 runner 行时,同一提交内同步 preflight 与 docker_ci 两份清单;验证本地门禁不能只看 CI 绿灯,发版前必跑 `release_preflight.sh`(至少 `--fast`,runner-tests 属标准档)。
- Seen 1× (2026-12-19).

**macOS 沙箱 profile 裸 deny 读 HOME 时,必须逐跳放行解释器符号链接执行链（别名目录不展开也要放行）。**
- 证据:2026-12-19 发版 preflight 中 `tests.test_eval_quality` 的真实进程沙箱冒烟在本机恒报 `infra_error`(sandbox-exec exit 71):`tests/eval/run.py` 的 profile 裸 `deny file-read* $HOME`,而 uv 管理的解释器装在 `~/.local`,项目 `.venv/bin/python` 又经**未展开的别名链接**(`cpython-312` → `cpython-3.12.14`)指向基础解释器 —— 仅放行 resolve() 后的真实前缀覆盖不到别名路径,execvp 仍 EPERM。CI 的解释器在 `/usr/local/bin`、`/opt/homebrew`(HOME 外)从不触发。
- 检查动作:改动 seatbelt/bwrap profile 的路径 deny/allow 时,先确认本机解释器安装布局(uv/venv/pyenv 均可能落 HOME 内);放行规则置于 HOME deny 之后(Seatbelt 后匹配优先),沿 `sys.executable` 符号链接逐跳收集前缀,并保留「模型代码不能读宿主 HOME」探针(读仓库内非解释器文件)验证 deny 语义未放宽。
- Seen 1× (2026-12-19).

**沙箱越权探针不得落在后端有意放行的临时区；"禁区"选点前逐后端核对 allow 面，spawn 成功时须断言任务 Failed。**
- 证据：`b2d28a51` 后 run `51396543449`（2026-12-24）`cargo test (macos-latest)` 连红：`background_bash_enforces_untrusted_gate_when_os_sandbox_disabled` 把「工作区外」探针放在 `tempfile::tempdir()`，而 macOS 系统临时目录位于 `/var/folders`（vnode 解析 `/private/var/folders`），Seatbelt profile 有意放行该临时区（沙箱进程依赖临时文件工作）→ 探针被合法写穿、断言失败；Linux Landlock 全拒、Windows gate 直接 Reject 才侥幸双绿。本机 sandbox-exec 最小探针实证：同 profile 形态下临时区 `TEMP-WRITE-OK`、`$HOME` 写 `Operation not permitted`。
- 检查动作：写沙箱越权探针时，「禁区」选点必须逐后端核对放行面（Seatbelt：workspace + writable_dirs + `/private/var/folders`、`/private/tmp`、`/private/var/tmp` + `.zhuye` 树 + `/dev/null`；Landlock：workspace + writable_dirs；Windows 无已接入后端 gate Reject），统一选 `$HOME` 下唯一路径；gate ForceSandbox 生效（spawn 成功）时必须补一条「任务状态 == Failed」断言，防止「命令根本没启动也算通过」的假绿（破坏验证实证：origin 误标 UserAuthored 裸跑时该断言以 `Completed vs Failed` 精准转红）。
- Seen 1× (2026-12-24).

## 模型路由、配额耗尽与冷却粒度

**配额耗尽启发式判定、冷却粒度与路由插件策略须避免误判、漏冷与覆写用户显式选择。**
- 证据：`6fa825c6`（2026-12-23，桌面端排查自动切模乱切问题）定位到四类上游缺陷：`billing/exhaustion.rs` `FUZZY_WORDS` 含裸词 `"insufficient"`，把 403 `insufficient permissions`/`scope` 与 400 `insufficient context` 误判为 1h 钱包耗尽；`model_call/mod.rs` 对钱包级耗尽仅冷却 `(provider, label, model_id)`，导致同钱包其余模型漏冷且 `drained_groups()` 失真；`model-routing/hook.rs` 在 `[active].credential` 显式钉住时仍覆写/清空 `preferred`，且 `complexity` 路由未校验目标池可用性；`model-routing/lib.rs` 随会话重绑重复启动 `smart_switch_polling` 并用 `interval()` 在 `t=0` 立即广播首帧 `GroupDrained`，且 `config.rs` 未走 `bundled_plugin_enabled_with_profile`。
- 检查动作：修改 `exhaustion.rs` 模糊词表时限定为明确计费短语（如 `"insufficient funds"` / `"insufficient credit"` / `"insufficient credits"`）并验证权限/上下文报错不误触发；修改 `CooldownMark` 冷却逻辑时区分 `ExhaustionKind::Wallet`（整凭据冷却）与 5xx/Overloaded/单模型错误（单模型冷却）；修改 `model-routing` 钩子与轮询时确认保留显式钉住凭据、`complexity` 目标经 `reg.next_for(routed, &[])` 校验，并用 `interval_at(Instant::now() + period, period)` 配合 `MissedTickBehavior::Skip` 避免 `t=0` 重复广播；判定内置插件开关统一使用 `bundled_plugin_enabled_with_profile`。
- 守卫测试：`zhuye_llm::billing::exhaustion::tests::non_billing_insufficient_does_not_trigger_exhaustion`、`zhuye_model_routing::hook::tests::pinned_credential_is_not_overwritten_and_complexity_skips_unhealthy_target`。
- Seen 1× (2026-12-23).

## 已晋升至永久规范

- **放宽或重定义生产契约/触发条件时，同轮排查以旧行为为断言的测试探针**（2026-12-13, 2026-12-14, 2026-12-18）：`109d5fa`（`41fb600` 使 `prepare_paths` 按设计跳过不存在的额外可写目录后，3 处仍以「缺失可写根」作为沙箱无法建立探针的测试在 Linux CI 连续报红）；`cac2495` 后 run `49257199016`（check_stop 收割转向并续跑多耗一轮模型请求，使 D2 反序 steer 用例的固定脚本步数错位）；`ef496a76`（2026-12-17）把 `plugin install-release --repo` 改为可选（默认 `Asketisch/ZhuYe-Plugins`）后，`tests/rust/cli_core.sh` 仍保留「缺 --repo 报参数错误 exit 2」的旧契约断言——该探针不再可能命中且会**真连 api.github.com**（CI 不隔离网络），2026-12-18 改为 `--api-base` 指向不可达地址的离线探针；`c3972f9e`（2026-12-18）把独立插件夹具从仓库根 `plugins/` 迁到 `tests/fixtures/plugins/`，`test_v110.py` 的同名助手改了、`test_goal_queue.py` 的**孪生副本漏改**，仍指向已不存在的 `plugins/goal-queue` → `plugin install` 因目录缺失失败，3 个用例在 run `50280235554` 连红（与平台无关，Linux 必红）。已下沉 L2 守卫 `tests/test_plugin_path_guards.py`（仓库根 `plugins/` 死路径拦截 + 被引用夹具目录存在性，守卫自身以历史坏样例自证检出能力）。晋升至 [code-standards.md](code-standards.md#测试纪律)。
- **跨平台假设不得泄漏进生产代码与测试**（2026-11-30, 2026-12-03, 2026-12-10, 2026-12-11, 2026-12-13, 2026-12-15）：`9d7def3`、`95307a8`、`f7b4861`、`3d52376`、`4994c67`、`bb11837`、`4145a38`（run 49583123712，Windows/Linux CI 双绿假象的新变体：`#[cfg]` 编译期引用边已有 L2 守卫拦截，但 `cfg!(target_os)` **运行时策略分叉**泄漏进跨平台测试断言拦不到 —— `4145a38` 的 `windows_backend_strict_mode_fails_closed_until_spawn_path_wired` 无条件断言「非 strict 降级放行」，与 `enforce_or_fail` 的 Linux 平台策略（非 strict 也要求沙箱可用）冲突，macOS/Windows 腿全绿而 Linux 腿连红两轮）。对生产平台策略差异的断言必须写成 `assert_eq!(结论, cfg!(target_os = …))` 同口径分叉（参照 `enforce_or_fail_non_strict_respects_platform_policy`）。已晋升至 [code-standards.md](code-standards.md#跨平台与编译门禁)。
- **保持 Prompt 前缀缓存稳定与动态提醒尾注隔离**（2026-12-02, 2026-12-09, 2026-12-13）：`d79b2d8`、`0bfcc2e`、`bb48931`、`e1dcba5`（Twin Guard：`dynamic_reminder_preserves_frozen_prefix_*`、`test_v1x_恢复会话不重复落盘prompt_snapshot`）。已晋升至 [code-standards.md](code-standards.md#项目特定规则与守卫)。
- **多入口（`build` / `build_async` / `exec` / `reload` / `subagent`）共享唯一装配源并保留策略覆盖层**（2026-12-07, 2026-12-09, 2026-12-11, 2026-12-13）：`2ab9ff2`、`6933840`、`c4fee41`、`8a77f40`、`41fb600`（Twin Guard：`default_runtime_plugins_mount_all_capabilities_and_support_hot_disable`）。已晋升至 [code-standards.md](code-standards.md#项目特定规则与守卫)。
- **测试隔离进程竞态、使用宽裕超时并等待异步落盘后再断言**（2026-12-03, 2026-12-08, 2026-12-10, 2026-12-13）：`5b91ca9`、`049b237`、`e790f44`、`6b452e1`、`4355f85`（Twin Guard：`SPAWN_LOCK` / `SANDBOX_ENV_LOCK`）。已晋升至 [code-standards.md](code-standards.md#测试纪律)。
- **严格遵守工作区 Clippy 性能纪律与合并前全量格式化**（2026-12-04, 2026-12-08, 2026-12-09, 2026-12-13）：`dd46857`、`1c4a4a7`、`f2ef87b`、`9fb6d81`、`a8c10f3`、`4994c67`。已晋升至 [code-standards.md](code-standards.md#跨平台与编译门禁)。

## 已归档 / 已接管（Retired / Superseded）

- **文档计数 / 表格 / 协议 Op 全集 / 作废措辞同步漂移**（retired 2026-12-14）：已由 `.github/workflows/docs-gate.yml` 中 `scripts/release/sync_plugin_tables.py --check`、`tests/update_coverage_count.py --check`、`scripts/release/release_sdk.sh check_docs`、`scripts/checks/check_protocol_counts.py`（`Op` / `EventMsg` 全集数的散文表述）与 `scripts/checks/check_stale_doc_phrases.py` 自动化门禁强制接管（历史凭证：`049b237`、`ae1f0ce`、`cd21df9`、`5745371`）。
