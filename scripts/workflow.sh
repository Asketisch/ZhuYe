#!/usr/bin/env bash
# scripts/workflow.sh —— ZhuYe 研发与发版交互总控入口（无需传参，按编号手动选方案并调用底层脚本）。
#
# 用法:
#   ./scripts/workflow.sh          # 打开交互式方案菜单（推荐）
#   ./scripts/workflow.sh --once   # 执行一次选定方案后退出（返回子脚本退出码，便于测试）
#   ./scripts/workflow.sh -h       # 显示帮助

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
ONCE=false

usage() {
    sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --once)    ONCE=true; shift ;;
        -h|--help) usage 0 ;;
        *)         echo "FAIL: 未知参数 ${1}（本脚本无需传参，直接运行 ./scripts/workflow.sh 即可）" >&2; exit 2 ;;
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

confirm_y() {
    local prompt_text="$1" ans=""
    prompt_input ans "${prompt_text} [y/N]: " "n" || return 1
    case "$ans" in
        y|Y|yes|YES) return 0 ;;
        *) echo "  → 已取消操作。"; return 1 ;;
    esac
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
    echo "  ZhuYe 研发与发版工作台（无需传参，按编号手动选择方案）"
    echo "  分支: ${branch}（${dirty}） | 版本: ${ver} | ${kiri_st}"
    echo "═══════════════════════════════════════════════════════════════"
    echo "  [1] 日常小迭代 · 本地秒级轻检      (release_preflight --fast)"
    echo "  [2] 发版前 · Docker 跨平台检验     (Kiri Linux + Windows MSVC x64/ARM64)"
    echo "  [3] 远端验证 · 触发 GitHub Actions (ci_dispatch：选分支 / 发版演练 / --watch)"
    echo "  [4] 正式发版 · 两段式打 Tag        (create_tag：--status / --prepare / --tag)"
    echo "  [5] 本机深度终检 / 容器打包校验    (本机 --standard/--full 或 docker_ci pkg)"
    echo "  [6] 清理 Rust 构建缓存             (修剪或删 target 卷，保留依赖与 sccache)"
    echo "  [7] Docker 镜像与容器运维          (build-image / shell / up / down)"
    echo "  [q] 退出"
    echo "───────────────────────────────────────────────────────────────"
}

# 打印并执行具体命令，返回子脚本实际退出码（保留失败上下文）
run_action() {
    local desc="$1"
    shift
    echo ""
    echo "▶ 方案: ${desc}"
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

pick_arch() {
    local out_var="$1" allow_all="${2:-false}" choice=""
    echo "  选择 Docker 架构:"
    echo "    1) amd64（推荐默认，覆盖 Linux x64 + Windows x64/ARM64 MSVC）"
    echo "    2) arm64（Linux aarch64）"
    if [ "$allow_all" = "true" ]; then
        echo "    3) all（amd64 + arm64）"
    fi
    prompt_input choice "  请输入编号 [默认 1]: " "1" || return 1
    case "$choice" in
        1) printf -v "$out_var" '%s' "amd64" ;;
        2) printf -v "$out_var" '%s' "arm64" ;;
        3)
            if [ "$allow_all" = "true" ]; then
                printf -v "$out_var" '%s' "all"
            else
                echo "  ! 无效选择: ${choice}"; return 1
            fi
            ;;
        *) echo "  ! 无效选择: ${choice}"; return 1 ;;
    esac
}

handle_daily_fast() {
    run_action "日常本地秒级轻检" "$ROOT/scripts/release_preflight.sh" --fast
}

handle_docker_check() {
    local sub="" arch="amd64" mode="quick" targets="all" clean="" tpick="" mpick=""
    echo ""
    echo "── [2] Docker 跨平台检验方案 ──"
    echo "  1) 跨平台快检（推荐：Linux fmt/sdk/clippy + Windows x64/ARM64 xwin check）"
    echo "  2) 本地秒级轻检 + Docker 跨平台快检 (release_preflight --fast --docker)"
    echo "  3) 容器全量门禁（nextest + doc + functional + e2e-gateway + 插件 + 双 SDK + Windows）"
    echo "  4) 自定义架构、模式与目标平台"
    echo "  b) 返回上级菜单"
    prompt_input sub "请选择 [1-4/b]: " "" || return 0
    [ "$sub" = "b" ] || [ "$sub" = "B" ] && return 0

    case "$sub" in
        1)
            pick_arch arch false || return 0
            prompt_input clean "  完成后是否修剪容器 Rust 构建缓存？(--clean-after) [y/N]: " "n" || return 0
            if [ "$clean" = "y" ] || [ "$clean" = "Y" ]; then
                run_action "Docker 跨平台快检（完事自动修剪缓存）" \
                    "$ROOT/scripts/docker_ci.sh" check --arch "$arch" --mode quick --clean-after
            else
                run_action "Docker 跨平台快检" \
                    "$ROOT/scripts/docker_ci.sh" check --arch "$arch" --mode quick
            fi
            ;;
        2)
            pick_arch arch false || return 0
            run_action "本地秒级轻检 + Docker 跨平台快检" \
                "$ROOT/scripts/release_preflight.sh" --fast --docker "--docker-arch=${arch}"
            ;;
        3)
            pick_arch arch false || return 0
            prompt_input clean "  完成后是否修剪容器 Rust 构建缓存？(--clean-after) [y/N]: " "n" || return 0
            if [ "$clean" = "y" ] || [ "$clean" = "Y" ]; then
                run_action "Docker 容器全量门禁（完事自动修剪缓存）" \
                    "$ROOT/scripts/docker_ci.sh" check --arch "$arch" --mode full --clean-after
            else
                run_action "Docker 容器全量门禁" \
                    "$ROOT/scripts/docker_ci.sh" check --arch "$arch" --mode full
            fi
            ;;
        4)
            pick_arch arch false || return 0
            prompt_input mpick "  检查模式 [1=quick(默认) / 2=full]: " "1" || return 0
            case "$mpick" in
                1) mode="quick" ;;
                2) mode="full" ;;
                *) echo "  ! 无效模式: ${mpick}"; return 0 ;;
            esac
            echo "  目标平台: 1) all(默认)  2) linux  3) win-x64  4) win-arm64  5) win-x64,win-arm64"
            prompt_input tpick "  请输入编号 [默认 1]: " "1" || return 0
            case "$tpick" in
                1) targets="all" ;;
                2) targets="linux" ;;
                3) targets="win-x64" ;;
                4) targets="win-arm64" ;;
                5) targets="win-x64,win-arm64" ;;
                *) echo "  ! 无效目标: ${tpick}"; return 0 ;;
            esac
            prompt_input clean "  完成后是否修剪容器 Rust 构建缓存？(--clean-after) [y/N]: " "n" || return 0
            if [ "$clean" = "y" ] || [ "$clean" = "Y" ]; then
                run_action "自定义 Docker 检查 (${arch}/${mode}/${targets} + clean)" \
                    "$ROOT/scripts/docker_ci.sh" check --arch "$arch" --mode "$mode" --targets "$targets" --clean-after
            else
                run_action "自定义 Docker 检查 (${arch}/${mode}/${targets})" \
                    "$ROOT/scripts/docker_ci.sh" check --arch "$arch" --mode "$mode" --targets "$targets"
            fi
            ;;
        *) echo "  ! 无效选择: ${sub}" ;;
    esac
}

handle_ci_dispatch() {
    local branch sub="" ppick=""
    branch="$(git_branch)"
    echo ""
    echo "── [3] 远端 GitHub Actions 演练方案（当前分支: ${branch}） ──"
    echo "  1) 当前分支 (${branch}) 触发 CI + docs-gate 演练并等待全绿 (--watch)"
    echo "  2) develop 分支触发 CI + docs-gate 演练并等待全绿 (--watch)"
    echo "  3) main 分支触发 CI + docs-gate 演练并等待全绿 (--watch)"
    echo "  4) main 分支触发完整发版演练并等待全绿 (--with-release --watch)"
    echo "  5) 仅 --dry-run 预览将执行的 gh 命令（不触发真实 Actions）"
    echo "  6) 当前分支 (${branch}) 仅触发不等待（后台运行）"
    echo "  b) 返回上级菜单"
    prompt_input sub "请选择 [1-6/b]: " "" || return 0
    [ "$sub" = "b" ] || [ "$sub" = "B" ] && return 0

    case "$sub" in
        1)
            confirm_y "确认向 GitHub Actions (${branch}) 派发演练" || return 0
            run_action "触发 ${branch} 演练并等待完成" "$ROOT/scripts/ci_dispatch.sh" --ref "$branch" --watch
            ;;
        2)
            confirm_y "确认向 GitHub Actions (develop) 派发演练" || return 0
            run_action "触发 develop 演练并等待完成" "$ROOT/scripts/ci_dispatch.sh" --ref develop --watch
            ;;
        3)
            confirm_y "确认向 GitHub Actions (main) 派发演练" || return 0
            run_action "触发 main 演练并等待完成" "$ROOT/scripts/ci_dispatch.sh" --ref main --watch
            ;;
        4)
            confirm_y "确认向 GitHub Actions (main) 派发含 release/release-sdks(dry-run) 的完整演练" || return 0
            run_action "触发 main 完整发版演练并等待完成" "$ROOT/scripts/ci_dispatch.sh" --ref main --with-release --watch
            ;;
        5)
            echo "  选择 Dry-run 预览方案:"
            echo "    1) 当前分支 (${branch}) CI 演练"
            echo "    2) develop 分支 CI 演练"
            echo "    3) main 分支 CI 演练"
            echo "    4) main 分支完整发版演练 (--with-release)"
            prompt_input ppick "  请输入编号 [默认 1]: " "1" || return 0
            case "$ppick" in
                1) run_action "Dry-run 预览 (${branch})" "$ROOT/scripts/ci_dispatch.sh" --ref "$branch" --watch --dry-run ;;
                2) run_action "Dry-run 预览 (develop)" "$ROOT/scripts/ci_dispatch.sh" --ref develop --watch --dry-run ;;
                3) run_action "Dry-run 预览 (main)" "$ROOT/scripts/ci_dispatch.sh" --ref main --watch --dry-run ;;
                4) run_action "Dry-run 预览 (main + release)" "$ROOT/scripts/ci_dispatch.sh" --ref main --with-release --watch --dry-run ;;
                *) echo "  ! 无效选择: ${ppick}"; return 2 ;;
            esac
            ;;
        6)
            confirm_y "确认向 GitHub Actions (${branch}) 派发（不等待完成）" || return 0
            run_action "后台触发 ${branch} 演练" "$ROOT/scripts/ci_dispatch.sh" --ref "$branch"
            ;;
        *) echo "  ! 无效选择: ${sub}" ;;
    esac
}

handle_create_tag() {
    local sub="" ver="" full_ans="n" disp_ans="n" dry_ans="n" cur_ver
    local args=()
    cur_ver="$(cargo_version)"
    echo ""
    echo "── [4] 两段式严谨发版方案（当前 Cargo 版本: ${cur_ver}） ──"
    echo "  1) 只读检查当前 HEAD 发版就绪状态 (--status)"
    echo "  2) 持续盯守当前 HEAD 远端演练直到全绿 (--status --watch)"
    echo "  3) 阶段一：发版准备 --prepare（本地终检 + 版本 bump + 提交并推 main）"
    echo "  4) 阶段二：原地打 Tag --tag（确认远端全绿后打标发布）"
    echo "  b) 返回上级菜单"
    prompt_input sub "请选择 [1-4/b]: " "" || return 0
    [ "$sub" = "b" ] || [ "$sub" = "B" ] && return 0

    case "$sub" in
        1)
            prompt_input ver "  目标版本号 [回车默认 ${cur_ver}]: " "" || return 0
            args=("$ROOT/scripts/create_tag.sh" --status)
            [ -n "$ver" ] && args+=("$ver")
            run_action "查看 HEAD 发版就绪状态" "${args[@]}"
            ;;
        2)
            prompt_input ver "  目标版本号 [回车默认 ${cur_ver}]: " "" || return 0
            args=("$ROOT/scripts/create_tag.sh" --status --watch)
            [ -n "$ver" ] && args+=("$ver")
            run_action "盯守 HEAD 远端演练直到全绿" "${args[@]}"
            ;;
        3)
            prompt_input ver "  输入新版本号（回车默认 patch 自动 +1）: " "" || return 0
            prompt_input full_ans "  本地终检使用全量模式 (--full)？[y/N]: " "n" || return 0
            prompt_input disp_ans "  推送 main 后立即触发并盯守演练 (--dispatch --watch)？[y/N]: " "n" || return 0
            prompt_input dry_ans "  是否仅演练 (--dry-run，不写文件/不推送)？[y/N]: " "n" || return 0
            args=("$ROOT/scripts/create_tag.sh" --prepare)
            [ -n "$ver" ] && args+=("$ver")
            if [ "$full_ans" = "y" ] || [ "$full_ans" = "Y" ]; then args+=(--full); fi
            if [ "$disp_ans" = "y" ] || [ "$disp_ans" = "Y" ]; then args+=(--dispatch --watch); fi
            if [ "$dry_ans" = "y" ] || [ "$dry_ans" = "Y" ]; then
                args+=(--dry-run)
                run_action "演练阶段一 --prepare" "${args[@]}"
            else
                echo "  即将执行: ${args[*]}"
                confirm_y "确认执行发版阶段一（将修改版本并推送 main）" || return 0
                run_action "执行阶段一 --prepare" "${args[@]}"
            fi
            ;;
        4)
            prompt_input ver "  输入打标版本号（回车使用 ${cur_ver}）: " "" || return 0
            prompt_input dry_ans "  是否仅演练 (--dry-run，不打真 tag/不推送)？[y/N]: " "n" || return 0
            args=("$ROOT/scripts/create_tag.sh" --tag)
            [ -n "$ver" ] && args+=("$ver")
            if [ "$dry_ans" = "y" ] || [ "$dry_ans" = "Y" ]; then
                args+=(--dry-run)
                run_action "演练阶段二 --tag" "${args[@]}"
            else
                echo "  即将执行: ${args[*]}"
                confirm_y "确认执行发版阶段二（将在 HEAD 打 tag 并推送触发正式发布）" || return 0
                run_action "执行阶段二 --tag" "${args[@]}"
            fi
            ;;
        *) echo "  ! 无效选择: ${sub}" ;;
    esac
}

handle_local_or_pkg() {
    local sub="" req="n" arch="amd64"
    local args=()
    echo ""
    echo "── [5] 本机深度终检 / 容器内打包校验 ──"
    echo "  1) 本机标准终检 (release_preflight --standard：含双 SDK 与 clippy)"
    echo "  2) 本机全量终检 (release_preflight --full：含 nextest / functional / e2e-gateway)"
    echo "  3) Kiri 容器内打包校验 (docker_ci pkg)"
    echo "  b) 返回上级菜单"
    prompt_input sub "请选择 [1-3/b]: " "" || return 0
    [ "$sub" = "b" ] || [ "$sub" = "B" ] && return 0

    case "$sub" in
        1|2)
            prompt_input req "  是否强校验插件 release_tag == \"latest\" (--require-latest)？[y/N]: " "n" || return 0
            args=("$ROOT/scripts/release_preflight.sh")
            if [ "$sub" = "1" ]; then args+=(--standard); else args+=(--full); fi
            if [ "$req" = "y" ] || [ "$req" = "Y" ]; then args+=(--require-latest); fi
            run_action "本机预检" "${args[@]}"
            ;;
        3)
            pick_arch arch false || return 0
            run_action "Docker 容器内打包 (${arch})" "$ROOT/scripts/docker_ci.sh" pkg --arch "$arch"
            ;;
        *) echo "  ! 无效选择: ${sub}" ;;
    esac
}

handle_gc() {
    local sub="" arch="all"
    echo ""
    echo "── [6] 清理 Rust 构建缓存（保留 cargo_registry / cargo_git / sccache / node_modules 卷） ──"
    echo "  1) 仅修剪容器内构建中间目录 (docker_ci gc)"
    echo "  2) 删除容器 target 卷，保留公共依赖与 sccache 卷 (docker_ci gc --deep)"
    echo "  3) 同时删除容器 target 卷与宿主机 target 缓存 (docker_ci gc --deep --host)"
    echo "  b) 返回上级菜单"
    prompt_input sub "请选择 [1-3/b]: " "" || return 0
    [ "$sub" = "b" ] || [ "$sub" = "B" ] && return 0

    pick_arch arch true || return 0
    case "$sub" in
        1)
            run_action "修剪 Docker target 构建缓存 (${arch})" "$ROOT/scripts/docker_ci.sh" gc --arch "$arch"
            ;;
        2)
            confirm_y "确认删除 ZhuYe 容器 target 卷 (${arch}，保留 registry/sccache/node_modules)" || return 0
            run_action "深度清理 Docker target 卷 (${arch})" "$ROOT/scripts/docker_ci.sh" gc --arch "$arch" --deep
            ;;
        3)
            confirm_y "确认删除 Docker target 卷并执行宿主机 make gc-deep" || return 0
            run_action "清理 Docker 与宿主机构建缓存 (${arch})" "$ROOT/scripts/docker_ci.sh" gc --arch "$arch" --deep --host
            ;;
        *) echo "  ! 无效选择: ${sub}" ;;
    esac
}

handle_docker_ops() {
    local sub="" arch="amd64"
    echo ""
    echo "── [7] Docker 镜像与容器运维 ──"
    echo "  1) 构建或更新共享镜像 (build-image)"
    echo "  2) 进入容器交互终端 (shell)"
    echo "  3) 启动后台容器 (up)"
    echo "  4) 停止并移除容器 (down，保留全部持久化卷)"
    echo "  b) 返回上级菜单"
    prompt_input sub "请选择 [1-4/b]: " "" || return 0
    [ "$sub" = "b" ] || [ "$sub" = "B" ] && return 0

    case "$sub" in
        1) pick_arch arch true || return 0; run_action "构建 Docker 镜像 (${arch})" "$ROOT/scripts/docker_ci.sh" build-image --arch "$arch" ;;
        2) pick_arch arch false || return 0; run_action "打开容器交互终端 (${arch})" "$ROOT/scripts/docker_ci.sh" shell --arch "$arch" ;;
        3) pick_arch arch false || return 0; run_action "启动容器 (${arch})" "$ROOT/scripts/docker_ci.sh" up --arch "$arch" ;;
        4) pick_arch arch true || return 0; run_action "停止并移除容器 (${arch})" "$ROOT/scripts/docker_ci.sh" down --arch "$arch" ;;
        *) echo "  ! 无效选择: ${sub}" ;;
    esac
}

main_loop() {
    local choice="" next="" last_rc=0
    while true; do
        print_banner
        if ! prompt_input choice "请选择方案 [1-7/q]: " ""; then
            exit 0
        fi
        last_rc=0
        case "$choice" in
            1) handle_daily_fast || last_rc=$? ;;
            2) handle_docker_check || last_rc=$? ;;
            3) handle_ci_dispatch || last_rc=$? ;;
            4) handle_create_tag || last_rc=$? ;;
            5) handle_local_or_pkg || last_rc=$? ;;
            6) handle_gc || last_rc=$? ;;
            7) handle_docker_ops || last_rc=$? ;;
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
