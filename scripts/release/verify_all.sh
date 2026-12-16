#!/usr/bin/env bash
# scripts/release/verify_all.sh —— ZhuYe 多系统 GitHub Actions 本地全量顺序预检脚本。
#
# 按「从快到慢、先静态后编译再跨平台」的顺序逐阶段门禁执行（任一阶段失败即停并给出续跑命令），
# 覆盖除 GitHub Actions 触发与联网发布/线上基线下载之外的全部分支测试、跨平台检查与打包校验。
#
# 用法:
#   ./scripts/release/verify_all.sh                        # 完整全量顺序测试（阶段 1-6, 8-9；arm64 需 --with-linux-arm64）
#   ./scripts/release/verify_all.sh --ci-only              # 仅对齐 docs-gate + ci.yml + Windows xwin（跳过重打包与 Nightly）
#   ./scripts/release/verify_all.sh --with-linux-arm64     # 额外执行阶段 7（Docker Linux arm64 全量 + 打包）
#   ./scripts/release/verify_all.sh --from <stage>         # 从指定编号或阶段名断点续跑（如 --from 5 或 --from linux-x64）
#   ./scripts/release/verify_all.sh --only <s1,s2,...>     # 仅顺序执行指定阶段（逗号分隔编号或阶段名）
#   ./scripts/release/verify_all.sh --skip <s1,s2,...>     # 跳过指定阶段（逗号分隔编号或阶段名）
#   ./scripts/release/verify_all.sh --require-latest       # 强校验插件 catalog release_tag == "latest"
#   ./scripts/release/verify_all.sh --clean-after          # Docker 阶段结束后自动修剪容器构建缓存
#   ./scripts/release/verify_all.sh --keep-going           # 某阶段失败后仍继续执行后续阶段（最终非零退出，绝不假绿）
#   ./scripts/release/verify_all.sh --list                 # 列出全部阶段定义与对应 GitHub Actions 工作流
#   ./scripts/release/verify_all.sh --dry-run              # 预览将执行的阶段与命令，不实际执行
#   -h, --help                                     # 显示帮助

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

ORIG_ARGS=("$@")
FROM_STAGE=""
HAS_FROM=false
ONLY_STAGES=""
HAS_ONLY=false
SKIP_STAGES=""
HAS_SKIP=false
CI_ONLY=false
WITH_LINUX_ARM64=false
REQUIRE_LATEST=false
CLEAN_AFTER=false
KEEP_GOING=false
LIST_ONLY=false
DRY_RUN=false

STAGE_IDS=(
    "static"
    "host-rust"
    "host-e2e"
    "macos-pkg"
    "linux-x64"
    "windows-xwin"
    "linux-arm64"
    "nightly"
    "artifacts-verify"
)

die() { echo "FAIL: $*" >&2; exit 2; }

usage() {
    sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

stage_desc() {
    case "$1" in
        static)           echo "静态与文档门禁 (docs-gate + runner-tests + YAML + cargo fmt)" ;;
        host-rust)        echo "宿主 Rust 检查、Clippy、全量单测、文档测试与 env 竞态压测" ;;
        host-e2e)         echo "宿主真二进制功能覆盖、Examples、双 SDK 与网关门禁" ;;
        macos-pkg)        echo "macOS 双架构 (arm64 + x86_64) 交叉检查、DMG 与插件打包" ;;
        linux-x64)        echo "Docker Linux x64 全量门禁与发布/SDK 打包校验" ;;
        windows-xwin)     echo "Docker Windows MSVC (x64 + ARM64) 跨平台全目标检查与编译" ;;
        linux-arm64)      echo "Docker Linux ARM64 全量门禁与打包校验 (可选 --with-linux-arm64)" ;;
        nightly)          echo "离线 Nightly 质量门禁 (fuzz 100k / fault / lock / bench / 本地差分)" ;;
        artifacts-verify) echo "打包产物 SHA256 校验与工作区零污染检查" ;;
        *)                return 1 ;;
    esac
}

stage_ci_map() {
    case "$1" in
        static)           echo "docs-gate.yml + ci.yml(runner-tests, fmt)" ;;
        host-rust)        echo "ci.yml(check, clippy, test, cross-platform-tests[macos])" ;;
        host-e2e)         echo "ci.yml(functional-suite, examples-smoke, sdk-*, e2e-gateway)" ;;
        macos-pkg)        echo "release.yml(macos-arm64/x86_64) + release-plugin*.yml" ;;
        linux-x64)        echo "ci.yml(ubuntu) + release.yml(linux) + release-sdks.yml" ;;
        windows-xwin)     echo "ci.yml(windows-*) + release.yml(windows / windows-arm64)" ;;
        linux-arm64)      echo "release.yml(linux-arm64) + release-sdks.yml(linux-arm64)" ;;
        nightly)          echo "ci.yml(nightly-quality 离线全部项目)" ;;
        artifacts-verify) echo "release.yml(checksums) + 工作区洁净守卫" ;;
        *)                return 1 ;;
    esac
}

resolve_stage_index() {
    local raw="$1" i
    local norm
    norm="$(printf '%s' "$raw" | tr '[:upper:]' '[:lower:]')"
    if printf '%s' "$norm" | grep -Eq '^[0-9]+$'; then
        if [ "$norm" -ge 1 ] && [ "$norm" -le "${#STAGE_IDS[@]}" ]; then
            echo $((norm - 1))
            return 0
        fi
        return 1
    fi
    for i in "${!STAGE_IDS[@]}"; do
        if [ "${STAGE_IDS[$i]}" = "$norm" ]; then
            echo "$i"
            return 0
        fi
    done
    return 1
}

print_stage_list() {
    local i id num
    echo "可用顺序测试阶段（共 ${#STAGE_IDS[@]} 个）:"
    for i in "${!STAGE_IDS[@]}"; do
        id="${STAGE_IDS[$i]}"
        num=$((i + 1))
        printf "  [%d] %-17s %s\n" "$num" "$id" "$(stage_desc "$id")"
        printf "      └ 对应 Actions: %s\n" "$(stage_ci_map "$id")"
    done
}

while [ $# -gt 0 ]; do
    case "$1" in
        --from)
            [ $# -ge 2 ] || die "--from 需要阶段编号或名称"
            HAS_FROM=true; FROM_STAGE="$2"; shift 2 ;;
        --from=*)
            HAS_FROM=true; FROM_STAGE="${1#--from=}"; shift ;;
        --only)
            [ $# -ge 2 ] || die "--only 需要逗号分隔阶段列表"
            HAS_ONLY=true; ONLY_STAGES="$2"; shift 2 ;;
        --only=*)
            HAS_ONLY=true; ONLY_STAGES="${1#--only=}"; shift ;;
        --skip)
            [ $# -ge 2 ] || die "--skip 需要逗号分隔阶段列表"
            HAS_SKIP=true; SKIP_STAGES="$2"; shift 2 ;;
        --skip=*)
            HAS_SKIP=true; SKIP_STAGES="${1#--skip=}"; shift ;;
        --ci-only)          CI_ONLY=true; shift ;;
        --with-linux-arm64) WITH_LINUX_ARM64=true; shift ;;
        --require-latest)   REQUIRE_LATEST=true; shift ;;
        --clean-after)      CLEAN_AFTER=true; shift ;;
        --keep-going)       KEEP_GOING=true; shift ;;
        --list)             LIST_ONLY=true; shift ;;
        --dry-run)          DRY_RUN=true; shift ;;
        -h|--help)          usage 0 ;;
        *)                  die "未知参数: $1（运行 --help 查看用法）" ;;
    esac
done

if $LIST_ONLY; then
    print_stage_list
    exit 0
fi

if $HAS_FROM && $HAS_ONLY; then
    die "--from 与 --only 不能同时使用"
fi

FROM_INDEX=0
if $HAS_FROM; then
    [ -n "$FROM_STAGE" ] || die "--from 不能为空"
    FROM_INDEX="$(resolve_stage_index "$FROM_STAGE")" \
        || die "未知 --from 阶段: ${FROM_STAGE}（运行 --list 查看可用阶段）"
fi

# 用逗号包裹的索引集合（兼容 Bash 3.2，不用关联数组）。
ONLY_CSV=""
EXPLICIT_ARM64=false
if $HAS_ONLY; then
    [ -n "$ONLY_STAGES" ] || die "--only 不能为空"
    IFS=',' read -r -a _only_tokens <<< "$ONLY_STAGES"
    [ "${#_only_tokens[@]}" -gt 0 ] || die "--only 不能为空"
    for tok in "${_only_tokens[@]}"; do
        [ -n "$tok" ] || die "--only 包含空阶段名: ${ONLY_STAGES}"
        idx="$(resolve_stage_index "$tok")" \
            || die "未知 --only 阶段: ${tok}（运行 --list 查看可用阶段）"
        ONLY_CSV="${ONLY_CSV},${idx},"
        if [ "${STAGE_IDS[$idx]}" = "linux-arm64" ]; then
            EXPLICIT_ARM64=true
        fi
    done
fi

SKIP_CSV=""
if $HAS_SKIP; then
    [ -n "$SKIP_STAGES" ] || die "--skip 不能为空"
    IFS=',' read -r -a _skip_tokens <<< "$SKIP_STAGES"
    [ "${#_skip_tokens[@]}" -gt 0 ] || die "--skip 不能为空"
    for tok in "${_skip_tokens[@]}"; do
        [ -n "$tok" ] || die "--skip 包含空阶段名: ${SKIP_STAGES}"
        idx="$(resolve_stage_index "$tok")" \
            || die "未知 --skip 阶段: ${tok}（运行 --list 查看可用阶段）"
        SKIP_CSV="${SKIP_CSV},${idx},"
    done
fi

in_csv() {
    local csv="$1" val="$2"
    case "$csv" in
        *,"${val}",*) return 0 ;;
        *) return 1 ;;
    esac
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

run_step() {
    local title="$1"
    shift
    echo "  ▶ ${title}"
    printf '    $'
    printf ' %q' "$@"
    echo ""
    if $DRY_RUN; then
        return 0
    fi
    "$@"
}

verify_diff_report() {
    python3 - "$ROOT" <<'PY'
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
expected = {json.loads(p.read_text(encoding="utf-8"))["id"] for p in (root / "tests/verification/cases").glob("*.json")}
assert expected, "tests/verification/cases 为空"
report_path = root / "target/verification/builds/report.json"
report = json.loads(report_path.read_text(encoding="utf-8"))
assert report["verdict"] == "pass", f"语义差分未通过: {report_path} ({report.get('verdict')})"
assert {r["id"] for r in report["results"]} == expected, f"语义差分用例覆盖不全: {report_path}"
assert all(r["verdict"] == "pass" for r in report["results"]), f"存在未通过的语义差分用例: {report_path}"
print(f"语义差分校验通过: {len(expected)} 条事故回放零分歧")
PY
}

verify_dist_checksums() {
    local dist_dir="$ROOT/dist"
    [ -d "$dist_dir" ] || { echo "  提示: dist/ 目录不存在，跳过 SHA256 校验"; return 0; }
    local sums=() f
    for f in "$dist_dir"/*.sha256; do
        [ -e "$f" ] || continue
        sums+=("$f")
    done
    if [ "${#sums[@]}" -eq 0 ]; then
        echo "  提示: dist/ 中无 *.sha256 文件"
        return 0
    fi
    (
        cd "$dist_dir"
        for f in *.sha256; do
            if command -v sha256sum >/dev/null 2>&1; then
                sha256sum -c "$f"
            else
                shasum -a 256 -c "$f"
            fi
        done
    )
}

verify_clean_git_delta() {
    local after_status
    after_status="$(git -C "$ROOT" status --porcelain)"
    if [ "$after_status" != "$INITIAL_GIT_STATUS" ]; then
        echo "FAIL: 测试过程引入了预期之外的工作区变更:" >&2
        diff -u <(printf '%s\n' "$INITIAL_GIT_STATUS") <(printf '%s\n' "$after_status") || true
        return 1
    fi
    echo "工作区洁净度校验通过（与启动前 git status 一致）。"
}

stage_static() {
    local args=("$ROOT/scripts/release/release_preflight.sh" --fast)
    $REQUIRE_LATEST && args+=(--require-latest)
    run_step "执行 docs-gate + runner-tests + YAML + cargo fmt" "${args[@]}"
}

stage_host_rust() {
    local pyo3_py
    pyo3_py="$(detect_pyo3_python)"
    run_step "cargo check --workspace --all-targets" \
        env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" cargo check --workspace --all-targets
    run_step "cargo clippy --workspace --all-targets -- -D warnings" \
        env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" cargo clippy --workspace --all-targets -- -D warnings
    if command -v cargo-nextest >/dev/null 2>&1; then
        run_step "cargo nextest run --workspace --all-targets --no-fail-fast" \
            env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" cargo nextest run --workspace --all-targets --no-fail-fast
    else
        run_step "cargo test --workspace --all-targets" \
            env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" cargo test --workspace --all-targets
    fi
    run_step "cargo test --workspace --doc" \
        env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" cargo test --workspace --doc
    run_step "cross-platform-tests 核心 crate 离线回归 (ZHUYE_MODEL=mock)" \
        env ZHUYE_MODEL=mock RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" \
        cargo test -p tools -p config -p core -p rollout -p shell --lib
    run_step "cargo doc --no-deps" \
        env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" cargo doc --no-deps
    run_step "config env 竞态回归压测 (20 轮)" \
        bash "$ROOT/tests/rust/env_lock_stress.sh"
    if rustup target list --installed 2>/dev/null | grep -qx "x86_64-pc-windows-gnu"; then
        run_step "宿主 Windows GNU 交叉 typecheck (x86_64-pc-windows-gnu)" \
            env RUSTFLAGS="-D warnings" cargo check --workspace --exclude py --target x86_64-pc-windows-gnu
    else
        echo "  提示: 未安装 x86_64-pc-windows-gnu target，跳过宿主 GNU check（由阶段 6 xwin 覆盖）"
    fi
}

stage_host_e2e() {
    local pyo3_py
    pyo3_py="$(detect_pyo3_python)"
    run_step "构建 release CLI 与插件服务端二进制" \
        env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" \
        cargo build --release -p cli -p kms -p computer-use -p browser -p shell -p git-tools -p memory-distill -p code-search --bins
    run_step "构建测试辅助二进制 (mcp / lsp / eval)" \
        env RUSTFLAGS="-D warnings" PYO3_PYTHON="$pyo3_py" \
        cargo build -p mcp -p lsp -p eval
    run_step "库门面 examples 冒烟" bash "$ROOT/tests/rust/examples_e2e.sh"
    if $DRY_RUN || python3 -m maturin --version >/dev/null 2>&1; then
        if $DRY_RUN; then
            echo "  ▶ 原生 Python 绑定验证（若宿主存在 maturin 则执行；Linux 容器阶段强校验）"
            echo "    $ ./tests/run_all.sh native-python"
        else
            run_step "原生 Python 绑定验证 (PyO3 wheel)" "$ROOT/tests/run_all.sh" native-python
        fi
    else
        echo "  提示: 宿主机未安装 maturin，native-python 交给阶段 5 (Docker Linux) 强校验"
    fi
    run_step "功能覆盖 + CLI 参数面 + 双 SDK 真二进制测试 + 离线评测" \
        env ZHUYE_FUNCTIONAL_DELEGATED="examples env-stress native-python" \
        "$ROOT/tests/run_all.sh" functional
    run_step "真实 LLM 路径网关门禁 (e2e-gateway, 零 token)" \
        "$ROOT/tests/run_all.sh" e2e-gateway
    run_step "双 SDK 发布构建与元数据检查 (release_sdk.sh check)" \
        "$ROOT/scripts/release/release_sdk.sh" check
}

stage_macos_pkg() {
    local host_triple p
    host_triple="$(rustc -vV | sed -n 's/^host: //p')"
    run_step "macOS 原生 CLI 打包 (${host_triple}, --dist)" "$ROOT/scripts/dist/build.sh" --dist
    run_step "macOS 原生核心插件编译 (kms / shell / git-tools)" \
        cargo build --release -p kms -p shell -p git-tools --bins
    for p in kms shell git-tools; do
        run_step "macOS 原生插件打包 ($p)" \
            "$ROOT/scripts/plugins/package_plugin.sh" --plugin "$p" --from-target-dir target/release --target "$host_triple" --package
    done
    run_step "macOS 原生 computer-use 插件打包 (--features real)" \
        "$ROOT/scripts/plugins/build_computer_use_plugin.sh" --target "$host_triple" --package
    run_step "macOS 原生 memory-distill 插件打包" \
        "$ROOT/scripts/plugins/build_memory_distill_plugin.sh" --package

    if [ "$host_triple" = "aarch64-apple-darwin" ] && rustup target list --installed 2>/dev/null | grep -qx "x86_64-apple-darwin"; then
        run_step "macOS x86_64 全仓交叉检查 (exclude py)" \
            env RUSTFLAGS="-D warnings" cargo check --workspace --exclude py --target x86_64-apple-darwin
        run_step "macOS x86_64 CLI 交叉打包 (--dist --target=x86_64-apple-darwin)" \
            "$ROOT/scripts/dist/build.sh" --dist --target=x86_64-apple-darwin
        run_step "macOS x86_64 核心插件交叉编译 (kms / shell / git-tools)" \
            cargo build --release --target x86_64-apple-darwin -p kms -p shell -p git-tools --bins
        for p in kms shell git-tools; do
            run_step "macOS x86_64 插件交叉打包 ($p)" \
                "$ROOT/scripts/plugins/package_plugin.sh" --plugin "$p" --from-target-dir target/x86_64-apple-darwin/release --target x86_64-apple-darwin --package
        done
        run_step "macOS x86_64 computer-use 插件交叉打包" \
            "$ROOT/scripts/plugins/build_computer_use_plugin.sh" --target x86_64-apple-darwin --package
        run_step "macOS x86_64 memory-distill 插件交叉打包 (--cpu-only)" \
            "$ROOT/scripts/plugins/build_memory_distill_plugin.sh" --target x86_64-apple-darwin --cpu-only --package
    else
        echo "  提示: 跳过 x86_64-apple-darwin 交叉检查（宿主非 arm64 或未装该 target）"
    fi

    if rustup target list --installed 2>/dev/null | grep -qx "wasm32-wasip2"; then
        run_step "WASM 样例编译检查 (zhuye-demo-hook)" \
            cargo check --manifest-path "$ROOT/plugins/plugin-demo/wasm/rust/zhuye-demo-hook/Cargo.toml" --target wasm32-wasip2
        run_step "WASM 样例编译检查 (zhuye-demo-tool)" \
            cargo check --manifest-path "$ROOT/plugins/plugin-demo/wasm/rust/zhuye-demo-tool/Cargo.toml" --target wasm32-wasip2
    fi
}

run_docker_stage() {
    local arch="$1" targets="$2" include_pkg="$3" title="$4"
    local args=("$ROOT/scripts/release/docker_ci.sh" check --arch "$arch" --mode full --targets "$targets")
    if [ "$include_pkg" = "true" ] && ! $CI_ONLY; then
        args+=(--with-pkg)
    fi
    if $REQUIRE_LATEST; then
        args+=(--require-latest)
    fi
    if $CLEAN_AFTER; then
        args+=(--clean-after)
    fi
    run_step "$title" "${args[@]}"
}

stage_linux_x64() {
    run_docker_stage "amd64" "linux" "true" "Docker Linux x64 全量门禁与打包演练"
}

stage_windows_xwin() {
    run_docker_stage "amd64" "win-x64,win-arm64" "true" "Docker Windows MSVC (x64 + ARM64) 跨平台检验"
}

stage_linux_arm64() {
    run_docker_stage "arm64" "linux" "true" "Docker Linux ARM64 全量门禁与打包演练"
}

stage_nightly() {
    run_step "构建 release zhuye (差分基线)" cargo build --release -p cli --locked
    run_step "构建 debug zhuye (差分候选)" cargo build -p cli --locked
    run_step "协议事件 100k 变异 fuzz" \
        env ZHUYE_FUZZ_CASES=100000 cargo test -p protocol --test it event_mutation_fuzz:: --locked
    run_step "存储故障矩阵 (rollout 只读/ENOSPC)" \
        cargo test -p rollout --test it resume_loads_history::record_fails_on --locked
    run_step "并发任务锁竞争 (task)" \
        cargo test -p task --test it file_store_lock_contention:: --locked
    run_step "性能基线采样 (BENCH_RUNS=10)" \
        env BENCH_RUNS=10 "$ROOT/scripts/bench/bench.sh"
    run_step "config env 竞态 30 轮压测" \
        env ZHUYE_ENV_STRESS_RUNS=30 "$ROOT/tests/rust/env_lock_stress.sh"
    if ! $DRY_RUN; then
        rm -rf "$ROOT/target/verification/builds"
    fi
    run_step "本地语义差分 (release vs debug 事故回放)" \
        env ZHUYE_DIFF=1 \
        ZHUYE_DIFF_BASELINE="$ROOT/target/release/zhuye" \
        ZHUYE_DIFF_CANDIDATE="$ROOT/target/debug/zhuye" \
        ZHUYE_DIFF_OUTPUT="$ROOT/target/verification/builds" \
        python3 "$ROOT/tests/runner.py" run --task agent.contract.differential
    run_step "校验语义差分报告完整性" verify_diff_report
    echo "  提示: published 差分（需 gh release download）与 live 实模型（需真 API Key）属远端/外网项，已按设计排除。"
}

stage_artifacts_verify() {
    if ! $CI_ONLY; then
        run_step "校验 dist/*.sha256 产物摘要" verify_dist_checksums
    fi
    run_step "校验工作区未被测试/打包脚本污染" verify_clean_git_delta
}

stage_fn() {
    case "$1" in
        static)           echo "stage_static" ;;
        host-rust)        echo "stage_host_rust" ;;
        host-e2e)         echo "stage_host_e2e" ;;
        macos-pkg)        echo "stage_macos_pkg" ;;
        linux-x64)        echo "stage_linux_x64" ;;
        windows-xwin)     echo "stage_windows_xwin" ;;
        linux-arm64)      echo "stage_linux_arm64" ;;
        nightly)          echo "stage_nightly" ;;
        artifacts-verify) echo "stage_artifacts_verify" ;;
        *)                return 1 ;;
    esac
}

should_skip_reason() {
    local idx="$1" id="$2"
    if [ "$idx" -lt "$FROM_INDEX" ]; then
        echo "--from=${STAGE_IDS[$FROM_INDEX]}"
        return 0
    fi
    if [ -n "$ONLY_CSV" ] && ! in_csv "$ONLY_CSV" "$idx"; then
        echo "不在 --only 列表"
        return 0
    fi
    if [ -n "$SKIP_CSV" ] && in_csv "$SKIP_CSV" "$idx"; then
        echo "命中 --skip"
        return 0
    fi
    if [ "$id" = "linux-arm64" ] && ! $WITH_LINUX_ARM64 && ! $EXPLICIT_ARM64; then
        echo "未传 --with-linux-arm64"
        return 0
    fi
    if $CI_ONLY && { [ "$id" = "macos-pkg" ] || [ "$id" = "nightly" ]; }; then
        echo "--ci-only"
        return 0
    fi
    if [ "$id" = "macos-pkg" ] && [ "$(uname -s)" != "Darwin" ]; then
        echo "非 macOS 宿主"
        return 0
    fi
    return 1
}

RESULT_STATUSES=()
RESULT_DURATIONS=()
RESULT_NOTES=()
RESULT_LOGS=()

LOG_DIR=""
INITIAL_GIT_STATUS=""
if ! $DRY_RUN; then
    LOG_DIR="$ROOT/target/verify-all/$(date +%Y%m%d-%H%M%S)"
    INITIAL_GIT_STATUS="$(git -C "$ROOT" status --porcelain)"
fi

print_summary() {
    local total_s="$1" i id num st dur note log_p
    echo ""
    echo "═══════════════════════════════════════════════════════════════"
    echo "  ZhuYe 顺序全量测试汇总（总耗时: ${total_s}s）"
    echo "═══════════════════════════════════════════════════════════════"
    for i in "${!STAGE_IDS[@]}"; do
        id="${STAGE_IDS[$i]}"
        num=$((i + 1))
        st="${RESULT_STATUSES[$i]:-PENDING}"
        dur="${RESULT_DURATIONS[$i]:-0}"
        note="${RESULT_NOTES[$i]:-}"
        log_p="${RESULT_LOGS[$i]:-}"
        printf "  [%d] %-17s %-8s %4ss" "$num" "$id" "$st" "$dur"
        if [ -n "$note" ]; then
            printf "  (%s)" "$note"
        fi
        if [ -n "$log_p" ]; then
            printf "  [%s]" "${log_p#$ROOT/}"
        fi
        echo ""
    done
    echo "═══════════════════════════════════════════════════════════════"
}

TOTAL_START="$SECONDS"
FAILED_STAGE_NAMES=()
FIRST_FAIL_RC=0
FIRST_FAIL_ID=""
echo "═══════════════════════════════════════════════════════════════"
echo "  ZhuYe 多系统 GitHub Actions 本地全量顺序预检"
echo "  模式: $(if $CI_ONLY; then echo "CI-Only"; else echo "Full (含打包 + Nightly 离线)"; fi) | Dry-Run: ${DRY_RUN} | Linux-ARM64: ${WITH_LINUX_ARM64} | Keep-Going: ${KEEP_GOING}"
if ! $DRY_RUN; then
    echo "  日志目录: ${LOG_DIR#$ROOT/}"
fi
echo "═══════════════════════════════════════════════════════════════"

for i in "${!STAGE_IDS[@]}"; do
    id="${STAGE_IDS[$i]}"
    num=$((i + 1))
    RESULT_STATUSES[$i]="PENDING"
    RESULT_DURATIONS[$i]="0"
    RESULT_NOTES[$i]=""
    RESULT_LOGS[$i]=""

    if skip_reason="$(should_skip_reason "$i" "$id")"; then
        RESULT_STATUSES[$i]="SKIP"
        RESULT_NOTES[$i]="$skip_reason"
        echo ""
        echo "── [${num}/${#STAGE_IDS[@]}] ${id} · 跳过 (${skip_reason}) ──"
        continue
    fi

    echo ""
    echo "═══════════════════════════════════════════════════════════════"
    echo "  [${num}/${#STAGE_IDS[@]}] ${id}: $(stage_desc "$id")"
    echo "  映射 Actions: $(stage_ci_map "$id")"
    echo "═══════════════════════════════════════════════════════════════"

    fn="$(stage_fn "$id")"
    stage_start="$SECONDS"
    rc=0
    if ! $DRY_RUN; then
        mkdir -p "$LOG_DIR"
        log_file="$LOG_DIR/$(printf '%02d' "$num")_${id}.log"
        RESULT_LOGS[$i]="$log_file"
        set +e
        (
            set -euo pipefail
            "$fn"
        ) 2>&1 | tee "$log_file"
        rc="${PIPESTATUS[0]}"
        set -e
    else
        set +e
        (
            set -euo pipefail
            "$fn"
        )
        rc=$?
        set -e
    fi
    RESULT_DURATIONS[$i]=$((SECONDS - stage_start))

    if [ "$rc" -eq 0 ]; then
        if $DRY_RUN; then
            RESULT_STATUSES[$i]="DRY-RUN"
        else
            RESULT_STATUSES[$i]="PASS"
        fi
    else
        RESULT_STATUSES[$i]="FAIL"
        RESULT_NOTES[$i]="exit=${rc}"
        FAILED_STAGE_NAMES+=("[${num}] ${id}")
        if [ "$FIRST_FAIL_RC" -eq 0 ]; then
            FIRST_FAIL_RC="$rc"
            FIRST_FAIL_ID="$id"
        fi
        # 生成不含旧 --from / --only 的续跑提示。
        resume_cmd="./scripts/release/verify_all.sh --from ${id}"
        $CI_ONLY && resume_cmd="${resume_cmd} --ci-only"
        $WITH_LINUX_ARM64 && resume_cmd="${resume_cmd} --with-linux-arm64"
        $REQUIRE_LATEST && resume_cmd="${resume_cmd} --require-latest"
        $CLEAN_AFTER && resume_cmd="${resume_cmd} --clean-after"
        $KEEP_GOING && resume_cmd="${resume_cmd} --keep-going"
        [ -n "$SKIP_STAGES" ] && resume_cmd="${resume_cmd} --skip ${SKIP_STAGES}"
        if ! $KEEP_GOING; then
            print_summary $((SECONDS - TOTAL_START))
            echo "✗ 阶段 [${num}] ${id} 失败（退出码 ${rc}）。" >&2
            if [ -n "${RESULT_LOGS[$i]}" ]; then
                echo "  失败日志: ${RESULT_LOGS[$i]}" >&2
            fi
            echo "  修复后可从本阶段断点续跑:" >&2
            echo "    ${resume_cmd}" >&2
            exit "$rc"
        fi
        echo "⚠ 阶段 [${num}] ${id} 失败（退出码 ${rc}），按 --keep-going 继续执行后续阶段。" >&2
    fi
done

print_summary $((SECONDS - TOTAL_START))
if [ "${#FAILED_STAGE_NAMES[@]}" -gt 0 ]; then
    echo "✗ 共 ${#FAILED_STAGE_NAMES[@]} 个阶段失败: ${FAILED_STAGE_NAMES[*]}" >&2
    resume_cmd="./scripts/release/verify_all.sh --from ${FIRST_FAIL_ID}"
    $CI_ONLY && resume_cmd="${resume_cmd} --ci-only"
    $WITH_LINUX_ARM64 && resume_cmd="${resume_cmd} --with-linux-arm64"
    $REQUIRE_LATEST && resume_cmd="${resume_cmd} --require-latest"
    $CLEAN_AFTER && resume_cmd="${resume_cmd} --clean-after"
    $KEEP_GOING && resume_cmd="${resume_cmd} --keep-going"
    [ -n "$SKIP_STAGES" ] && resume_cmd="${resume_cmd} --skip ${SKIP_STAGES}"
    echo "  可从首个失败阶段断点续跑:" >&2
    echo "    ${resume_cmd}" >&2
    exit "$FIRST_FAIL_RC"
fi
if $DRY_RUN; then
    echo "✅ Dry-run 预览完成（未执行实际测试）。"
else
    echo "✅ 全部已选阶段顺序测试通过。"
fi
