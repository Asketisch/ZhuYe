#!/usr/bin/env bash
# 构建并可选打包 KMS 插件（二进制默认写至 plugins/kms/bin/<triple>/）。
# 常用参数透传至 scripts/package_plugin.sh:
#   ./scripts/build_kms_plugin.sh [--fast] [--target <triple>] [--package] [--package-universal]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec "${SCRIPT_DIR}/package_plugin.sh" --plugin kms --cargo-pkg zhuye-kms --bins zhuye-kms-server "$@"
