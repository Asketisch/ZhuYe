#!/usr/bin/env bash
# tests/e2e_gateway/run.sh —— 真实 LLM 调用路径的离线门禁(零 token)。
#
# ## 定位:「真调用 LLM 的脚本」也能零成本进 CI
#
# 仓库里真正向模型发请求的有三处:
#   - tests/live/cli_e2e.sh  —— CLI agent 全量端到端场景套件(87 场景);
#   - tests/live/           —— 实模型演练层 pytest(16 条);
#   - tests/eval/run.py     —— 质量评测流水线(18 个固定用例 × 2 侧)。
#
# 它们原本都要真模型:要么依赖外网与免费额度(实模型层),要么要凭据
# (评测)。本套件给三者都接上**本地假 provider 后端**(
# tests/functional/gateway.py 的 ScriptedGateway)—— 模型调用走完整的
# HTTP + SSE wire(reqwest / 流解析 / usage 采集 / 缓存分段),但零 token、
# 零外网、可进 CI 门禁。
#
# 三种模式的分工:
#
#   | 模式            | 模型来源            | wire    | usage 缓存分段 | 覆盖 |
#   |-----------------|---------------------|---------|----------------|------|
#   | mock(进程内)    | MockClient          | 无      | 恒 0          | 引擎状态机 |
#   | 网关(本套件)    | ScriptedGateway     | 真 HTTP | 可配置        | 状态机 + wire + 缓存 |
#   | 真模型          | 真实 provider       | 真 HTTP | 取决于上游    | 上游真实行为 |
#
# 网关模式额外覆盖了 mock 模式碰不到的面:真实 HTTP/SSE 线缆、usage 采集
# 与缓存分段上报、压缩摘要路径(摘要调用由 router 单独应答)、限流故障转移。
#
# 跑法:
#   ./tests/run_all.sh e2e-gateway          # CI 门禁入口
#   bash tests/e2e_gateway/run.sh           # 同上
#
# 环境变量:
#   ZHUYE_BIN              —— 被测二进制(默认 target/release/zhuye)
#   ZHUYE_E2E_TIMEOUT      —— 单场景超时秒数(默认 150)
#   ZHUYE_E2E_KEEP=1       —— 保留临时目录供翻查
#   ZHUYE_E2E_SCENARIOS    —— 只跑指定 cli_e2e 场景(空格分隔)

set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$HERE/../lib.sh"

cd "$ROOT"

RC=0

echo "── 真实 LLM 调用路径 · 网关门禁(本地假 provider,真实 HTTP/SSE,零 token)──"

# ── 0. 产物 ────────────────────────────────────────────────────────────────
# 网关模式是门禁:用 release 产物(与能力覆盖层、CI 构建一致),缺失直接
# 失败而不临时构建 —— 门禁不该悄悄改变被测对象。
if [ -z "${ZHUYE_BIN:-}" ]; then
    BIN="$ROOT/target/release/zhuye"
    if [ ! -x "$BIN" ]; then
        echo "  [FAIL] 缺少 release 二进制:$BIN(先执行 cargo build --release -p zhuye-cli)" >&2
        exit 1
    fi
    export ZHUYE_BIN="$BIN"
fi

# 评测流水线的评分器与集成插件二进制(网关门禁包含一等插件与 MCP 场景,缺产物直接失败)。
BIN_DIR="$(dirname "$ZHUYE_BIN")"
for srv in zhuye-kms-server zhuye-computer-use-server zhuye-browser-server zhuye-shell-server zhuye-git-tools-server zhuye-cp-hook; do
    if [ ! -x "$BIN_DIR/$srv" ]; then
        echo "  [FAIL] 缺少插件服务二进制:$BIN_DIR/$srv(先执行 cargo build --release -p zhuye-kms -p zhuye-computer-use -p zhuye-browser -p zhuye-shell -p zhuye-git-tools --bins)" >&2
        exit 1
    fi
done
if [ ! -x "$ROOT/target/debug/mock_mcp_server" ] && [ ! -x "$BIN_DIR/mock_mcp_server" ]; then
    echo "  [BUILD] 构建 mock_mcp_server …"
    cargo build --manifest-path "$ROOT/Cargo.toml" -p zhuye-mcp --quiet || exit 2
fi
if [ ! -x "$ROOT/target/debug/mock_lsp_server" ] && [ ! -x "$BIN_DIR/mock_lsp_server" ]; then
    echo "  [BUILD] 构建 mock_lsp_server …"
    cargo build --manifest-path "$ROOT/Cargo.toml" -p zhuye-lsp --bin mock_lsp_server --quiet || exit 2
fi
SCORER="$ROOT/target/debug/zhuye-eval-score"
if [ ! -x "$SCORER" ]; then
    echo "  [BUILD] 构建 zhuye-eval-score …"
    cargo build --manifest-path "$ROOT/Cargo.toml" -p zhuye-eval --bin zhuye-eval-score --quiet || exit 2
fi

# ── 1. CLI agent 端到端演练(87 场景,真实 wire)───────────────────────────
echo
echo "  [1/3] cli_e2e 场景套件(网关后端)"
if ZHUYE_E2E_GATEWAY=1 bash "$HERE/../live/cli_e2e.sh"; then
    echo "  ✅ cli_e2e 网关模式通过"
else
    echo "  ❌ cli_e2e 网关模式失败"
    RC=1
fi

# ── 2. 实模型演练层 pytest(16 条协议形状断言)─────────────────────────────
echo
echo "  [2/3] 实模型演练层(网关后端)"
if HOME="$(mktemp -d)" ZHUYE_LIVE=1 ZHUYE_LIVE_GATEWAY=1 ZHUYE_BIN="$ZHUYE_BIN" \
    python3 -m pytest "$HERE/../live" -v --tb=short -p no:cacheprovider; then
    echo "  ✅ 实模型演练层网关模式通过"
else
    echo "  ❌ 实模型演练层网关模式失败"
    RC=1
fi

# ── 3. 评测流水线自检(18 个固定用例 × 2 侧)──────────────────────────────
echo
echo "  [3/3] 评测流水线(网关后端)"
OUT="$(mktemp -d "${TMPDIR:-/tmp}/zhuye-eval-gateway.XXXXXX")"
if python3 "$HERE/../eval/run.py" \
    --candidate "$ZHUYE_BIN" --baseline "$ZHUYE_BIN" \
    --model gateway --base-url http://127.0.0.1:0 \
    --scorer "$SCORER" --output "$OUT" \
    --repetitions 1 --gateway --mode observe; then
    python3 - "$OUT/report.json" <<'PY'
import json, sys
report = json.load(open(sys.argv[1], encoding="utf-8"))
if not report.get("gateway_self_check"):
    raise SystemExit("报告缺少 gateway_self_check 标记")
for role in ("baseline", "candidate"):
    results = report["versions"][role]["results"]
    passed = sum(1 for r in results if r["status"] == "pass")
    infra = sum(1 for r in results if r["status"] == "infra_error")
    print(f"  {role}: {passed}/{len(results)} 通过,基础设施错误 {infra}")
    failed = [r["name"] for r in results if r["status"] != "pass"]
    if failed:
        raise SystemExit(f"{role} 网关自检未全绿:{failed}")
print("  评测流水线网关自检通过(沙箱 / 验收 / 评分 / 门禁全链路)")
PY
    if [ $? -ne 0 ]; then
        RC=1
    fi
else
    RC=1
fi
rm -rf "$OUT"

echo
if [ "$RC" -eq 0 ]; then
    echo "══════════════ 网关门禁通过(零 token)══════════════"
else
    echo "══════════════ 网关门禁存在失败 ══════════════"
fi
exit "$RC"
