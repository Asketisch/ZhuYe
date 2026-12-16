#!/usr/bin/env bash
# scripts/release/release_preflight.sh —— 发布前本地终检门禁（仅严谨发版时执行，平时不强制）。
#
# 用法:
#   ./scripts/release/release_preflight.sh             # 标准发版终检:静态/文档/SDK/clippy/Windows 交叉 check
#   ./scripts/release/release_preflight.sh --fast      # 秒级纯静态终检:version/docs-gate/runner-tests/YAML/fmt
#   ./scripts/release/release_preflight.sh --full      # 全量深度终检:标准 + nextest + doc + functional + e2e-gateway + dist-dry
#
# 选项:
#   --require-latest       校验所有预编译插件 release_tag == "latest"（主版本发版前必选）
#   --skip-windows-check   跳过 x86_64-pc-windows-gnu 交叉 typecheck
#   --docker               追加在 Docker 容器内运行跨平台检查（Linux clippy + Windows MSVC xwin）
#   --docker-full          在 Docker 容器内运行全量门禁（含 nextest / functional / SDK / 插件）
#   --docker-arch=<arch>   指定 Docker 架构（amd64 / arm64，默认 amd64）
#   -h, --help             显示帮助

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

MODE="standard"
REQUIRE_LATEST=false
SKIP_WINDOWS_CHECK=false
DOCKER_MODE=""
DOCKER_ARCH="amd64"

for arg in "$@"; do
  case "$arg" in
    --fast) MODE="fast" ;;
    --standard) MODE="standard" ;;
    --full) MODE="full" ;;
    --require-latest) REQUIRE_LATEST=true ;;
    --skip-windows-check) SKIP_WINDOWS_CHECK=true ;;
    --docker) DOCKER_MODE="quick" ;;
    --docker-full) DOCKER_MODE="full" ;;
    --docker-arch=*) DOCKER_ARCH="${arg#--docker-arch=}" ;;
    -h|--help) sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "FAIL: 未知参数 $arg" >&2; exit 2 ;;
  esac
done

step() {
  echo
  echo "── [preflight] $* ──"
}

check_yaml_syntax() {
  if command -v actionlint >/dev/null 2>&1; then
    actionlint
    return 0
  fi
  python3 - <<'PY'
from pathlib import Path
import sys

try:
    import yaml  # type: ignore
except ImportError:
    print("提示: 未安装 actionlint 与 PyYAML，跳过 workflow YAML 语法解析（建议 brew install actionlint）")
    sys.exit(0)

for wf in sorted(Path(".github/workflows").glob("*.yml")):
    yaml.safe_load(wf.read_text(encoding="utf-8"))
print("YAML 语法解析通过（提示: 建议再装 actionlint 检查表达式语义）")
PY
}

detect_pyo3_python() {
  if [ -n "${PYO3_PYTHON:-}" ]; then
    echo "$PYO3_PYTHON"
    return 0
  fi
  if command -v python3.14 >/dev/null 2>&1; then
    command -v python3.14
    return 0
  fi
  if [ -x "$HOME/.local/bin/python3.14" ]; then
    echo "$HOME/.local/bin/python3.14"
    return 0
  fi
  command -v python3
}

# ── 1. 秒级纯静态 / 文档 / 守卫门禁（--fast / standard / --full 共用）──────────
step "1/4 插件目录 SSOT 与文档门禁 (docs-gate 全套)"
if $REQUIRE_LATEST; then
  python3 scripts/release/sync_plugin_tables.py --check --require-latest
else
  python3 scripts/release/sync_plugin_tables.py --check
fi
python3 -m unittest -v tests.test_release_catalog
python3 tests/update_coverage_count.py --check
./scripts/release/release_sdk.sh check_docs
python3 scripts/checks/check_protocol_counts.py
python3 scripts/checks/protocol_shape.py --check
python3 -m unittest -v tests.test_protocol_contract
python3 scripts/checks/check_stale_doc_phrases.py
python3 scripts/checks/check_agents_map.py

step "2/4 调度器与跨平台 L2 源码守卫 (runner-tests + release_gate)"
RUNNER_TESTS=(
  tests.test_runner
  tests.test_bench
  tests.test_diagnostics
  tests.test_eval_quality
  tests.eval.test_policy
  tests.verification.test_differential
  tests.test_cross_platform_guards
  tests.test_workflow_guards
  tests.test_dependency_mirror
  tests.test_verify_scripts
)
# 单测调用 pre-push 门禁时跳过自我递归，避免嵌套无限重入。
if [ "${ZHUYE_IN_RELEASE_GATE_TEST:-0}" != "1" ]; then
  RUNNER_TESTS+=(tests.test_release_gate)
fi
python3 -m unittest -v "${RUNNER_TESTS[@]}"

step "3/4 Workflow YAML 与 Rust 格式检查"
check_yaml_syntax
cargo fmt --all -- --check

if [ "$MODE" = "fast" ]; then
  if [ -n "$DOCKER_MODE" ]; then
    step "Docker 跨平台检查 ($DOCKER_MODE / $DOCKER_ARCH)"
    DOCKER_SCRIPT="$ROOT/scripts/release/docker_ci.sh"
    [ -x "$DOCKER_SCRIPT" ] || { echo "FAIL: 未找到跨平台 Docker 脚本: $DOCKER_SCRIPT" >&2; exit 1; }
    "$DOCKER_SCRIPT" check --arch "$DOCKER_ARCH" --mode "$DOCKER_MODE"
  fi
  echo
  echo "✅ release_preflight (--fast) 通过。"
  exit 0
fi

# ── 2. 标准发版终检：SDK 构建校验 + CI 同口径 Clippy + Windows 交叉 check ──
step "4/4 双 SDK 校验与 CI 同口径 Rust 编译门禁"
./scripts/release/release_sdk.sh check
(cd sdks/python && python3 -m pytest -ra)
(cd sdks/typescript && npm run typecheck && npm test)

PYO3_PY="$(detect_pyo3_python)"
echo "使用 RUSTFLAGS='-D warnings' PYO3_PYTHON='$PYO3_PY'"
RUSTFLAGS="-D warnings" PYO3_PYTHON="$PYO3_PY" \
  cargo clippy --workspace --all-targets -- -D warnings

if ! $SKIP_WINDOWS_CHECK; then
  if rustup target list --installed 2>/dev/null | grep -qx "x86_64-pc-windows-gnu"; then
    # 修复依据（0b4f36d）：避免 #[cfg(windows)] 块内缺依赖边只在远端 Windows 构建才爆 E0433；
    # py crate 依赖宿主 Python 链接库，跨平台库边检查排除 py 即可。
    echo "── Windows 目标交叉 typecheck (x86_64-pc-windows-gnu) ──"
    RUSTFLAGS="-D warnings" cargo check --workspace --exclude py --target x86_64-pc-windows-gnu
  else
    echo "提示: 未安装 rustup target x86_64-pc-windows-gnu，跳过 Windows 交叉 check"
  fi
fi

if [ "$MODE" != "full" ]; then
  if [ -n "$DOCKER_MODE" ]; then
    step "Docker 跨平台检查 ($DOCKER_MODE / $DOCKER_ARCH)"
    DOCKER_SCRIPT="$ROOT/scripts/release/docker_ci.sh"
    [ -x "$DOCKER_SCRIPT" ] || { echo "FAIL: 未找到跨平台 Docker 脚本: $DOCKER_SCRIPT" >&2; exit 1; }
    "$DOCKER_SCRIPT" check --arch "$DOCKER_ARCH" --mode "$DOCKER_MODE"
  fi
  echo
  echo "✅ release_preflight (standard) 通过。"
  exit 0
fi

# ── 3. 深度发版终检（--full）：全量单测 + 真二进制 functional + e2e-gateway ──
step "5/5 深度发版终检：workspace 测试 + functional + e2e-gateway + dist-dry"
if command -v cargo-nextest >/dev/null 2>&1; then
  RUSTFLAGS="-D warnings" PYO3_PYTHON="$PYO3_PY" \
    cargo nextest run --workspace --all-targets --no-fail-fast
else
  RUSTFLAGS="-D warnings" PYO3_PYTHON="$PYO3_PY" \
    cargo test --workspace --all-targets
fi
RUSTFLAGS="-D warnings" PYO3_PYTHON="$PYO3_PY" \
  cargo test --workspace --doc
ZHUYE_MODEL=mock RUSTFLAGS="-D warnings" PYO3_PYTHON="$PYO3_PY" \
  cargo test -p tools -p config -p core -p rollout -p shell --lib

cargo build --release -p cli -p kms -p computer-use -p browser -p shell -p git-tools -p memory-distill -p code-search --bins
cargo build -p mcp -p lsp -p eval
bash tests/rust/examples_e2e.sh
bash tests/rust/env_lock_stress.sh
if python3 -m maturin --version >/dev/null 2>&1; then
  ./tests/run_all.sh native-python
else
  echo "提示: 宿主机未安装 maturin，跳过本地 native-python（请使用 Linux Docker 或 verify_all.sh 覆盖 PyO3 绑定）"
fi
# 修复原因: 上方已执行 nextest / doc / examples_e2e / env_lock_stress（以及按需 native-python），
# 通过 ZHUYE_FUNCTIONAL_DELEGATED 避免 tests/rust/run.sh 重复跑 workspace_tests.sh。
ZHUYE_FUNCTIONAL_DELEGATED="examples env-stress native-python" ./tests/run_all.sh functional
./tests/run_all.sh e2e-gateway
./scripts/dist/build.sh --dist --dry-run

if [ -n "$DOCKER_MODE" ]; then
  step "Docker 跨平台检查 ($DOCKER_MODE / $DOCKER_ARCH)"
  DOCKER_SCRIPT="$ROOT/scripts/release/docker_ci.sh"
  [ -x "$DOCKER_SCRIPT" ] || { echo "FAIL: 未找到跨平台 Docker 脚本: $DOCKER_SCRIPT" >&2; exit 1; }
  "$DOCKER_SCRIPT" check --arch "$DOCKER_ARCH" --mode "$DOCKER_MODE"
fi

echo
echo "✅ release_preflight (--full) 全部通过。"
