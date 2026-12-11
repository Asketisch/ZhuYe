#!/usr/bin/env bash
# 构建 Browser 接口插件 shim（zhuye-browser-server）。
#
# 本仓库已移除 third_party/agent-browser submodule，不再随仓捆绑第三方页面
# 实现二进制；本脚本仅构建浏览器控制接口与发现契约 shim（zhuye-browser-server）。
# 页面控制后端可通过桌面端（ZhuYe-Desktop）CEF 扩展、ZHUYE_BROWSER_MCP_BIN
# 或外部兼容后端提供。
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

PROFILE="release"
if [[ "${1:-}" == "--fast" ]]; then
  PROFILE="release-fast"
fi

# Windows 下 cargo 产物带 .exe 后缀（git-bash 里 uname 报 MINGW*/MSYS*）。
EXE=""
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) EXE=".exe" ;;
esac

# 原子替换拷贝：先写临时名再 mv（换目录项/新 inode）。
# 修复原因：macOS 对 ad-hoc 签名二进制，若在进程运行期间被 cp 原地覆写，
# 旧文件 inode 的签名判定失效，之后从该路径执行一律 SIGKILL。
install_copy() {
  local src="$1" dst="$2"
  cp "$src" "$dst.tmp.install" && mv -f "$dst.tmp.install" "$dst"
}

cargo build --profile "$PROFILE" -p zhuye-browser --bin zhuye-browser-server
mkdir -p plugins/browser/bin
install_copy "target/$PROFILE/zhuye-browser-server$EXE" "plugins/browser/bin/zhuye-browser-server$EXE"

echo "构建完成: plugins/browser/bin/zhuye-browser-server$EXE"
echo "安装: zhuye plugin install plugins/browser --scope user && zhuye plugin enable browser@inline"
