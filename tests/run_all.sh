#!/usr/bin/env bash
# tests/run_all.sh —— 全量测试入口:能力覆盖层 + Rust 侧 + SDK 和原生 Python 绑定。
#
# 用法:
#   ./tests/run_all.sh            # 全部
#   ./tests/run_all.sh functional # 功能覆盖(能力层 + Rust 参数面 + 双 SDK + 原生 Python)
#   ./tests/run_all.sh functional-layer  # 只跑能力覆盖层(Python 打真二进制)
#   ./tests/run_all.sh live       # 实模型演练层(真实模型;默认 SKIP,需 ZHUYE_LIVE=1)
#   ./tests/run_all.sh rust       # 只跑 Rust 侧
#   ./tests/run_all.sh sdk-python # 只跑 Python SDK 绑定层
#   ./tests/run_all.sh sdk-ts     # 只跑 TS SDK 绑定层
#   ./tests/run_all.sh native-python # 构建 wheel 并验证原生 Python 绑定
#   ./tests/run_all.sh eval-offline  # 评测流水线离线自检(mock provider,无费用)
#   ./tests/run_all.sh e2e-gateway  # 真实 LLM 调用路径的网关门禁(本地假 provider,零 token)
#
# `functional` 是 CI 的门禁入口:跳过 cargo test / clippy / fmt / doc
# (那部分由既有 CI job 覆盖),跑真正的功能覆盖。
#
# `live` 是**实模型演练层**:用真实模型跑同一条引擎链路,断言协议形状。
# 默认 SKIP(不发起网络请求)—— 它需要外网与免费额度,不适合当 CI 门禁。
#
# `e2e-gateway` 是**真实 LLM 调用路径的离线路径**:cli_e2e 场景套件、实模型
# 演练层、评测流水线三处都改用本地假 provider(真实 HTTP/SSE wire)跑一遍
# —— 零 token、零外网,可当 CI 门禁,与真模型模式互为补充。
#
# `ZHUYE_FUNCTIONAL_DELEGATED` 列出 `functional` 中由 CI 的其它 job 承担、本入口
# 不重复执行的环节(空格分隔),见下方 is_delegated 的说明。

set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CUSTOM_ZHUYE_BIN="${ZHUYE_BIN:-}"
source "$HERE/lib.sh"

SUITES=("functional-layer" "rust" "sdk-python" "sdk-ts" "native-python")
if [ $# -gt 0 ]; then
    SUITES=("$@")
fi

cd "$ROOT"

# `functional` 的委托环节(修复原因):examples 冒烟要单独做一次带 LTO 的 release
# 编译(CI 实测 321s),native-python 要用 maturin 做一次 debug 编译;两者与能力
# 覆盖层挤在同一台 4 核 runner 上并行时,实测能力覆盖层从 332s 拖到 494s,并出现
# 一条时序用例超时。CI 把这两步和 env 竞态压测拆成独立 job(各占一台 runner),
# 经本变量声明后,本入口跳过它们 —— 能力覆盖层保持独占 runner 的串行环境。
# 可选值:examples / env-stress(Rust 参数面内部的两步)、native-python /
# sdk-python / sdk-ts / eval(整个子套件)。
DELEGATED="${ZHUYE_FUNCTIONAL_DELEGATED:-}"
is_delegated() {
    case " $DELEGATED " in
        *" $1 "*) return 0 ;;
        *) return 1 ;;
    esac
}

# 先校验套件名,避免拼错参数时仍触发构建。
for s in "${SUITES[@]}"; do
    case "$s" in
        functional|functional-layer|live|rust|sdk-python|sdk-ts|native-python|eval-offline|e2e-gateway) ;;
        *) echo "未知套件:$s(可选:functional / functional-layer / live / rust / sdk-python / sdk-ts / native-python / eval-offline / e2e-gateway)" >&2; exit 2 ;;
    esac
done
# 委托环节名同样先校验:静默忽略会让门禁以为某环节「已由别处覆盖」而漏跑。
for part in $DELEGATED; do
    case "$part" in
        examples|env-stress|native-python|sdk-python|sdk-ts|eval) ;;
        *) echo "未知委托环节:$part(可选:examples / env-stress / native-python / sdk-python / sdk-ts / eval)" >&2; exit 2 ;;
    esac
done

# 默认产物交给 Cargo 判断是否过期,不能仅凭文件存在就测试旧代码。
# 显式指定 ZHUYE_BIN 时尊重调用者的二进制,不覆盖其产物。
NEED_ZHUYE_BIN=0
for s in "${SUITES[@]}"; do
    if [ "$s" != "native-python" ]; then
        NEED_ZHUYE_BIN=1
        break
    fi
done
if [ -z "$CUSTOM_ZHUYE_BIN" ] && [ "$NEED_ZHUYE_BIN" -eq 1 ]; then
    echo "── 构建当前源码的 release 二进制 ──"
    cargo build --release -p cli --quiet || exit 2
    for s in "${SUITES[@]}"; do
        if [ "$s" = "functional" ] || [ "$s" = "functional-layer" ] || [ "$s" = "e2e-gateway" ]; then
            cargo build --release -p kms -p computer-use -p browser -p shell -p git-tools -p memory-distill -p code-search --bins --quiet || exit 2
            cargo build -p mcp -p lsp --bins --quiet || exit 2
            break
        fi
    done
fi
export ZHUYE_BIN

OVERALL=0
for s in "${SUITES[@]}"; do
    case "$s" in
        functional)  RUNNERS=("$HERE/functional/run.sh" "$HERE/rust/run.sh" "$HERE/sdk-python/run.sh" "$HERE/sdk-ts/run.sh" "$HERE/native-python/run.sh" "$HERE/eval/run_offline.sh") ;;
        functional-layer) RUNNERS=("$HERE/functional/run.sh") ;;
        live)        RUNNERS=("$HERE/live/run.sh") ;;
        rust)        RUNNERS=("$HERE/rust/run.sh") ;;
        sdk-python)  RUNNERS=("$HERE/sdk-python/run.sh") ;;
        sdk-ts)      RUNNERS=("$HERE/sdk-ts/run.sh") ;;
        native-python) RUNNERS=("$HERE/native-python/run.sh") ;;
        eval-offline) RUNNERS=("$HERE/eval/run_offline.sh") ;;
        e2e-gateway) RUNNERS=("$HERE/e2e_gateway/run.sh") ;;
    esac
    echo
    echo "╔══════════════════════════════════════════════════╗"
    echo "  套件:$s"
    echo "╚══════════════════════════════════════════════════╝"
    for runner in "${RUNNERS[@]}"; do
        runner_name="$(basename "$(dirname "$runner")")"
        if [ "$s" = "functional" ] && is_delegated "$runner_name"; then
            echo "  ↪ $runner_name —— 已委托给 CI 的其它 job(ZHUYE_FUNCTIONAL_DELEGATED),此处不跑"
            continue
        fi
        if [ "$s" = "functional" ] && [ "$runner" = "$HERE/rust/run.sh" ]; then
            # 仅 functional 中的 Rust 参数面跳过 workspace;不污染后续套件。
            runner_env=(ZHUYE_SKIP_WORKSPACE=1)
            is_delegated examples && runner_env+=(ZHUYE_SKIP_EXAMPLES=1)
            is_delegated env-stress && runner_env+=(ZHUYE_SKIP_ENV_STRESS=1)
            env "${runner_env[@]}" bash "$runner"
            runner_rc=$?
        else
            bash "$runner"
            runner_rc=$?
        fi
        if [ "$runner_rc" -eq 0 ]; then
            echo "  ✅ $runner_name 通过"
        else
            echo "  ❌ $runner_name 失败"
            OVERALL=1
        fi
    done
done

echo
if [ "$OVERALL" -eq 0 ]; then
    echo "══════════════ 全部测试套件通过 ══════════════"
else
    echo "══════════════ 存在失败套件(见上)══════════════"
fi
exit "$OVERALL"
