#!/usr/bin/env bash
# tests/live/cli_e2e.sh —— CLI agent 端到端演练套件。
#
# ## 双轨定位:真模型在线演练 + 本地网关模型数据回放(进 CI 门禁)
#
#   1) 真模型模式(ZHUYE_LIVE=1):对接 cli_e2e.toml 配置的真实大模型推理端点,
#      验证真实模型工具决策、SSE 兼容与前缀缓存(本地人工/夜间触发)。
#   2) 网关模式(ZHUYE_E2E_GATEWAY=1):zhuye 走 100% 真实的 Provider +
#      reqwest HTTP/SSE 代码路径,对端由本地假网关回放预置的「模型响应数据」,
#      零 token、零外网 —— 纳入 CI 门禁(./tests/run_all.sh e2e-gateway)。
#
# 每个场景一个独立进程:崩溃 / 超时 / serve 异常互相隔离;每个检查项
# 折成一条 tcase(逐项独立报 ok / FAIL / skip)。
#
# ## 两种跑法
#
#   # 1) 网关模式(真实 HTTP/SSE wire + 预置模型响应数据,零 token,进 CI)
#   ZHUYE_E2E_GATEWAY=1 bash tests/live/cli_e2e.sh
#
#   # 2) 真模型模式(需要 cli_e2e.toml 里的真实端点可达)
#   ZHUYE_LIVE=1 bash tests/live/cli_e2e.sh
#
# 常用环境变量:
#   ZHUYE_E2E_TOML         —— 配置路径(默认 tests/live/cli_e2e.toml)
#   ZHUYE_E2E_BIN          —— zhuye 二进制(默认 target/debug/zhuye,缺失则构建;
#                             网关模式下默认取 target/release/zhuye,与门禁一致)
#   ZHUYE_E2E_SCENARIOS    —— 只跑指定场景(空格分隔,默认全部)
#   ZHUYE_E2E_KEEP=1       —— 保留临时目录(事件 JSONL / serve 日志)供翻查
#   ZHUYE_E2E_TIMEOUT      —— 单场景超时秒数(默认 900;网关模式默认 150)
#   ZHUYE_E2E_REAL_GUI=1   —— 开启 computer-use 真机截屏附加断言
#   ZHUYE_E2E_REAL_BROWSER=1 —— 开启 browser 本机无头浏览器 CDP 附加断言

set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$HERE/../lib.sh"

# ── 1. 模式门控(先判定是否跳过,避免默认空跑时误触发构建)──────────────────
GATEWAY="${ZHUYE_E2E_GATEWAY:-0}"
if [ "$GATEWAY" != "1" ] && [ "${ZHUYE_LIVE:-}" != "1" ]; then
    echo "  [SKIP] CLI 端到端演练套件 —— 未设 ZHUYE_LIVE=1(真模型)或 ZHUYE_E2E_GATEWAY=1(模型数据网关),默认不发网络请求"
    exit 0
fi

# ── 2. 二进制与插件产物 ────────────────────────────────────────────────────
# 网关模式是门禁模式:默认取 release 产物(与能力覆盖层、CI 构建一致),
# 缺失直接报错而不临时构建 —— 门禁不该悄悄改变被测对象。
if [ "$GATEWAY" = "1" ]; then
    BIN="${ZHUYE_E2E_BIN:-$ROOT/target/release/zhuye}"
    TIMEOUT="${ZHUYE_E2E_TIMEOUT:-150}"
else
    BIN="${ZHUYE_E2E_BIN:-$ROOT/target/debug/zhuye}"
    TIMEOUT="${ZHUYE_E2E_TIMEOUT:-900}"
fi
if [ ! -x "$BIN" ] && [ "$GATEWAY" = "1" ]; then
    echo "  [FAIL] 网关模式需要可执行二进制:$BIN(先执行 cargo build --release -p zhuye-cli)" >&2
    exit 1
fi
if [ ! -x "$BIN" ]; then
    echo "  未找到 $BIN,执行 cargo build -p zhuye-cli …"
    if ! (cd "$ROOT" && cargo build -p zhuye-cli -p zhuye-kms -p zhuye-computer-use -p zhuye-browser -p zhuye-shell -p zhuye-git-tools --bins && cargo build -p zhuye-mcp) > "$WORK/cli-e2e-build.log" 2>&1; then
        tail -30 "$WORK/cli-e2e-build.log" | sed 's/^/         │ /'
        tcase "构建 zhuye-cli 与插件二进制" false
        tfinish
        exit 1
    fi
fi
[ -x "$BIN" ] || { tcase "zhuye 二进制可执行" false; tfinish; exit 1; }

# 非门禁本地开发时若缺插件服务或 mock_mcp_server,按需补齐一次构建。
if [ "$GATEWAY" != "1" ]; then
    BIN_DIR="$(dirname "$BIN")"
    NEED_PLUGIN_BUILD=0
    for srv in zhuye-kms-server zhuye-computer-use-server zhuye-browser-server zhuye-shell-server zhuye-git-tools-server zhuye-cp-hook; do
        if [ ! -x "$BIN_DIR/$srv" ] && [ ! -x "$ROOT/target/release/$srv" ] && [ ! -x "$ROOT/target/debug/$srv" ]; then
            NEED_PLUGIN_BUILD=1
            break
        fi
    done
    if [ "$NEED_PLUGIN_BUILD" = "1" ]; then
        (cd "$ROOT" && cargo build -p zhuye-kms -p zhuye-computer-use -p zhuye-browser -p zhuye-shell -p zhuye-git-tools --bins --quiet) || exit 1
    fi
    if [ ! -x "$ROOT/target/debug/mock_mcp_server" ] && [ ! -x "$ROOT/target/release/mock_mcp_server" ]; then
        (cd "$ROOT" && cargo build -p zhuye-mcp --quiet) || exit 1
    fi
    if [ ! -x "$ROOT/target/debug/mock_lsp_server" ] && [ ! -x "$ROOT/target/release/mock_lsp_server" ]; then
        (cd "$ROOT" && cargo build -p zhuye-lsp --bin mock_lsp_server --quiet) || exit 1
    fi
fi

# ── 3. 配置加载 ────────────────────────────────────────────────────────────
TOML="${ZHUYE_E2E_TOML:-$HERE/cli_e2e.toml}"
KEEP="${ZHUYE_E2E_KEEP:-0}"

if [ "$GATEWAY" = "1" ]; then
    # 网关模式不需要真实端点:用模板配置即可(端点三件套会被本地网关覆盖)。
    TOML="${ZHUYE_E2E_TOML:-$HERE/cli_e2e.example.toml}"
fi

if [ ! -f "$TOML" ]; then
    if [ -f "$HERE/cli_e2e.example.toml" ]; then
        cp "$HERE/cli_e2e.example.toml" "$TOML"
        echo "  已从模板生成本地配置:$TOML(填写真实端点后重跑)"
    else
        echo "  [SKIP] CLI 端到端演练套件 —— 找不到测试配置 $TOML"
        exit 0
    fi
fi

# ── 4. 场景清单(来自注册表;可用 ZHUYE_E2E_SCENARIOS 过滤)──────────────────
SCENARIOS=$(python3 - "$HERE" << 'PYEOF'
import sys
sys.path.insert(0, sys.argv[1])
from cli_e2e_scenarios import SCENARIOS
print(" ".join(sorted(SCENARIOS)))
PYEOF
)
if [ -n "${ZHUYE_E2E_SCENARIOS:-}" ]; then
    SCENARIOS="$ZHUYE_E2E_SCENARIOS"
fi
if [ -z "$SCENARIOS" ]; then
    tcase "场景注册表可读" false
    tfinish
    exit 1
fi
if [ "$GATEWAY" = "1" ]; then
    echo "  模式:网关(真实 HTTP/SSE wire + 预置模型响应数据,零 token)"
else
    echo "  模式:真模型"
fi
echo "  场景:$SCENARIOS"

# ── 5. 逐场景执行(一个进程一场景:崩溃 / 超时互相隔离)────────────────────────
SUITE_WORK="$(mktemp -d /tmp/zhuye-cli-e2e-suite.XXXXXX)"
cleanup() {
    if [ "$KEEP" = "1" ]; then
        echo "  [keep] 临时目录保留:$SUITE_WORK"
    else
        rm -rf "$SUITE_WORK"
    fi
}
trap cleanup EXIT

for scenario in $SCENARIOS; do
    echo
    echo "  ── 场景:$scenario ──"
    SC_DIR="$SUITE_WORK/$scenario"
    RESULT="$SC_DIR/result.json"
    mkdir -p "$SC_DIR"

    ARGS=(--scenario "$scenario" --bin "$BIN" --work "$SC_DIR/ws-root"
          --toml "$TOML" --result "$RESULT")
    [ "$GATEWAY" = "1" ] && ARGS+=(--gateway)

    timeout "$TIMEOUT" python3 "$HERE/cli_e2e_run.py" "${ARGS[@]}" \
        > "$SC_DIR/run.out" 2> "$SC_DIR/run.err"
    rc=$?
    if [ "$rc" = "124" ]; then
        # 超时既可能是端点排队,也可能是引擎挂死 —— 都该被看见,所以判 FAIL。
        tcase "$scenario · 场景执行未超时(${TIMEOUT}s)" bash -c \
            'printf "超时 %ss:可能是端点排队/慢;也查一遍 serve 日志确认不是引擎挂死\n" "$1"; exit 1' _ "$TIMEOUT"
        tail -5 "$SC_DIR/run.err" 2>/dev/null | sed 's/^/         │ /'
        continue
    fi
    if [ "$rc" != "0" ] && [ ! -s "$RESULT" ]; then
        tcase "$scenario · 场景执行器正常产出结果" false
        tail -20 "$SC_DIR/run.err" | sed 's/^/         │ /'
        continue
    fi

    # 逐个检查项折成一条 tcase(名称带场景前缀,便于定位)。
    while IFS=$'\t' read -r status name detail; do
        [ -z "$name" ] && continue
        case "$status" in
            ok)
                tcase "$scenario · $name" true
                ;;
            FAIL)
                tcase "$scenario · $name" bash -c 'printf "%s\n" "$1"; exit 1' _ "$detail"
                ;;
            *)
                echo "  [skip] $scenario · $name —— $detail"
                ;;
        esac
    done < <(python3 - "$RESULT" << 'PYEOF'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as f:
    result = json.load(f)
for item in result.get("checks", []):
    status = item.get("status")
    tag = "ok" if status == "pass" else ("FAIL" if status == "fail" else "SKIP")
    detail = (item.get("detail") or "").replace("\n", " ⏎ ")
    print(f"{tag}\t{item.get('name')}\t{detail}")
PYEOF
    )
done

echo
echo "  结果 JSON 目录:$SUITE_WORK"
tfinish
