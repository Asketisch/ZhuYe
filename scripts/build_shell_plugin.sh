#!/usr/bin/env bash
# 构建并可选打包 Shell 插件（二进制默认写至 plugins/shell/bin/<triple>/）。
# 常用参数透传至 scripts/package_plugin.sh:
#   ./scripts/build_shell_plugin.sh [--fast] [--target <triple>] [--package] [--package-universal]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "${SCRIPT_DIR}/package_plugin.sh" --plugin shell --cargo-pkg zhuye-shell --bins zhuye-shell-server "$@"
