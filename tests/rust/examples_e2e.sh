#!/usr/bin/env bash
# tests/rust/examples_e2e.sh —— 库门面(zhuye crate)examples 冒烟。
#
# 全部以 ZHUYE_MODEL=mock 离线运行,断言退出码 0 + 关键输出:
#   headless_run     —— 最小单轮(headless 入门)
#   custom_tool      —— 自定义工具注册
#   multi_turn       —— 多轮对话
#   custom_provider  —— 自定义 provider 接入
#   hook_listener    —— ToolExec hook 拦截
#   discussion_demo  —— discussion 编排(lib API 路径)
#
# 用法:由 tests/rust/run.sh source;也可独立执行。

source "$(dirname "${BASH_SOURCE[0]}")/../lib.sh"

EX_BIN_DIR="$ROOT/target/release/examples"

# 每个示例的运行上限(秒)与构建上限(秒)。
#
# 修复原因/依据:示例内的 mock 模型是**确定性重放**的 —— hook_listener 的 mock
# 每轮都请求同一个被拒命令,而迭代上限默认无上限(max_iterations = 0)时引擎会
# 无限重试;custom_tool / multi_turn 写死 openai provider,离线环境只注册
# mock 池 → 请求无凭据,事件流永不收尾。两者都会让本脚本无限期挂住,
# 曾把 CI 的 examples smoke 作业占满 4 小时 17 分(run 52690397798 /
# job 163065534487)。示例必须自带超时:超时即失败并快速退出,不得空占 runner。
EXAMPLE_TIMEOUT_SECS=120
BUILD_TIMEOUT_SECS=1800

# run_example <名称> <stdout 文件> <stderr 文件> <命令...>
# 以 EXAMPLE_TIMEOUT_SECS 为上限执行示例;超时(124)单独报「超时」,
# 便于一眼区分「示例失败」与「示例死循环」。
run_example() {
    local label="$1" out_file="$2" err_file="$3"
    shift 3
    local rc=0
    run_with_timeout "$EXAMPLE_TIMEOUT_SECS" "$@" > "$out_file" 2> "$err_file" || rc=$?
    if [ "$rc" -eq 124 ]; then
        tcase "example $label 在 ${EXAMPLE_TIMEOUT_SECS}s 内结束(超时疑似死循环)" false
        return 1
    fi
    tcase "example $label 退出 0" test "$rc" -eq 0
}

examples_e2e() {
    # 隔离 HOME 前保存工具链目录,避免 rustup 在临时 HOME 重新下载工具链。
    local build_rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
    local build_cargo_home="${CARGO_HOME:-$HOME/.cargo}"
    make_isolated_env
    trap cleanup_isolated_env RETURN
    # examples 走与 exec 相同的 env 兜底:mock provider 离线注册;
    # 部分 example 自带「必须显式给 key」的前置检查(不认 ZHUYE_MODEL),
    # 补一个 dummy OPENAI_API_KEY 让 precheck 通过,实际仍走 mock。
    export ZHUYE_MODEL=mock
    export OPENAI_API_KEY="${OPENAI_API_KEY:-e2e-dummy-key}"

    # 交给 Cargo 判断产物是否过期,避免源码变化后复用旧 examples。
    #
    # 必须在 **仓库根** 执行:rustup 选 toolchain 的顺序是
    # `+toolchain` 参数 → RUSTUP_TOOLCHAIN 环境变量 → 当前目录及祖先
    # 目录里的 rust-toolchain.toml → 默认 toolchain。make_isolated_env
    # 已把 cwd 切到仓库外的临时目录,那里既没有 rust-toolchain.toml,
    # CI runner(GHA ubuntu)也没配默认 toolchain → cargo 直接报
    # "rustup could not choose a version of cargo to run"。
    # 回到仓库根构建,rust-toolchain.toml 生效。
    # 构建也带上限:release + LTO 实测约 321s,超过 30 分钟即视为卡死
    # (构建卡死同样会占住 runner)。
    if ! (cd "$ROOT" && RUSTUP_HOME="$build_rustup_home" CARGO_HOME="$build_cargo_home" \
          run_with_timeout "$BUILD_TIMEOUT_SECS" cargo build --release -p facade --examples --quiet); then
        tcase "examples 构建成功" false
        return 1
    fi

    # headless_run 需要 prompt 参数
    run_example headless_run ex1.out ex1.err "$EX_BIN_DIR/headless_run" "e2e prompt"

    run_example custom_tool ex2.out ex2.err "$EX_BIN_DIR/custom_tool"

    run_example multi_turn ex3.out ex3.err "$EX_BIN_DIR/multi_turn"
    tcase "example multi_turn 打印两轮 USER" sh -c "grep -q 'USER 1' ex3.out && grep -q 'USER 2' ex3.out"

    run_example custom_provider ex4.out ex4.err "$EX_BIN_DIR/custom_provider"
    tcase "example custom_provider mock 回复" grep -q "Hello from mock LLM" ex4.out

    run_example hook_listener ex5.out ex5.err "$EX_BIN_DIR/hook_listener"
    tcase "example hook_listener 打印 hook 拦截" grep -q "Denied by hook" ex5.out

    run_example discussion_demo ex6.out ex6.err "$EX_BIN_DIR/discussion_demo"
    tcase "example discussion_demo 打印 started" grep -q "started" ex6.out
}

# ── 执行入口 ──────────────────────────────────────────────────────────────
examples_e2e

tfinish "examples_e2e.sh" || exit 1
exit 0
