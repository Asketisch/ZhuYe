#!/usr/bin/env bash
# ── scripts/dist/build-dmg.sh ──────────────────────────────────────────────
# 把 `zhuye` CLI 打包成 macOS DMG 安装镜像,用于全局安装后使用。
#
# DMG 打开后的画面(Finder 图标视图):
#
#   ┌───────────────────────────────────────┐
#   │  ZhuYe <version>                    │
#   │                                       │
#   │   ┌─────────────┐   ┌─────────────┐  │
#   │   │  zhuye    │   │ Applications │  │  ← 拖入即装
#   │   └─────────────┘   └─────────────┘  │
#   │                                       │
#   │   install.sh   uninstall.sh   README  │  ← 命令行安装脚本
#   └───────────────────────────────────────┘
#
# 安装方式(任选其一):
#   1. 图形界面:把 `zhuye` 拖到 `Applications`(装到 /Applications/zhuye.app)
#   2. 命令行(推荐,装到全局 PATH):
#        sh /Volumes/ZhuYe\\ <version>/install.sh
#      → 装到 /usr/local/bin/zhuye
#      → 加 --local 改装到 ~/.local/bin(无需 sudo)
#
# 流程(hdiutil 自带,无需 create-dmg 等第三方工具):
#   1) 准备 staging 目录(二进制 + 脚本 + Applications 软链 + README + LICENSE)
#   2) hdiutil create → UDRW(可读写)临时镜像
#   3) open 挂载 → AppleScript 设置 Finder 图标布局(写 .DS_Store)
#   4) detach → hdiutil convert → UDZO 压缩只读镜像(分发格式)
#
# 用法:
#   scripts/dist/build-dmg.sh                 # 用 target/release/zhuye
#   scripts/dist/build-dmg.sh --rebuild       # 先 cargo build --release
#   scripts/dist/build-dmg.sh --binary <path> # 指定一个预构建的 zhuye 二进制
#   scripts/dist/build-dmg.sh --open          # 打包后自动挂载预览
#
# ────────────────────────────────────────────────────────────────────────
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

# 元数据 ──────────────────────────────────────────────────────────────
APP_NAME="zhuye"
FINAL_VOL_NAME_TEMPLATE="ZhuYe {}"   # {} 占位 version
ARCH="$(uname -m)"
TARGET_TRIPLE="${ARCH}-apple-darwin"

# 版本号:优先取二进制自己报告的,失败则回退到 Cargo.toml。
extract_version() {
    local bin="$1"
    local vers
    if vers="$("${bin}" --version 2>/dev/null | awk '{print $2}')" && [[ -n "${vers}" ]]; then
        printf '%s' "${vers}"
    else
        awk -F'=' '
            /^\[workspace\.package\]/ { in_pkg=1; next }
            /^\[/ { in_pkg=0 }
            in_pkg && $1 ~ /^version[[:space:]]*$/ { gsub(/[ "]/,"",$2); print $2; exit }
        ' "${REPO_ROOT}/Cargo.toml"
    fi
}

# 参数解析 ────────────────────────────────────────────────────────────
DO_REBUILD=false
DO_OPEN=false
CUSTOM_BINARY=""
OVERRIDE_TRIPLE=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --rebuild)        DO_REBUILD=true;   shift ;;
        --open)           DO_OPEN=true;      shift ;;
        --binary)         CUSTOM_BINARY="${2:?--binary needs a path}"; shift 2 ;;
        --binary=*)       CUSTOM_BINARY="${1#*=}";                       shift ;;
        --triple)         OVERRIDE_TRIPLE="${2:?--triple needs a value}"; shift 2 ;;
        --triple=*)       OVERRIDE_TRIPLE="${1#*=}";                       shift ;;
        -h|--help)
            sed -n '2,42p' "$0"; exit 0 ;;
        *)  echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

# 交叉编译命名:--triple 覆盖默认的 <uname -m>-apple-darwin,仅影响
# DMG 包名(如 arm64 runner 上编 x86_64 产物)。
if [[ -n "${OVERRIDE_TRIPLE}" ]]; then
    TARGET_TRIPLE="${OVERRIDE_TRIPLE}"
fi

# 确定源二进制 ────────────────────────────────────────────────────────
if [[ -n "${CUSTOM_BINARY}" ]]; then
    SOURCE_BIN="${CUSTOM_BINARY}"
elif [[ "${DO_REBUILD}" == true ]]; then
    SOURCE_BIN="${REPO_ROOT}/target/release/${APP_NAME}"
    echo "→ cargo build --release -p cli ..."
    (cd "${REPO_ROOT}" && cargo build --release -p cli)
else
    SOURCE_BIN="${REPO_ROOT}/target/release/${APP_NAME}"
fi

if [[ ! -x "${SOURCE_BIN}" ]]; then
    echo "✗ Binary not found or not executable: ${SOURCE_BIN}" >&2
    echo "  Run with --rebuild, or pass --binary <path>."     >&2
    exit 1
fi
if ! file "${SOURCE_BIN}" | grep -q 'Mach-O'; then
    echo "✗ Not a Mach-O binary: ${SOURCE_BIN}" >&2
    exit 1
fi

VERSION="$(extract_version "${SOURCE_BIN}")"
if [[ -z "${VERSION}" ]]; then
    echo "✗ Could not determine version (neither binary --version nor Cargo.toml)." >&2
    exit 1
fi

# 路径 ────────────────────────────────────────────────────────────────
FINAL_VOL_NAME="ZhuYe ${VERSION}"
STAGING_DIR="$(mktemp -d -t zhuye-dmg-staging)"
RW_DMG="$(mktemp -t zhuye-rw -u).dmg"
DIST_DIR="${REPO_ROOT}/dist"
DMG_NAME="${APP_NAME}-${VERSION}-${TARGET_TRIPLE}.dmg"
DMG_PATH="${DIST_DIR}/${DMG_NAME}"
VOL_MOUNT="/Volumes/${FINAL_VOL_NAME}"

# 清理逻辑:无论成功失败,把临时目录 / RW dmg / 挂载点都拆掉。
cleanup() {
    set +e
    if mount | grep -q "on ${VOL_MOUNT} "; then
        hdiutil detach "${VOL_MOUNT}" -force -quiet
    elif [[ -d "${VOL_MOUNT}" ]]; then
        hdiutil detach "${VOL_MOUNT}" -force -quiet
    fi
    [[ -f "${RW_DMG}" ]] && rm -f "${RW_DMG}"
    rm -rf "${STAGING_DIR}"
}
trap cleanup EXIT

echo "→ Staging DMG contents at ${STAGING_DIR} ..."

# ── 1. 准备 staging 内容 ────────────────────────────────────────────

# (a) 二进制本体(放最外层,可直接 ./zhuye 运行 / 拖入 Applications)
cp "${SOURCE_BIN}" "${STAGING_DIR}/${APP_NAME}"
chmod +x "${STAGING_DIR}/${APP_NAME}"

# (b) install.sh:全局安装到 /usr/local/bin(或 ~/.local/bin)
cat > "${STAGING_DIR}/install.sh" <<'INSTALL_EOF'
#!/usr/bin/env bash
# ZhuYe 全局安装脚本(随 DMG 分发)。
# 默认装到 /usr/local/bin(需要 sudo);用 --local 装到 ~/.local/bin(无需 sudo)。
set -euo pipefail

INSTALL_DIR="/usr/local/bin"
BIN_NAME="zhuye"
SUDO=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --local)
            INSTALL_DIR="${HOME}/.local/bin"
            shift ;;
        --install-dir)
            INSTALL_DIR="${2:?}"
            shift 2 ;;
        -y|--yes) shift ;;
        -h|--help)
            echo "Usage: install.sh [--local|--install-dir <dir>] [-y]"
            exit 0 ;;
        *) echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

# 找二进制:DMG 挂载点 / 脚本所在目录
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
SRC="${SCRIPT_DIR}/${BIN_NAME}"
if [[ ! -x "${SRC}" ]]; then
    echo "✗ ${BIN_NAME} not found next to install.sh (${SCRIPT_DIR})" >&2
    exit 1
fi

# /usr/local/bin 通常需要 root;~/.local/bin 不需要。
if [[ "${INSTALL_DIR}" == /usr/local/bin ]] && [[ ! -w "${INSTALL_DIR}" ]]; then
    SUDO="sudo"
fi
mkdir -p "${INSTALL_DIR}" 2>/dev/null || ${SUDO} mkdir -p "${INSTALL_DIR}"

echo "→ Installing ${BIN_NAME} → ${INSTALL_DIR}/${BIN_NAME}"
if [[ -n "${SUDO}" ]]; then
    ${SUDO} install -m 0755 "${SRC}" "${INSTALL_DIR}/${BIN_NAME}"
else
    install -m 0755 "${SRC}" "${INSTALL_DIR}/${BIN_NAME}"
fi

# ~/.local/bin 需要确保在 PATH 里
if [[ "${INSTALL_DIR}" == "${HOME}/.local/bin" ]]; then
    case ":${PATH}:" in
        *":${INSTALL_DIR}:"*) ;;
        *)
            for rc in "${HOME}/.zshrc" "${HOME}/.bashrc"; do
                [[ -f "${rc}" ]] || continue
                if ! grep -q "export PATH=\"${INSTALL_DIR}:\$PATH\"" "${rc}"; then
                    printf '\n# Added by ZhuYe installer\nexport PATH="%s:$PATH"\n' "${INSTALL_DIR}" >> "${rc}"
                    echo "→ Added ${INSTALL_DIR} to PATH in $(basename "${rc}")"
                fi
            done
            export PATH="${INSTALL_DIR}:${PATH}"
            ;;
    esac
fi

# 健康检查
if command -v "${BIN_NAME}" >/dev/null 2>&1; then
    echo ""
    echo "✓ Installed: $(${BIN_NAME} --version)"
    echo "  Location:  $(command -v "${BIN_NAME}")"
    echo ""
    echo "  Run '${BIN_NAME} exec \"hello\"' for a headless run, or '${BIN_NAME} --help' for all subcommands."
else
    echo ""
    echo "✓ Installed to ${INSTALL_DIR}/${BIN_NAME}"
    echo "  (start a new shell or open a new terminal tab to get it on PATH)"
fi
INSTALL_EOF
chmod +x "${STAGING_DIR}/install.sh"

# (c) 卸载脚本(uninstall.sh)
cat > "${STAGING_DIR}/uninstall.sh" <<'UNINSTALL_EOF'
#!/usr/bin/env bash
# 卸载全局安装的 ZhuYe CLI。
set -euo pipefail
BIN_NAME="zhuye"
REMOVED=0

for dir in /usr/local/bin "${HOME}/.local/bin"; do
    target="${dir}/${BIN_NAME}"
    if [[ -f "${target}" ]]; then
        if [[ -w "${dir}" ]]; then
            rm -f "${target}"
        else
            sudo rm -f "${target}"
        fi
        echo "→ Removed ${target}"
        REMOVED=1
    fi
done

# 顺手提示用户数据目录(默认不删,避免误删配置 / 会话历史)
echo ""
echo "Note: user data remains in ~/.zhuye/ (config, sessions, plugins)."
echo "      To wipe it: rm -rf ~/.zhuye"
[[ "${REMOVED}" == 1 ]] || echo "(nothing to remove in /usr/local/bin or ~/.local/bin)"
UNINSTALL_EOF
chmod +x "${STAGING_DIR}/uninstall.sh"

# (d) Applications 软链(拖拽安装目标)—— 用 -srcfolder 一并打进 DMG
ln -sf /Applications "${STAGING_DIR}/Applications"

# (e) README.txt — DMG 打开后用户第一眼看到的说明
case "${TARGET_TRIPLE}" in
    aarch64-apple-darwin*)
        PLATFORM_NOTICE="本包仅适用于 macOS arm64 (Apple Silicon)。Intel Mac 请使用 x86_64 包;Linux 请使用 tar.gz 包。"
        ;;
    x86_64-apple-darwin*)
        PLATFORM_NOTICE="本包仅适用于 macOS x86_64 (Intel)。Apple Silicon Mac 请使用 arm64 包;Linux 请使用 tar.gz 包。"
        ;;
    *)
        PLATFORM_NOTICE="本包目标三元组为 ${TARGET_TRIPLE}。"
        ;;
esac
cat > "${STAGING_DIR}/README.txt" <<README_EOF
ZhuYe ${VERSION}  (${TARGET_TRIPLE})
=========================================================

烛夜（ZhuYe）是一个 Rust 编写的 AI agent 运行时框架 CLI（headless / serve；不含 TUI）。

【安装】两种方式任选其一:

  方式 A(推荐,命令行全局安装):
    打开「终端」,执行:
      sh /Volumes/ZhuYe\\ ${VERSION}/install.sh
    默认装到 /usr/local/bin/zhuye(需要 sudo 输密码)。
    想装到不需要 sudo 的位置:
      sh /Volumes/ZhuYe\\ ${VERSION}/install.sh --local

  方式 B(图形界面):
    把 zhuye 拖到右侧的 Applications 文件夹。

【验证】安装后新开一个终端:
    zhuye --version
    zhuye --help
    zhuye exec "你好"            # 无头运行一轮并输出 JSONL 事件流
    zhuye serve                  # 启动常驻 stdio JSONL 会话服务

【首次配置】登录 LLM provider:
    zhuye login --provider anthropic
    zhuye login --provider openai
    或直接编辑 ~/.zhuye/config.toml

【插件扩展】独立插件已迁至 https://github.com/Asketisch/ZhuYe-Plugins:
    zhuye plugin install-release kms --scope user
    zhuye plugin enable kms@inline

【卸载】
    sh /Volumes/ZhuYe\\ ${VERSION}/uninstall.sh

【平台】${PLATFORM_NOTICE}

详见 https://github.com/Asketisch/ZhuYe
README_EOF

# (f) 许可证文件(LICENSE)
if [[ -f "${REPO_ROOT}/LICENSE" ]]; then
    cp "${REPO_ROOT}/LICENSE" "${STAGING_DIR}/LICENSE"
fi

# ── 2. 创建可读写 DMG ───────────────────────────────────────────────
mkdir -p "${DIST_DIR}"

# 拆掉由本脚本 RW 镜像挂出来的卷。只按 hdiutil info 的 image-path /
# image-alias 认本脚本自己的临时镜像,不碰用户自己挂载的同名 DMG。
# /var 是 /private/var 的软链,hdiutil 回显的可能是解析后的路径,比较前
# 统一去掉 /private 前缀。
detach_rw_image() {
    local dev
    while read -r dev; do
        hdiutil detach "${dev}" -force -quiet || true
    done < <(hdiutil info | awk -v target="${RW_DMG}" '
        function norm(p) { sub(/^\/private/, "", p); return p }
        /^=+$/ { by_path = 0; by_alias = 0; next }
        /^image-path[ \t]+:/ { val = $0; sub(/^[^:]*:[ \t]*/, "", val); by_path = (norm(val) == norm(target)); next }
        /^image-alias[ \t]+:/ { val = $0; sub(/^[^:]*:[ \t]*/, "", val); by_alias = (norm(val) == norm(target)); next }
        /^\/dev\// { if (by_path || by_alias) { print $1; by_path = 0; by_alias = 0 } }
    ')
}

# 瞬时失败重试壳:retry_transient <标签> <命令...>。修复原因:macOS 后台
# 服务(XProtect 等)会短暂锁住刚生成的镜像文件,hdiutil 报 "Resource
# busy";GitHub 托管 macOS runner 上是已知偶发(actions/runner-images#7522)。
# v0.1.19 的 macos-arm64 发版构建编译成功后即死在这一步,同一脚本的其余
# 矩阵任务均正常 —— 属瞬时争用而非脚本缺陷,等锁释放后重试即可恢复。
# 每次重试前拆掉可能残留的挂载,否则镜像仍处于挂载态,重建会继续 busy。
# 只用于「会新生成镜像文件」的步骤(create / convert);读操作的失败不在
# 此列,不重试。
retry_transient() {
    local label="$1"; shift
    local attempt wait_s
    for attempt in 1 2 3 4 5 6; do
        if "$@"; then
            [[ "${attempt}" -eq 1 ]] || echo "  (${label}:第 ${attempt} 次尝试成功)"
            return 0
        fi
        [[ "${attempt}" -lt 6 ]] || return 1
        wait_s=$(( 3 * 2 ** (attempt - 1) ))   # 3 / 6 / 12 / 24 / 48 秒
        echo "⚠ ${label} 失败(第 ${attempt}/6 次),清理残留挂载后 ${wait_s}s 重试 ..." >&2
        detach_rw_image
        sleep "${wait_s}"
    done
}

# 两个尝试函数都先删半成品再从头来:convert 的目标已存在会直接报「文件
# 已经存在」,带着上次的残留重试等于必然失败。
create_rw_dmg() {
    rm -f "${RW_DMG}"
    hdiutil create -srcfolder "${STAGING_DIR}" \
        -volname "${FINAL_VOL_NAME}" \
        -fs HFS+ \
        -format UDRW \
        -size "${RW_SIZE_MB}M" \
        -ov \
        "${RW_DMG}" >/dev/null
}

convert_rw_dmg() {
    rm -f "${DMG_PATH}"
    hdiutil convert "${RW_DMG}" \
        -format UDZO \
        -imagekey zlib-level=9 \
        -o "${DMG_PATH}" >/dev/null
}

echo "→ Creating read-write DMG ..."
# UDRW = 读写,后面才能挂载改 .DS_Store;最终再 convert 成 UDZO 压缩格式。
# -size 必须显式给:srcfolder 装进去后,UDRW 默认大小会等于文件总大小,没余量
# 写 .DS_Store / .fseventsd。给 staging 实际占用 + 20MiB 余量。
STAGING_SIZE_KB="$(du -sk "${STAGING_DIR}" | awk '{print $1}')"
RW_SIZE_MB=$(( (STAGING_SIZE_KB + 20480 + 1023) / 1024 ))

retry_transient "创建读写镜像" create_rw_dmg \
    || { echo "✗ hdiutil create 重试 6 次仍失败" >&2; exit 1; }

# ── 3. 挂载(用 open,通过 Finder/Desktop 协议,绕开 hdiutil attach 在某些
#       受限环境下的 EPERM)→ AppleScript 设图标布局 → 写入 .DS_Store ──
echo "→ Mounting for layout (Finder window + icon positions) ..."
open "${RW_DMG}"

# 等挂载点出现(最多 ~10s)
for _ in $(seq 1 20); do
    [[ -d "${VOL_MOUNT}" ]] && break
    sleep 0.5
done
if [[ ! -d "${VOL_MOUNT}" ]]; then
    echo "✗ Failed to mount RW dmg at ${VOL_MOUNT}" >&2
    echo "  (you may be in a restricted environment that blocks disk mounts)" >&2
    exit 1
fi

# AppleScript:打开 Finder 窗口、设为图标视图、定位主要图标。
# .DS_Store 由 Finder 写到卷根,记录窗口大小 / 视图 / 图标坐标。
# 即使 AppleScript 失败(比如 headless 环境),也只影响「图标位置」,
# DMG 内容与 install.sh 仍完全可用,所以这里不 abort 整个构建。
if ! osascript 2>/dev/null <<OSA ; then
    echo "  (warning: Finder layout skipped — DMG still usable, icons may auto-arrange)"
tell application "Finder"
    set volDisk to disk "${FINAL_VOL_NAME}"
    set win to make new Finder window to volDisk
    set current view of win to icon view
    set toolbar visible of win to false
    set statusbar visible of win to false
    set bounds of win to {100, 100, 640, 440}
    set opts to icon view options of win
    set arrangement of opts to not arranged
    set icon size of opts to 80
    try
        set position of item "zhuye"       of volDisk to {120, 160}
    end try
    try
        set position of item "Applications"  of volDisk to {420, 160}
    end try
    try
        set position of item "install.sh"    of volDisk to {120, 320}
    end try
    try
        set position of item "uninstall.sh"  of volDisk to {270, 320}
    end try
    try
        set position of item "README.txt"    of volDisk to {420, 320}
    end try
    close win
end tell
OSA
    true
fi

# 让 .DS_Store 落盘。关键点:必须先让 Finder 正常 eject,它才会把窗口
# 视图/图标坐标 flush 到卷根的 .DS_Store。直接 hdiutil detach -force 会
# 绕过 Finder 的 flush 循环,.DS_Store 写进去也会丢。这里先 Finder eject,
# 再 hdiutil detach 兜底(force,以防 Finder 已弹)。
sync
osascript -e "tell application \"Finder\" to eject disk \"${FINAL_VOL_NAME}\"" 2>/dev/null || true
# 等 Finder 真正弹完(最多 ~10s)
for _ in $(seq 1 20); do
    [[ -d "${VOL_MOUNT}" ]] || break
    sleep 0.5
done
# 兜底:若还挂着,强制卸载
[[ -d "${VOL_MOUNT}" ]] && hdiutil detach "${VOL_MOUNT}" -force -quiet

# ── 4. 转换成只读、UDZO 压缩的最终 DMG(适合分发) ───────────────────
echo "→ Converting to compressed read-only DMG ..."
retry_transient "转换压缩镜像" convert_rw_dmg \
    || { echo "✗ hdiutil convert 重试 6 次仍失败" >&2; exit 1; }

# ── 5. 校验 ────────────────────────────────────────────────────────
echo "→ Verifying DMG ..."
if ! hdiutil verify "${DMG_PATH}" >/dev/null; then
    echo "✗ DMG verification failed: ${DMG_PATH}" >&2
    exit 1
fi

DMG_SIZE_HUMAN="$(du -h "${DMG_PATH}" | awk '{print $1}')"
BIN_SIZE_HUMAN="$(du -h "${SOURCE_BIN}" | awk '{print $1}')"

echo ""
echo "✓ DMG created."
echo "  Path:   ${DMG_PATH}"
echo "  Size:   ${DMG_SIZE_HUMAN}  (binary: ${BIN_SIZE_HUMAN})"
echo "  Volume: ${FINAL_VOL_NAME}"
echo ""
echo "  Install:"
echo "    open  '${DMG_PATH}'"
echo "    sh    '/Volumes/ZhuYe ${VERSION}/install.sh'"

if [[ "${DO_OPEN}" == true ]]; then
    open "${DMG_PATH}"
fi
