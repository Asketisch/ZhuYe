#!/usr/bin/env bash
# scripts/docker_ci.sh —— ZhuYe 本仓跨平台 Docker 编译与门禁入口（基于 Kiri + Ubuntu 24.04）。
#
# 用法:
#   ./scripts/docker_ci.sh build-image [--arch amd64|arm64|all]
#   ./scripts/docker_ci.sh up          [--arch amd64|arm64]
#   ./scripts/docker_ci.sh down        [--arch amd64|arm64|all]
#   ./scripts/docker_ci.sh shell       [--arch amd64|arm64]
#   ./scripts/docker_ci.sh exec        [--arch amd64|arm64] -- <命令...>
#   ./scripts/docker_ci.sh check       [--arch amd64|arm64] [--mode quick|full] [--targets linux,win-x64,win-arm64] [--clean-after]
#   ./scripts/docker_ci.sh pkg         [--arch amd64|arm64]
#   ./scripts/docker_ci.sh gc          [--arch amd64|arm64|all] [--deep] [--host]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DOCKER_CI_DIR="$ROOT/docker"
REPO_NAME="core"
DOCKER_CTX="${ZHUYE_DOCKER_CONTEXT:-kiri}"
RESULTS_ROOT="${HOME}/.cache/zhuye-docker-results"

die() { echo "FAIL: $*" >&2; exit 1; }

usage() {
    sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

expand_arches() {
    case "$1" in
        amd64|x86_64) echo "amd64" ;;
        arm64|aarch64) echo "arm64" ;;
        all) echo "amd64 arm64" ;;
        *) die "未知架构: $1（可选: amd64 / arm64 / all）" ;;
    esac
}

ensure_kiri_ready() {
    if [ "$DOCKER_CTX" = "kiri" ] && command -v kiri >/dev/null 2>&1; then
        if ! kiri engine status >/dev/null 2>&1; then
            echo "── 启动 Kiri 引擎 ──"
            kiri engine start
        fi
    fi
    docker --context "$DOCKER_CTX" info >/dev/null 2>&1 \
        || die "无法连接 Docker context=${DOCKER_CTX}（请检查 Kiri 是否已启动）"
}

ensure_shared_volumes() {
    local v
    for v in \
        zhuye_ci_cargo_registry \
        zhuye_ci_cargo_git \
        zhuye_ci_sccache_arm64 \
        zhuye_ci_sccache_amd64 \
        zhuye_ci_cef_arm64 \
        zhuye_ci_cef_amd64 \
        zhuye_ci_core_ts_node_modules
    do
        docker --context "$DOCKER_CTX" volume inspect "$v" >/dev/null 2>&1 \
            || docker --context "$DOCKER_CTX" volume create "$v" >/dev/null
    done
}

compose_cmd() {
    local arch="$1"
    shift
    ensure_shared_volumes
    local results_dir="$RESULTS_ROOT/${REPO_NAME}-${arch}"
    mkdir -p "$results_dir"
    ZHUYE_REPO_NAME="$REPO_NAME" \
    ZHUYE_REPO_DIR="$ROOT" \
    ZHUYE_RESULTS_DIR="$results_dir" \
    ZHUYE_ARCH="$arch" \
    docker --context "$DOCKER_CTX" compose \
        -p "zhuye-ci-${REPO_NAME}-${arch}" \
        -f "$DOCKER_CI_DIR/compose.yml" \
        -f "$DOCKER_CI_DIR/compose.core-sdk.yml" \
        "$@"
}

image_exists() {
    docker --context "$DOCKER_CTX" image inspect "zhuye-cross-ci:ubuntu24.04-${1}" >/dev/null 2>&1
}

build_image_for_arch() {
    local arch="$1"
    echo "── 构建镜像 zhuye-cross-ci:ubuntu24.04-${arch} (platform=linux/${arch}, context=${DOCKER_CTX}) ──"
    docker --context "$DOCKER_CTX" buildx build \
        --load \
        --platform "linux/${arch}" \
        -t "zhuye-cross-ci:ubuntu24.04-${arch}" \
        -f "$DOCKER_CI_DIR/Dockerfile" \
        "$DOCKER_CI_DIR"
}

ensure_up() {
    local arch="$1"
    image_exists "$arch" || build_image_for_arch "$arch"
    local svc="ci-${arch}"
    compose_cmd "$arch" up -d --no-build "$svc" >/dev/null
    compose_cmd "$arch" exec -T -u runner "$svc" bash -lc '[ -f /usr/local/cargo/config.toml ] || cp /home/runner/.cargo/config.toml /usr/local/cargo/config.toml' >/dev/null 2>&1 || true
}

exec_in_repo() {
    local arch="$1"
    shift
    ensure_up "$arch"
    compose_cmd "$arch" exec -T -u runner "ci-${arch}" bash -lc "$*"
}

has_target() {
    local list=",$1," item="$2"
    case "$list" in *,"$item",*|*,all,*) return 0 ;; *) return 1 ;; esac
}

clean_docker_target() {
    local arch="$1" deep="${2:-false}"
    local target_vol="zhuye_ci_target_${REPO_NAME}_${arch}"
    if [ "$deep" = "true" ]; then
        compose_cmd "$arch" down --remove-orphans >/dev/null 2>&1 || true
        if docker --context "$DOCKER_CTX" volume inspect "$target_vol" >/dev/null 2>&1; then
            docker --context "$DOCKER_CTX" volume rm "$target_vol" >/dev/null
            echo "  ✓ 已删除 Docker target 卷: ${target_vol}（保留 registry/sccache/node_modules 卷）"
        fi
        return 0
    fi
    if docker --context "$DOCKER_CTX" volume inspect "$target_vol" >/dev/null 2>&1 && image_exists "$arch"; then
        docker --context "$DOCKER_CTX" run --rm -v "${target_vol}:/t" "zhuye-cross-ci:ubuntu24.04-${arch}" \
            bash -lc 'rm -rf /t/*/build /t/*/*/build /t/*/incremental /t/*/*/incremental /t/llvm-cov-target /t/tmp /t/*/examples /t/*/*/examples' \
            2>/dev/null || true
        echo "  ✓ 已修剪 Docker target 构建缓存: $target_vol"
    fi
}

run_check() {
    local arch="$1" mode="$2" targets="$3"
    echo "── ZhuYe Docker 跨平台检查: arch=${arch} | mode=${mode} | targets=${targets} ──"
    if has_target "$targets" "linux"; then
        exec_in_repo "$arch" '
            set -euo pipefail
            echo "── [core/linux] fmt + sdk docs + clippy ──"
            cargo fmt --all -- --check
            ./scripts/release_sdk.sh check_docs
            RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets --locked -- -D warnings
        '
        if [ "$mode" = "full" ]; then
            exec_in_repo "$arch" '
                set -euo pipefail
                echo "── [core/linux-full] nextest + doc + functional + e2e-gateway + memory-distill + SDKs ──"
                RUSTFLAGS="-D warnings" cargo nextest run --workspace --all-targets --no-fail-fast
                RUSTFLAGS="-D warnings" cargo test --workspace --doc
                cargo build --release --locked -p cli -p kms -p computer-use -p browser -p shell -p git-tools -p memory-distill -p code-search --bins
                cargo build --locked -p mcp -p lsp -p eval
                ./tests/run_all.sh functional
                ./tests/run_all.sh e2e-gateway
                ./scripts/build_memory_distill_plugin.sh --cpu-only --static-stdcxx
                (cd sdks/python && PYTHONPATH=. pytest -ra)
                (
                    cd sdks/typescript
                    lock_sha="$(sha256sum package-lock.json | awk "{print \$1}")"
                    if [ ! -d node_modules/.bin ] || [ "$(cat node_modules/.zhuye-lock-sha 2>/dev/null || true)" != "$lock_sha" ]; then
                        find node_modules -mindepth 1 -maxdepth 1 -exec rm -rf {} + 2>/dev/null || true
                        npm install --no-save --no-audit --no-fund
                        printf "%s" "$lock_sha" > node_modules/.zhuye-lock-sha
                    fi
                    npm run typecheck
                    npm test
                )
            '
        fi
    fi
    if has_target "$targets" "win-x64"; then
        exec_in_repo "$arch" '
            set -euo pipefail
            echo "── [core/win-x64] cargo xwin check (x86_64-pc-windows-msvc) ──"
            RUSTFLAGS="-D warnings" cargo xwin check --workspace --exclude py --locked --target x86_64-pc-windows-msvc
        '
    fi
    if has_target "$targets" "win-arm64"; then
        exec_in_repo "$arch" '
            set -euo pipefail
            echo "── [core/win-arm64] cargo xwin check (aarch64-pc-windows-msvc) ──"
            RUSTFLAGS="-D warnings" cargo xwin check --workspace --exclude py --locked --target aarch64-pc-windows-msvc
        '
    fi
    exec_in_repo "$arch" 'sccache --show-stats || true'
}

[ $# -gt 0 ] || usage 1
SUBCMD="$1"
shift

ARCH="amd64"
MODE="quick"
TARGETS="all"
CLEAN_AFTER=false
DEEP=false
CLEAN_HOST=false
EXTRA_ARGS=()

while [ $# -gt 0 ]; do
    case "$1" in
        --arch)        ARCH="${2:?--arch 需要参数}"; shift 2 ;;
        --arch=*)      ARCH="${1#--arch=}"; shift ;;
        --mode)        MODE="${2:?--mode 需要参数}"; shift 2 ;;
        --mode=*)      MODE="${1#--mode=}"; shift ;;
        --targets)     TARGETS="${2:?--targets 需要参数}"; shift 2 ;;
        --targets=*)   TARGETS="${1#--targets=}"; shift ;;
        --clean-after) CLEAN_AFTER=true; shift ;;
        --deep)        DEEP=true; shift ;;
        --host)        CLEAN_HOST=true; shift ;;
        -h|--help)     usage 0 ;;
        --)            shift; EXTRA_ARGS=("$@"); break ;;
        *)             die "未知参数: $1" ;;
    esac
done

ensure_kiri_ready

case "$SUBCMD" in
    build-image)
        for a in $(expand_arches "$ARCH"); do build_image_for_arch "$a"; done
        ;;
    up)
        [ "$ARCH" != "all" ] || die "up 请指定 amd64 或 arm64"
        ensure_up "$ARCH"
        echo "✓ 容器已就绪: zhuye-ci-${REPO_NAME}-${ARCH}"
        ;;
    down)
        for a in $(expand_arches "$ARCH"); do
            compose_cmd "$a" down --remove-orphans >/dev/null 2>&1 || true
            echo "✓ 已停止并移除容器（保留持久化卷）: zhuye-ci-${REPO_NAME}-${a}"
        done
        ;;
    shell)
        [ "$ARCH" != "all" ] || die "shell 请指定 amd64 或 arm64"
        ensure_up "$ARCH"
        compose_cmd "$ARCH" exec -u runner "ci-${ARCH}" bash
        ;;
    exec)
        [ "$ARCH" != "all" ] || die "exec 请指定 amd64 或 arm64"
        [ "${#EXTRA_ARGS[@]}" -gt 0 ] || die "exec 请在 -- 后传入命令"
        cmd_str="$(printf '%q ' "${EXTRA_ARGS[@]}")"
        exec_in_repo "$ARCH" "$cmd_str"
        ;;
    check)
        [ "$ARCH" != "all" ] || die "check 请指定 amd64 或 arm64"
        run_check "$ARCH" "$MODE" "$TARGETS"
        if $CLEAN_AFTER; then clean_docker_target "$ARCH" false; fi
        ;;
    pkg)
        [ "$ARCH" != "all" ] || die "pkg 请指定 amd64 或 arm64"
        exec_in_repo "$ARCH" 'set -euo pipefail; ./scripts/build.sh --dist'
        ;;
    gc)
        for a in $(expand_arches "$ARCH"); do clean_docker_target "$a" "$DEEP"; done
        if $CLEAN_HOST; then (cd "$ROOT" && make gc-deep); fi
        ;;
    *)
        die "未知子命令: ${SUBCMD}（运行 --help 查看用法）"
        ;;
esac
