#!/usr/bin/env bash
# 构建并可选打包 Git Tools 插件（二进制默认写至 plugins/git-tools/bin/<triple>/）。
# 常用参数透传至 scripts/plugins/package_plugin.sh:
#   ./scripts/plugins/build_git_tools_plugin.sh [--fast] [--target <triple>] [--package]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "${SCRIPT_DIR}/package_plugin.sh" --plugin git-tools --cargo-pkg git-tools --bins zhuye-git-tools-server,zhuye-cp-hook "$@"
