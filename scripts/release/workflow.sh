#!/usr/bin/env bash
# scripts/release/workflow.sh —— ZhuYe 顺序测试与跨平台预检交互工作台（直接选编号即执行，免记参数；发版打 Tag 请单独使用 create_tag.sh）。
#
# 用法:
#   ./scripts/release/workflow.sh                  # 打开直选式测试菜单（推荐）
#   ./scripts/release/workflow.sh --once           # 执行一次选定编号后退出（返回子脚本退出码）
#   ./scripts/release/workflow.sh --all [参数...]  # 直接运行顺序全量预检（透传给 verify_all.sh）
#   ./scripts/release/workflow.sh -h               # 显示帮助

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
ONCE=false

usage() {
    sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --once)    ONCE=true; shift ;;
        --all)     shift; exec "$ROOT/scripts/release/verify_all.sh" "$@" ;;
        -h|--help) usage 0 ;;
        *)         echo "FAIL: 未知参数 ${1}（直接运行 ./scripts/release/workflow.sh 选编号即可）" >&2; exit 2 ;;
    esac
done

prompt_input() {
    local var_name="$1" prompt_text="$2" default_val="${3:-}" raw=""
    printf '%s' "$prompt_text"
    if ! IFS= read -r raw; then
        echo ""
        return 1
    fi
    raw="$(printf '%s' "$raw" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
    if [ -z "$raw" ] && [ -n "$default_val" ]; then
        raw="$default_val"
    fi
    printf -v "$var_name" '%s' "$raw"
}

git_branch() {
    git -C "$ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null || echo "unknown"
}

cargo_version() {
    awk '
        /^\[workspace\.package\]/ || /^\[package\]/ { in_pkg=1; next }
        /^\[/ { in_pkg=0 }
        in_pkg {
            sub(/#.*/, "", $0)
            if ($0 ~ /^[[:space:]]*version[[:space:]]*=/) {
                gsub(/["[:space:]]/, "", $0)
                sub(/^version=/, "", $0)
                print
                exit
            }
        }
    ' "$ROOT/Cargo.toml" 2>/dev/null || echo "unknown"
}

git_dirty_summary() {
    local cnt
    cnt="$(git -C "$ROOT" status --porcelain 2>/dev/null | wc -l | tr -d ' ')"
    if [ "${cnt:-0}" = "0" ]; then
        echo "工作区干净"
    else
        echo "未提交变更 ${cnt} 项"
    fi
}

kiri_summary() {
    if command -v kiri >/dev/null 2>&1; then
        if kiri engine status >/dev/null 2>&1; then
            echo "Kiri 已就绪"
        else
            echo "Kiri 未启动（执行容器命令时会自动拉起）"
        fi
    else
        echo "Docker context=${ZHUYE_DOCKER_CONTEXT:-kiri}"
    fi
}

print_banner() {
    local branch ver dirty kiri_st
    branch="$(git_branch)"
    ver="$(cargo_version)"
    dirty="$(git_dirty_summary)"
    kiri_st="$(kiri_summary)"
    echo ""
    echo "═══════════════════════════════════════════════════════════════"
    echo "  ZhuYe 顺序测试工作台（选编号直接执行，免传参数）"
    echo "  分支: ${branch}（${dirty}） | 版本: ${ver} | ${kiri_st}"
    echo "═══════════════════════════════════════════════════════════════"
    echo "  [1] 多系统全量顺序测试 · 跑完汇总   (verify_all.sh: 静态→本机→macOS→Linux→Windows→Nightly→校验)"
    echo "  [2] 多系统 CI 门禁快检 · 遇错即停   (跳过重打包与 Nightly，失败即停)"
    echo "  [3] 本机秒级静态与文档门禁          (docs-gate + runner-tests + YAML + cargo fmt)"
    echo "  [4] 本机全量预检                    (Rust 单测 + functional + examples + 双 SDK + 网关)"
    echo "  [5] Docker 跨平台全检与打包         (Kiri amd64: Linux + Windows x64/ARM64)"
    echo "  [6] 断点续跑顺序测试                (先列 9 个阶段，选起始编号继续)"
    echo "  [7] Dry-run 预览全部 9 个顺序阶段   (只打印执行顺序，不实际运行)"
    echo "  [8] 清理 Docker Rust 构建中间缓存   (保留 cargo 依赖、sccache 与 node_modules)"
    echo "  [9] 专项测试与容器运维              (Linux ARM64 / macOS 打包 / Nightly / 容器终端 / 深度清理)"
    echo "  [q] 退出"
    echo "───────────────────────────────────────────────────────────────"
}

run_action() {
    local desc="$1"
    shift
    echo ""
    echo "▶ 执行: ${desc}"
    printf '  命令:'
    printf ' %q' "$@"
    echo ""
    echo "───────────────────────────────────────────────────────────────"
    local rc=0
    set +e
    "$@"
    rc=$?
    set -e
    echo "───────────────────────────────────────────────────────────────"
    if [ "$rc" -eq 0 ]; then
        echo "✓ 完成: ${desc}"
    else
        echo "✗ 失败（退出码 ${rc}）: ${desc}"
    fi
    return "$rc"
}

handle_resume() {
    local from_stage=""
    echo ""
    "$ROOT/scripts/release/verify_all.sh" --list
    echo "  b) 返回主菜单"
    prompt_input from_stage "请输入起始阶段编号或名称 [1-9/b]: " "" || return 0
    [ "$from_stage" = "b" ] || [ "$from_stage" = "B" ] && return 0
    [ -n "$from_stage" ] || { echo "  ! 未输入阶段，已取消。"; return 2; }
    run_action "从阶段 ${from_stage} 断点续跑（自动清理缓存，跑完汇总）" \
        "$ROOT/scripts/release/verify_all.sh" --from "$from_stage" --clean-after --keep-going
}

handle_more() {
    local sub=""
    echo ""
    echo "── [9] 专项测试与容器运维（选编号直接执行） ──"
    echo "  1) Docker Linux ARM64 全量顺序检查与打包"
    echo "  2) macOS 双架构 (arm64 + x86_64) 打包与插件校验"
    echo "  3) Nightly 离线质量门禁 (fuzz 100k / fault / lock / bench / 本地差分)"
    echo "  4) 打包产物 SHA256 与工作区洁净度校验"
    echo "  5) Docker 跨平台秒级快检 (Linux clippy/fmt + Windows x64/ARM64 check)"
    echo "  6) 进入 Docker amd64 容器交互终端 (shell)"
    echo "  7) 构建或更新 Docker amd64 镜像 (build-image)"
    echo "  8) 停止并移除 Docker 容器 (down，保留全部缓存卷)"
    echo "  9) 深度清理 Docker 与宿主机 target 缓存 (gc --deep --host)"
    echo "  b) 返回主菜单"
    prompt_input sub "请选择 [1-9/b]: " "" || return 0
    [ "$sub" = "b" ] || [ "$sub" = "B" ] && return 0

    case "$sub" in
        1) run_action "Docker Linux ARM64 全量检查与打包" "$ROOT/scripts/release/verify_all.sh" --only linux-arm64 --clean-after ;;
        2) run_action "macOS 双架构打包与插件校验" "$ROOT/scripts/release/verify_all.sh" --only macos-pkg ;;
        3) run_action "Nightly 离线质量门禁" "$ROOT/scripts/release/verify_all.sh" --only nightly ;;
        4) run_action "打包产物 SHA256 与工作区洁净度校验" "$ROOT/scripts/release/verify_all.sh" --only artifacts-verify ;;
        5) run_action "Docker 跨平台快检 (amd64)" "$ROOT/scripts/release/docker_ci.sh" check --arch amd64 --mode quick --clean-after ;;
        6) run_action "打开 Docker amd64 容器终端" "$ROOT/scripts/release/docker_ci.sh" shell --arch amd64 ;;
        7) run_action "构建 Docker amd64 镜像" "$ROOT/scripts/release/docker_ci.sh" build-image --arch amd64 ;;
        8) run_action "停止并移除 Docker 容器" "$ROOT/scripts/release/docker_ci.sh" down --arch all ;;
        9) run_action "深度清理 Docker 与宿主机 target 缓存" "$ROOT/scripts/release/docker_ci.sh" gc --arch all --deep --host ;;
        *) echo "  ! 无效选择: ${sub}"; return 2 ;;
    esac
}

main_loop() {
    local choice="" next="" last_rc=0
    while true; do
        print_banner
        if ! prompt_input choice "请选择编号 [1-9/q]: " ""; then
            exit 0
        fi
        last_rc=0
        # 修复原因: 用户期望直接选编号开跑，避免连续 y/N 参数询问；常用项预设最佳参数直达执行。
        case "$choice" in
            1) run_action "多系统全量顺序测试（跑完汇总）" "$ROOT/scripts/release/verify_all.sh" --clean-after --keep-going || last_rc=$? ;;
            2) run_action "多系统 CI 门禁快检（遇错即停）" "$ROOT/scripts/release/verify_all.sh" --ci-only --clean-after || last_rc=$? ;;
            3) run_action "本机秒级静态与文档门禁" "$ROOT/scripts/release/verify_all.sh" --only static || last_rc=$? ;;
            4) run_action "本机全量预检" "$ROOT/scripts/release/release_preflight.sh" --full || last_rc=$? ;;
            5) run_action "Docker 跨平台全检与打包 (amd64)" "$ROOT/scripts/release/docker_ci.sh" check --arch amd64 --mode full --targets all --with-pkg --clean-after || last_rc=$? ;;
            6) handle_resume || last_rc=$? ;;
            7) run_action "Dry-run 预览全部 9 个顺序阶段" "$ROOT/scripts/release/verify_all.sh" --dry-run || last_rc=$? ;;
            8) run_action "清理 Docker target 构建中间缓存" "$ROOT/scripts/release/docker_ci.sh" gc --arch all || last_rc=$? ;;
            9) handle_more || last_rc=$? ;;
            q|Q) echo "已退出。"; exit 0 ;;
            *) echo "  ! 无效选择: ${choice}" ; last_rc=2 ;;
        esac

        if $ONCE; then
            exit "$last_rc"
        fi
        echo ""
        if ! prompt_input next "按回车返回主菜单（输入 q 退出）: " ""; then
            exit 0
        fi
        case "$next" in
            q|Q) echo "已退出。"; exit 0 ;;
        esac
    done
}

main_loop