#!/usr/bin/env bash
# 构建并可选打包 Computer Use 插件（固定开启 real feature：xcap + enigo + image）。
# 二进制默认写至 plugins/computer-use/bin/<triple>/。
# 常用参数透传至 scripts/package_plugin.sh:
#   ./scripts/build_computer_use_plugin.sh [--fast] [--target <triple>] [--package] [--package-universal]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "${SCRIPT_DIR}/package_plugin.sh" \
  --plugin computer-use \
  --cargo-pkg zhuye-computer-use \
  --bins zhuye-computer-use-server \
  --features real \
  "$@"
