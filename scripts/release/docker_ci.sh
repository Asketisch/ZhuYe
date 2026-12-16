#!/usr/bin/env bash
# scripts/release/docker_ci.sh —— ZhuYe 本仓跨平台 Docker 编译与门禁入口（基于 Kiri + Ubuntu 24.04）。
#
# 用法:
#   ./scripts/release/docker_ci.sh build-image [--arch amd64|arm64|all]
#   ./scripts/release/docker_ci.sh up          [--arch amd64|arm64]
#   ./scripts/release/docker_ci.sh down        [--arch amd64|arm64|all]
#   ./scripts/release/docker_ci.sh shell       [--arch amd64|arm64]
#   ./scripts/release/docker_ci.sh exec        [--arch amd64|arm64] -- <命令...>
#   ./scripts/release/docker_ci.sh check       [--arch amd64|arm64] [--mode quick|full] [--targets linux,win-x64,win-arm64] [--with-pkg] [--require-latest] [--clean-after]
#   ./scripts/release/docker_ci.sh pkg         [--arch amd64|arm64]
#   ./scripts/release/docker_ci.sh gc          [--arch amd64|arm64|all] [--deep] [--host]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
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
    # 修复原因: 必须重定向 </dev/null，防止 docker compose up/exec 吞掉调用方 heredoc stdin 导致后续命令空转。
    compose_cmd "$arch" up -d --no-build "$svc" </dev/null >/dev/null
    compose_cmd "$arch" exec -T -u runner "$svc" bash -lc '[ -f /usr/local/cargo/config.toml ] || cp /home/runner/.cargo/config.toml /usr/local/cargo/config.toml' </dev/null >/dev/null 2>&1 || true
}

exec_in_repo() {
    local arch="$1"
    shift
    ensure_up "$arch"
    compose_cmd "$arch" exec -T -u runner "ci-${arch}" bash -lc "$*" </dev/null
}

exec_in_repo_stdin() {
    local arch="$1"
    shift
    # 修复原因: 先完整读入 stdin 并校验非空，再执行 ensure_up；即使容器工具触碰 stdin 也绝不静默跳过命令。
    local script_body=""
    script_body="$(cat)"
    [ -n "$script_body" ] || die "exec_in_repo_stdin 收到空脚本体（疑似 stdin 被吞掉）"
    ensure_up "$arch"
    printf '%s\n' "$script_body" | compose_cmd "$arch" exec -T -u runner "ci-${arch}" env "$@" bash -ls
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
    local arch="$1" mode="$2" targets="$3" with_pkg="$4" require_latest="$5"
    echo "── ZhuYe Docker 跨平台检查: arch=${arch} | mode=${mode} | targets=${targets} | with_pkg=${with_pkg} ──"

    if has_target "$targets" "linux"; then
        exec_in_repo_stdin "$arch" \
            "ZHUYE_MODE=$mode" \
            "ZHUYE_WITH_PKG=$with_pkg" \
            "ZHUYE_REQUIRE_LATEST=$require_latest" <<'EOF'
set -euo pipefail
echo "── [core/linux] fmt + sdk docs + clippy ──"
cargo fmt --all -- --check
./scripts/release/release_sdk.sh check_docs
RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets --locked -- -D warnings

if [ "$ZHUYE_MODE" = "full" ]; then
    echo "── [core/linux-full] 全量顺序检查（单步失败不中断后续验证，末位统一汇总非零退出） ──"
    LINUX_PASSED=()
    LINUX_FAILED=()
    LINUX_RC=0
    REL_JOBS="${ZHUYE_DOCKER_RELEASE_JOBS:-2}"

    run_linux_step() {
        local step_name="$1"
        shift
        echo "── [core/linux-full] 开始: ${step_name} ──"
        if "$@"; then
            LINUX_PASSED+=("$step_name")
        else
            local rc=$?
            echo "✗ [core/linux-full] 步骤失败: ${step_name} (exit=${rc})" >&2
            LINUX_FAILED+=("${step_name}(exit=${rc})")
            LINUX_RC=1
        fi
    }

    run_docs_and_runner() {
        if [ "$ZHUYE_REQUIRE_LATEST" = "true" ]; then
            python3 scripts/release/sync_plugin_tables.py --check --require-latest
        else
            python3 scripts/release/sync_plugin_tables.py --check
        fi
        python3 -m unittest -v tests.test_release_catalog
        python3 tests/update_coverage_count.py --check
        python3 scripts/checks/check_protocol_counts.py
        python3 scripts/checks/protocol_shape.py --check
        python3 -m unittest -v tests.test_protocol_contract
        python3 scripts/checks/check_stale_doc_phrases.py
        python3 scripts/checks/check_agents_map.py
        python3 -m unittest -v \
            tests.test_runner tests.test_bench tests.test_diagnostics tests.test_eval_quality \
            tests.eval.test_policy tests.verification.test_differential \
            tests.test_cross_platform_guards tests.test_release_gate \
            tests.test_workflow_guards tests.test_dependency_mirror tests.test_verify_scripts
    }

    sync_ts_node_modules() {
        (
            cd sdks/typescript
            lock_sha="$(sha256sum package-lock.json | awk '{print $1}')"
            if [ ! -d node_modules/.bin ] || [ "$(cat node_modules/.zhuye-lock-sha 2>/dev/null || true)" != "$lock_sha" ]; then
                # 修复原因: Docker 下 node_modules 是独立挂载卷，npm ci 删目录会报 EBUSY，须先清空内容再 install；
                # 必须在 functional 之前执行，否则全新容器卷内缺 vitest 导致 sdk-ts/run.sh 失败。
                find node_modules -mindepth 1 -maxdepth 1 -exec rm -rf {} + 2>/dev/null || true
                npm install --no-save --no-audit --no-fund
                printf '%s' "$lock_sha" > node_modules/.zhuye-lock-sha
            fi
        )
    }

    run_linux_pkg() (
        # 修复原因: Kiri 容器默认 8 GiB 内存，release LTO 并发过高会 OOM（signal 9）；
        # 统一用 ZHUYE_DOCKER_RELEASE_JOBS（默认 2）限制 release 链接并发并分步修剪 build 中间目录防爆盘；
        # 整体放在子 shell 中确保 trap EXIT 在成功或失败返回时都清理临时目录。
        export CARGO_BUILD_JOBS="$REL_JOBS"
        HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
        # 修复原因: 统一沿用 RUSTFLAGS="-D warnings"，使 build.sh --dist 直接复用 release-bins 编译缓存。
        RUSTFLAGS="-D warnings" ./scripts/dist/build.sh --dist
        RUSTFLAGS="-D warnings" cargo build --release --locked -p kms -p shell -p git-tools --bins
        for p in kms shell git-tools; do
            ./scripts/plugins/package_plugin.sh --plugin "$p" --from-target-dir target/release --target "$HOST_TRIPLE" --package
        done
        ./scripts/plugins/build_computer_use_plugin.sh --package
        ./scripts/plugins/build_memory_distill_plugin.sh --cpu-only --static-stdcxx --package

        # 修复原因: release-sdks.yml 会向 sdks/python/zhuye/bin 拷贝二进制并改写 sdks/typescript/package.json，
        # 在独立临时目录执行以保证宿主绑定挂载工作区零污染。
        STAGE="$(mktemp -d)"
        trap 'rm -rf "$STAGE"' EXIT
        mkdir -p "$STAGE/py" "$STAGE/wheels" "$STAGE/ts" "$STAGE/pack"
        cp -R sdks/python/. "$STAGE/py/"
        rm -rf "$STAGE/py/zhuye/bin" "$STAGE/py/.pytest_cache" "$STAGE/py/dist"
        mkdir -p "$STAGE/py/zhuye/bin"
        cp target/release/zhuye "$STAGE/py/zhuye/bin/zhuye"
        chmod 0755 "$STAGE/py/zhuye/bin/zhuye"
        cp LICENSE "$STAGE/py/LICENSE"
        (cd "$STAGE/py" && maturin build -o "$STAGE/wheels" && maturin sdist -o "$STAGE/wheels")
        if command -v twine >/dev/null 2>&1; then
            twine check "$STAGE/wheels"/*
        fi
        WHEEL_PATH="$(ls "$STAGE/wheels"/*.whl | head -1)"
        python3 - "$WHEEL_PATH" <<'PYEOF'
import sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
assert "zhuye/bin/zhuye" in z.namelist(), "wheel 缺少内嵌二进制"
info = z.getinfo("zhuye/bin/zhuye")
assert (info.external_attr >> 16) & 0o111, "wheel 内嵌二进制缺少可执行位"
print("linux wheel 结构校验 ok:", sys.argv[1])
PYEOF
        python3 -m venv "$STAGE/venv"
        "$STAGE/venv/bin/python" -m pip install --quiet --no-index --no-deps "$WHEEL_PATH"
        "$STAGE/venv/bin/python" - <<'PYEOF'
import subprocess, zhuye
from zhuye.agent import _bundled_binary
p = _bundled_binary()
assert p, "内嵌二进制解析失败"
r = subprocess.run([p, "--version"], capture_output=True, text=True, check=True)
print("linux wheel smoke ok:", r.stdout.strip())
PYEOF

        case "$HOST_TRIPLE" in
            aarch64-*) LINUX_SLUG="linux-arm64"; LINUX_CPU="arm64" ;;
            *)         LINUX_SLUG="linux-x64";   LINUX_CPU="x64" ;;
        esac
        cp sdks/typescript/package.json sdks/typescript/package-lock.json sdks/typescript/tsconfig.json sdks/typescript/tsconfig.types.json "$STAGE/ts/"
        cp -R sdks/typescript/src sdks/typescript/tests "$STAGE/ts/"
        cp LICENSE "$STAGE/ts/LICENSE"
        ln -s /workspace/sdks/typescript/node_modules "$STAGE/ts/node_modules"
        (cd "$STAGE/ts" && npm run build)
        TS_VER="$(node -p "require('$STAGE/ts/package.json').version")"
        mkdir -p "$STAGE/npm-plat/bin"
        cp target/release/zhuye "$STAGE/npm-plat/bin/zhuye"
        chmod 0755 "$STAGE/npm-plat/bin/zhuye"
        cp LICENSE "$STAGE/npm-plat/LICENSE"
        node -e '
            const fs = require("node:fs");
            const [slug, ver, cpu, out] = process.argv.slice(1);
            fs.writeFileSync(out, JSON.stringify({
                name: `zhuye-${slug}`,
                version: ver,
                license: "Apache-2.0",
                os: ["linux"],
                cpu: [cpu],
                files: ["bin", "LICENSE"],
            }, null, 2) + "\n");
        ' "$LINUX_SLUG" "$TS_VER" "$LINUX_CPU" "$STAGE/npm-plat/package.json"
        (cd "$STAGE/npm-plat" && npm pack --pack-destination "$STAGE/pack")
        node -e '
            const fs = require("node:fs");
            const [p, slug] = process.argv.slice(1);
            const pkg = JSON.parse(fs.readFileSync(p, "utf8"));
            pkg.optionalDependencies = { [`zhuye-${slug}`]: pkg.version };
            fs.writeFileSync(p, JSON.stringify(pkg, null, 2) + "\n");
        ' "$STAGE/ts/package.json" "$LINUX_SLUG"
        (cd "$STAGE/ts" && npm pack --pack-destination "$STAGE/pack")
        mkdir -p "$STAGE/npm-smoke"
        (
            cd "$STAGE/npm-smoke"
            npm init -y >/dev/null
            npm install --offline --no-fund --no-audit "$STAGE/pack"/*.tgz
            node --input-type=module -e '
                import { execFileSync } from "node:child_process";
                const m = await import("zhuye");
                if (typeof m.ZhuyeAgent !== "function") throw new Error("ZhuyeAgent 导出缺失");
                const b = m.resolveBundledBinary();
                if (!b) throw new Error("linux 平台子包内嵌二进制解析失败");
                console.log("linux npm tgz smoke ok:", execFileSync(b, ["--version"]).toString().trim());
            '
        )
        rm -rf "$STAGE"
        trap - EXIT
    )

    run_linux_step "docs-gate+runner-tests" run_docs_and_runner
    run_linux_step "cargo-check" env RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --locked
    run_linux_step "nextest" env RUSTFLAGS="-D warnings" cargo nextest run --workspace --all-targets --no-fail-fast
    run_linux_step "doctest" env RUSTFLAGS="-D warnings" cargo test --workspace --doc
    run_linux_step "cross-platform-lib" env ZHUYE_MODEL=mock RUSTFLAGS="-D warnings" cargo test -p tools -p config -p core -p rollout -p shell --lib
    run_linux_step "env-lock-stress" bash tests/rust/env_lock_stress.sh
    run_linux_step "aux-bins" env CARGO_BUILD_JOBS="$REL_JOBS" RUSTFLAGS="-D warnings" cargo build --locked -p mcp -p lsp -p eval
    run_linux_step "native-python" env CARGO_BUILD_JOBS="$REL_JOBS" RUSTFLAGS="-D warnings" ./tests/run_all.sh native-python

    # 修复原因: 先完成复用 target/debug 缓存的 aux-bins 与 native-python 再清理 debug 中间目录，
    # 并对齐 RUSTFLAGS="-D warnings" 与 CARGO_BUILD_JOBS 限流，避免重编整棵依赖树及触发 Kiri 8 GiB OOM（exit=255）。
    rm -rf /workspace/target/debug/build /workspace/target/debug/incremental /tmp/zhuye-* /tmp/pytest-of-* 2>/dev/null || true

    run_linux_step "ts-node-modules" sync_ts_node_modules
    run_linux_step "release-bins" env CARGO_BUILD_JOBS="$REL_JOBS" RUSTFLAGS="-D warnings" cargo build --release --locked -p cli -p kms -p computer-use -p browser -p shell -p git-tools -p memory-distill -p code-search --bins
    run_linux_step "examples" env CARGO_BUILD_JOBS="$REL_JOBS" RUSTFLAGS="-D warnings" bash tests/rust/examples_e2e.sh
    rm -rf /workspace/target/release/examples 2>/dev/null || true
    run_linux_step "functional" env ZHUYE_FUNCTIONAL_DELEGATED="examples env-stress native-python" ./tests/run_all.sh functional
    rm -rf /tmp/zhuye-* /tmp/pytest-of-* 2>/dev/null || true
    run_linux_step "e2e-gateway" ./tests/run_all.sh e2e-gateway
    rm -rf /tmp/zhuye-* /tmp/pytest-of-* 2>/dev/null || true

    if [ "$ZHUYE_WITH_PKG" = "true" ]; then
        run_linux_step "linux-pkg" run_linux_pkg
    fi

    rm -rf /workspace/target/debug/build /workspace/target/debug/incremental /workspace/target/release/build /workspace/target/release/incremental /workspace/target/release/examples /tmp/zhuye-* /tmp/pytest-of-* 2>/dev/null || true

    echo "── [core/linux-full] 分项汇总: 通过 ${#LINUX_PASSED[@]} / 失败 ${#LINUX_FAILED[@]} ──"
    if [ "${#LINUX_PASSED[@]}" -gt 0 ]; then
        printf '  [PASS] %s\n' "${LINUX_PASSED[@]}"
    fi
    if [ "${#LINUX_FAILED[@]}" -gt 0 ]; then
        printf '  [FAIL] %s\n' "${LINUX_FAILED[@]}"
        if ! ([ -r /sys/kernel/security/lsm ] && grep -qw landlock /sys/kernel/security/lsm 2>/dev/null); then
            echo "  ⚠ 环境诊断: 当前容器内核未启用 Landlock LSM（/sys/kernel/security/lsm 缺失 landlock），且无特权容器禁用 userns(bwrap)，x86_64 Rosetta 下 glibc posix_spawnp 对不存在命令返回 127；GitHub Actions ubuntu-latest 原生具备上述内核能力。按反假绿纪律仍返回失败。" >&2
        fi
        exit "$LINUX_RC"
    fi
fi
EOF
    fi

    if has_target "$targets" "win-x64"; then
        exec_in_repo_stdin "$arch" \
            "ZHUYE_MODE=$mode" \
            "ZHUYE_WITH_PKG=$with_pkg" <<'EOF'
set -euo pipefail
if [ "$ZHUYE_MODE" = "full" ]; then
    echo "── [core/win-x64] cargo xwin check --all-targets (x86_64-pc-windows-msvc) ──"
    RUSTFLAGS="-D warnings" cargo xwin check --workspace --exclude py --all-targets --locked --target x86_64-pc-windows-msvc
else
    echo "── [core/win-x64] cargo xwin check (x86_64-pc-windows-msvc) ──"
    RUSTFLAGS="-D warnings" cargo xwin check --workspace --exclude py --locked --target x86_64-pc-windows-msvc
fi
if [ "$ZHUYE_WITH_PKG" = "true" ]; then
    echo "── [core/win-x64] cargo xwin build --release + 插件打包校验 ──"
    CARGO_BUILD_JOBS="${ZHUYE_DOCKER_RELEASE_JOBS:-2}" RUSTFLAGS="-D warnings" cargo xwin build --release --locked --target x86_64-pc-windows-msvc -p cli -p kms -p shell -p git-tools --bins
    CARGO_BUILD_JOBS="${ZHUYE_DOCKER_RELEASE_JOBS:-2}" RUSTFLAGS="-D warnings" cargo xwin build --release --locked --target x86_64-pc-windows-msvc -p computer-use --features real --bins
    for p in kms shell git-tools computer-use; do
        ./scripts/plugins/package_plugin.sh --plugin "$p" --from-target-dir target/x86_64-pc-windows-msvc/release --target x86_64-pc-windows-msvc --package
    done
fi
rm -rf /workspace/target/x86_64-pc-windows-msvc/*/build /workspace/target/x86_64-pc-windows-msvc/*/incremental 2>/dev/null || true
EOF
    fi

    if has_target "$targets" "win-arm64"; then
        exec_in_repo_stdin "$arch" \
            "ZHUYE_MODE=$mode" \
            "ZHUYE_WITH_PKG=$with_pkg" <<'EOF'
set -euo pipefail
(
    # 修复原因: cargo-xwin 默认注入 /imsvc（仅 clang-cl 识别），而 ring v0.17.14 在
    # aarch64-pc-windows-msvc 下强制切到 GNU clang 编 .S 汇编并拒收 /imsvc；
    # 在隔离 subshell 中将 /imsvc 替换为 -Xclang -internal-isystem -Xclang，既能同时被
    # clang 与 clang-cl 识别，又保持 Clang 内置头文件优先于 WinSDK，避免 aws-lc-sys 冲突与环境变量泄漏。
    eval "$(cargo xwin env --target aarch64-pc-windows-msvc 2>/dev/null | grep -v '^unset')"
    export CFLAGS_aarch64_pc_windows_msvc="${CFLAGS_aarch64_pc_windows_msvc//\/imsvc /-Xclang -internal-isystem -Xclang }"
    export CXXFLAGS_aarch64_pc_windows_msvc="${CXXFLAGS_aarch64_pc_windows_msvc//\/imsvc /-Xclang -internal-isystem -Xclang }"
    export CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS="${CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS} -D warnings"
    if [ "$ZHUYE_MODE" = "full" ]; then
        echo "── [core/win-arm64] cargo xwin check --all-targets (aarch64-pc-windows-msvc) ──"
        cargo check --workspace --exclude py --all-targets --locked --target aarch64-pc-windows-msvc
    else
        echo "── [core/win-arm64] cargo xwin check (aarch64-pc-windows-msvc) ──"
        cargo check --workspace --exclude py --locked --target aarch64-pc-windows-msvc
    fi
    if [ "$ZHUYE_WITH_PKG" = "true" ]; then
        echo "── [core/win-arm64] cargo xwin build --release + 插件打包校验 ──"
        export CARGO_BUILD_JOBS="${ZHUYE_DOCKER_RELEASE_JOBS:-2}"
        cargo build --release --locked --target aarch64-pc-windows-msvc -p cli -p kms -p shell -p git-tools --bins
        cargo build --release --locked --target aarch64-pc-windows-msvc -p computer-use --features real --bins
        for p in kms shell git-tools computer-use; do
            ./scripts/plugins/package_plugin.sh --plugin "$p" --from-target-dir target/aarch64-pc-windows-msvc/release --target aarch64-pc-windows-msvc --package
        done
    fi
)
rm -rf /workspace/target/aarch64-pc-windows-msvc/*/build /workspace/target/aarch64-pc-windows-msvc/*/incremental 2>/dev/null || true
EOF
    fi

    exec_in_repo "$arch" 'sccache --show-stats || true'
}

[ $# -gt 0 ] || usage 1
SUBCMD="$1"
shift

ARCH="amd64"
MODE="quick"
TARGETS="all"
WITH_PKG=false
REQUIRE_LATEST=false
CLEAN_AFTER=false
DEEP=false
CLEAN_HOST=false
EXTRA_ARGS=()

while [ $# -gt 0 ]; do
    case "$1" in
        --arch)           ARCH="${2:?--arch 需要参数}"; shift 2 ;;
        --arch=*)         ARCH="${1#--arch=}"; shift ;;
        --mode)           MODE="${2:?--mode 需要参数}"; shift 2 ;;
        --mode=*)         MODE="${1#--mode=}"; shift ;;
        --targets)        TARGETS="${2:?--targets 需要参数}"; shift 2 ;;
        --targets=*)      TARGETS="${1#--targets=}"; shift ;;
        --with-pkg)       WITH_PKG=true; shift ;;
        --require-latest) REQUIRE_LATEST=true; shift ;;
        --clean-after)    CLEAN_AFTER=true; shift ;;
        --deep)           DEEP=true; shift ;;
        --host)           CLEAN_HOST=true; shift ;;
        -h|--help)        usage 0 ;;
        --)               shift; EXTRA_ARGS=("$@"); break ;;
        *)                die "未知参数: $1" ;;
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
        run_check "$ARCH" "$MODE" "$TARGETS" "$WITH_PKG" "$REQUIRE_LATEST"
        if $CLEAN_AFTER; then clean_docker_target "$ARCH" false; fi
        ;;
    pkg)
        [ "$ARCH" != "all" ] || die "pkg 请指定 amd64 或 arm64"
        exec_in_repo "$ARCH" 'set -euo pipefail; ./scripts/dist/build.sh --dist'
        ;;
    gc)
        for a in $(expand_arches "$ARCH"); do clean_docker_target "$a" "$DEEP"; done
        if $CLEAN_HOST; then (cd "$ROOT" && make gc-deep); fi
        ;;
    *)
        die "未知子命令: ${SUBCMD}（运行 --help 查看用法）"
        ;;
esac
