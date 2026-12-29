#!/usr/bin/env bash
# ── 烛夜跨平台构建脚本 ─────────────────────────────────────
# 编译 `zhuye` CLI 二进制,可选打包成平台分发包。
#
# 用法(从仓库根目录执行):
#   scripts/dist/build.sh                              # 编译(release-fast,默认,快)
#   scripts/dist/build.sh --release                    # 完整 release(LTO,体积小,慢)
#   scripts/dist/build.sh --fast                       # 同默认(release-fast,显式)
#   scripts/dist/build.sh --install                    # 编译 + 安装到 /usr/local/bin(需 sudo)
#   scripts/dist/build.sh --dist                       # 编译(release)+ 打包成平台包到 dist/
#   scripts/dist/build.sh --dist --target=<triple>     # 交叉编译 + 打包
#   scripts/dist/build.sh --dry-run                    # 只打印命令不执行
#   scripts/dist/build.sh --help
#
# 或通过 Makefile 调用:`make build` / `make install` / `make dist`
#
# --dist 打包格式(按平台自动选择):
#   macOS    → DMG(scripts/dist/build-dmg.sh,含 Finder 拖拽安装)
#   Linux    → tar.gz(scripts/dist/build-targz.sh)
#   Windows  → zip(scripts/dist/build-zip.sh)
# ────────────────────────────────────────────────────────────────────────
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# build.sh 位于 <repo>/scripts/ 下,仓库根是其上一级 —— cargo workspace
# 的 target/ 固定在仓库根,产物检查路径必须指向那里。
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BINARY_NAME="zhuye"
PACKAGE="cli"
INSTALL_DIR="/usr/local/bin"

usage() {
    cat <<EOF
用法: $(basename "$0") [OPTIONS]

选项:
  --release          完整 release profile(LTO,codegen-units=1,体积小)
                     默认: release-fast(无 LTO,增量编译快)
  --fast             显式用 release-fast profile(等同默认)
  --install          编译 + 安装到 ${INSTALL_DIR}/(需 sudo)
  --dist             编译(release)+ 打包成平台分发包到 dist/
  --target=TRIPLE    指定 rustc target(交叉编译,如 x86_64-unknown-linux-gnu)
  --dry-run          只打印命令不实际执行
  -h, --help         显示本帮助

--dist 各平台打包格式:
  macOS    → DMG(Finder 拖拽安装)
  Linux    → tar.gz
  Windows  → zip

示例:
  scripts/dist/build.sh                                  # 快速编译(开发循环)
  scripts/dist/build.sh --release --install              # 正式版 + 全局安装
  scripts/dist/build.sh --dist                           # 打包当前平台分发包
  scripts/dist/build.sh --dist --target=x86_64-unknown-linux-gnu  # 交叉编译 Linux 包
EOF
}

# ── 默认值 ────────────────────────────────────────────────────────────
USE_FULL_RELEASE=false
DO_INSTALL=false
DO_DIST=false
DRY_RUN=false
TARGET_OVERRIDE=""

# ── 参数解析(支持 --flag value 与 --flag=value 两种形式)─────────────
while [[ $# -gt 0 ]]; do
    arg="$1"
    case "$arg" in
        --release)  USE_FULL_RELEASE=true; shift ;;
        --fast)     USE_FULL_RELEASE=false; shift ;;
        --install)  DO_INSTALL=true; shift ;;
        --dist)     DO_DIST=true; shift ;;
        --dry-run)  DRY_RUN=true; shift ;;
        --target)   TARGET_OVERRIDE="${2:?--target requires a value}"; shift 2 ;;
        --target=*) TARGET_OVERRIDE="${arg#--target=}"; shift ;;
        -h|--help)  usage; exit 0 ;;
        *)          echo "未知选项: $1" >&2; usage; exit 1 ;;
    esac
done

# ── 辅助:打印 + 执行(尊重 DRY_RUN)──────────────────────────────────
run() {
    # 修复原因/依据：移除 eval "$@" 防止路径含空格/元字符时被 shell 二次展开或注入。
    printf '+'
    printf ' %q' "$@"
    printf '\n'
    if ! $DRY_RUN; then
        "$@"
    fi
}

# ── OS 检测 ───────────────────────────────────────────────────────────
OS_NAME="$(uname -s)"
case "$OS_NAME" in
    Darwin)         PLATFORM="macos" ;;
    Linux)          PLATFORM="linux" ;;
    MINGW*|MSYS*|CYGWIN*) PLATFORM="windows" ;;
    *)
        echo "不支持的 OS: $OS_NAME" >&2
        echo "烛夜可在 macOS / Linux / Windows(Git Bash)上构建。" >&2
        exit 1
        ;;
esac

# ── profile 决策 ──────────────────────────────────────────────────────
# --dist 强制用 release(分发要小体积);否则用 release-fast(开发快)
if $DO_DIST; then
    PROFILE="release"
    CARGO_PROFILE_ARGS=(--release)
    BIN_SUBDIR="release"
elif $USE_FULL_RELEASE; then
    PROFILE="release"
    CARGO_PROFILE_ARGS=(--release)
    BIN_SUBDIR="release"
else
    PROFILE="release-fast"
    CARGO_PROFILE_ARGS=(--profile release-fast)
    BIN_SUBDIR="release-fast"
fi

# ── target 参数(交叉编译)────────────────────────────────────────────
# 支持 cargo-zigbuild 的 glibc 版本后缀（如 aarch64-unknown-linux-gnu.2.35）：
# 传给 cargo 的保留原始 --target，产物目录与打包三元组去掉后缀归一化。
CARGO_SUBCMD="${ZHUYE_CARGO_SUBCMD:-build}"
if [[ ! "$CARGO_SUBCMD" =~ ^[a-zA-Z0-9_-]+$ ]]; then
    echo "✗ 非法 ZHUYE_CARGO_SUBCMD: ${CARGO_SUBCMD}" >&2
    exit 1
fi
TARGET_ARGS=()
TARGET_SUBDIR=""
TARGET_DIR_TRIPLE=""
PACK_PLATFORM="$PLATFORM"
if [[ -n "$TARGET_OVERRIDE" ]]; then
    TARGET_ARGS=(--target "$TARGET_OVERRIDE")
    TARGET_DIR_TRIPLE="${TARGET_OVERRIDE}"
    if [[ "$TARGET_DIR_TRIPLE" =~ ^(.+-linux-(gnu|musl))\.[0-9]+(\.[0-9]+)*$ ]]; then
        TARGET_DIR_TRIPLE="${BASH_REMATCH[1]}"
    fi
    TARGET_SUBDIR="${TARGET_DIR_TRIPLE}/"
    # 修复原因/依据：此前按宿主 PLATFORM 分发打包脚本，导致 Linux 交叉编译
    # Windows 目标时误调用 build-targz.sh；改按目标三元组派发并阻断跨平台 DMG。
    case "$TARGET_DIR_TRIPLE" in
        *apple-darwin*) PACK_PLATFORM="macos" ;;
        *windows*)      PACK_PLATFORM="windows" ;;
        *linux*)        PACK_PLATFORM="linux" ;;
    esac
fi

if $DO_DIST && [[ "$PACK_PLATFORM" == "macos" && "$PLATFORM" != "macos" ]]; then
    echo "✗ DMG 打包依赖 hdiutil/osascript，必须在 macOS 宿主执行（target=${TARGET_DIR_TRIPLE}）" >&2
    exit 1
fi

# 二进制产物路径（交叉编译 Windows 目标时优先匹配 .exe 后缀）
BIN_PATH="${REPO_ROOT}/target/${TARGET_SUBDIR}${BIN_SUBDIR}/${BINARY_NAME}"
if [[ "$PACK_PLATFORM" == "windows" ]]; then
    if [[ -e "${BIN_PATH}.exe" || ! -e "${BIN_PATH}" ]]; then
        BIN_PATH="${BIN_PATH}.exe"
    fi
fi

echo "── 烛夜构建 ──────────────────────────────────────"
echo "宿主平台:      $PLATFORM ($OS_NAME)"
echo "目标打包平台:  $PACK_PLATFORM"
echo "cargo 子命令:  $CARGO_SUBCMD"
echo "profile:       $PROFILE"
echo "target:        ${TARGET_OVERRIDE:-<host>}"
echo "dist:          $DO_DIST"
echo "install:       $DO_INSTALL"
echo "dry-run:       $DRY_RUN"
echo "───────────────────────────────────────────────────────────"

# ── 工具链检查 ────────────────────────────────────────────────────────
need_cmd() {
    command -v "$1" >/dev/null 2>&1 || {
        echo "缺少必需工具: $1" >&2
        exit 1
    }
}
need_cmd cargo
need_cmd rustc

# ── 编译 ──────────────────────────────────────────────────────────────
echo "→ 编译 ${BINARY_NAME} (${PROFILE}, cargo ${CARGO_SUBCMD}) ..."
CARGO_CMD=(cargo "${CARGO_SUBCMD}" "${CARGO_PROFILE_ARGS[@]}")
if [[ ${#TARGET_ARGS[@]} -gt 0 ]]; then
    CARGO_CMD+=("${TARGET_ARGS[@]}")
fi
CARGO_CMD+=(-p "${PACKAGE}")
run "${CARGO_CMD[@]}"

# ── 安装分支 ──────────────────────────────────────────────────────────
if $DO_INSTALL; then
    if ! $DRY_RUN && [[ ! -e "${BIN_PATH}" ]]; then
        echo "✗ 编译产物不存在: ${BIN_PATH}" >&2
        exit 1
    fi
    echo "→ 安装到 ${INSTALL_DIR}/${BINARY_NAME} ..."
    if [[ ! -w "${INSTALL_DIR}" ]]; then
        run sudo install -m 0755 "${BIN_PATH}" "${INSTALL_DIR}/${BINARY_NAME}"
    else
        run install -m 0755 "${BIN_PATH}" "${INSTALL_DIR}/${BINARY_NAME}"
    fi
    if ! $DRY_RUN; then
        echo ""
        echo "✓ 安装成功。运行 '${BINARY_NAME} --help' 查看子命令。"
    fi
    exit 0
fi

# ── 打包分支(--dist)─────────────────────────────────────────────────
if $DO_DIST; then
    if ! $DRY_RUN && [[ ! -e "${BIN_PATH}" ]]; then
        echo "✗ 编译产物不存在: ${BIN_PATH}" >&2
        exit 1
    fi

    # 打包参数:传 profile + 归一化后的 target 给子脚本
    DIST_SCRIPT_ARGS=(--profile "${PROFILE}")
    if [[ -n "$TARGET_DIR_TRIPLE" ]]; then
        DIST_SCRIPT_ARGS+=(--target "${TARGET_DIR_TRIPLE}")
    fi

    case "$PACK_PLATFORM" in
        macos)
            echo "→ 打包 DMG(macOS)..."
            DMG_ARGS=(--binary "${BIN_PATH}")
            # 交叉编译时同步 DMG 命名(否则包名仍是宿主架构)。
            [[ -n "${TARGET_DIR_TRIPLE}" ]] && DMG_ARGS+=(--triple "${TARGET_DIR_TRIPLE}")
            run "${REPO_ROOT}/scripts/dist/build-dmg.sh" "${DMG_ARGS[@]}"
            ;;
        linux)
            echo "→ 打包 tar.gz(Linux)..."
            run "${REPO_ROOT}/scripts/dist/build-targz.sh" "${DIST_SCRIPT_ARGS[@]}"
            ;;
        windows)
            echo "→ 打包 zip(Windows)..."
            run "${REPO_ROOT}/scripts/dist/build-zip.sh" "${DIST_SCRIPT_ARGS[@]}"
            ;;
    esac

    if ! $DRY_RUN; then
        # 修复原因/依据:verify_all.sh(verify_dist_checksums)与 release.yml 校验段均期望
        # 每个分发包在 dist/ 附带同名 `.sha256` 侧车文件(`<hex>  <filename>`);
        # 此前 build.sh --dist 未产出侧车文件导致本地/CI 校验段循环 0 次静默放行。
        if [[ -d "${REPO_ROOT}/dist" ]]; then
            (
                shopt -s nullglob
                cd "${REPO_ROOT}/dist"
                for pkg in *.dmg *.tar.gz *.zip; do
                    [[ -f "${pkg}" ]] || continue
                    if command -v sha256sum >/dev/null 2>&1; then
                        sha256sum "${pkg}" > "${pkg}.sha256"
                    elif command -v shasum >/dev/null 2>&1; then
                        shasum -a 256 "${pkg}" > "${pkg}.sha256"
                    else
                        python3 -c 'import hashlib, pathlib, sys; p = pathlib.Path(sys.argv[1]); print(hashlib.sha256(p.read_bytes()).hexdigest() + "  " + p.name)' "${pkg}" > "${pkg}.sha256"
                    fi
                done
            )
        fi
        echo ""
        echo "── 产物 ────────────────────────────────────────────────────"
        if [[ -d "${REPO_ROOT}/dist" ]]; then
            for entry in "${REPO_ROOT}"/dist/*; do
                [[ -e "$entry" ]] || continue
                size="$(du -h "$entry" 2>/dev/null | cut -f1)"
                printf "  %8s  %s\n" "$size" "$entry"
            done
        else
            echo "WARN: dist/ 目录不存在" >&2
        fi
        echo "───────────────────────────────────────────────────────────"
    else
        echo "+ generate dist/*.sha256 sidecar checksums"
    fi
    exit 0
fi

# ── 默认:仅编译 ──────────────────────────────────────────────────────
if ! $DRY_RUN; then
    echo "✓ 编译完成: ${BIN_PATH}"
fi
