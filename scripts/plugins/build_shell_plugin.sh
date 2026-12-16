#!/usr/bin/env bash
# 构建并可选打包 Shell 插件（二进制默认写至 plugins/shell/bin/<triple>/）。
# 常用参数透传至 scripts/plugins/package_plugin.sh:
#   ./scripts/plugins/build_shell_plugin.sh [--fast] [--target <triple>] [--package]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "${SCRIPT_DIR}/package_plugin.sh" --plugin shell --cargo-pkg shell --bins zhuye-shell-server "$@"
