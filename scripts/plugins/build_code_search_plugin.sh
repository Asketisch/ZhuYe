#!/usr/bin/env bash
# 构建并可选打包 code-search 插件（二进制写至 plugins/code-search/bin/<triple>/）。
#
# 用法:
#   ./scripts/plugins/build_code_search_plugin.sh [--fast] [--target <triple>] [--package] [--coidx-bin-dir <dir>]
#
# 说明:
#   - zhuye-code-search-server 必建（支持 Remote HTTP 与 Local stdio 双模式）；
#   - 当传入 --coidx-bin-dir <dir> 时，会采用原子替换把该目录下的
#     coidx-mcp-server 与 coidx-build-index 一并落盘到 bin/<triple>/，
#     方便 Local 模式完全离线即装即用；未传时跳过（运行时仍可通过
#     [plugins.config.code-search].bin_dir / ZHUYE_COIDX_BIN_DIR / PATH 探测）。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

COIDX_BIN_DIR=""
TARGET=""
PASS_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --coidx-bin-dir)
      COIDX_BIN_DIR="${2:?--coidx-bin-dir 需要目录路径}"
      shift 2
      ;;
    --coidx-bin-dir=*)
      COIDX_BIN_DIR="${1#*=}"
      shift
      ;;
    --target)
      TARGET="${2:?--target 需要目标 triple}"
      PASS_ARGS+=("$1" "$2")
      shift 2
      ;;
    --target=*)
      TARGET="${1#*=}"
      PASS_ARGS+=("$1")
      shift
      ;;
    *)
      PASS_ARGS+=("$1")
      shift
      ;;
  esac
done

# 探测目标 triple（若未显式传入 --target，则取当前宿主 triple）
if [[ -z "$TARGET" ]]; then
  TARGET="$(rustc -vV 2>/dev/null | sed -n 's/^host: //p' || true)"
  if [[ -z "$TARGET" ]]; then
    case "$(uname -s)-$(uname -m)" in
      Darwin-arm64) TARGET="aarch64-apple-darwin" ;;
      Darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
      Linux-x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
      Linux-aarch64|Linux-arm64) TARGET="aarch64-unknown-linux-gnu" ;;
      MINGW*-x86_64|MSYS*-x86_64|CYGWIN*-x86_64) TARGET="x86_64-pc-windows-msvc" ;;
      *)
        echo "✗ 无法推算宿主 target triple，请显式传入 --target <triple>" >&2
        exit 1
        ;;
    esac
  fi
fi

# 先若指定了 --coidx-bin-dir，先把 coidx 二进制原子拷入 plugins/code-search/bin/<triple>/，
# 再跑 package_plugin.sh（若带 --package 也可一并检查；不过注意 package_plugin.sh 默认只打
# BINS_CSV 列出的二进制进压缩包，因此远程客户端压缩包始终保持轻量）。
if [[ -n "$COIDX_BIN_DIR" ]]; then
  if [[ ! -d "$COIDX_BIN_DIR" ]]; then
    echo "✗ --coidx-bin-dir 目录不存在: ${COIDX_BIN_DIR}" >&2
    exit 1
  fi
  EXE_SUFFIX=""
  if [[ "$TARGET" == *-windows-* ]]; then
    EXE_SUFFIX=".exe"
  fi
  DEST_DIR="${ROOT}/plugins/code-search/bin/${TARGET}"
  mkdir -p "$DEST_DIR"
  MCP_SRC="${COIDX_BIN_DIR}/coidx-mcp-server${EXE_SUFFIX}"
  if [[ ! -f "$MCP_SRC" ]]; then
    echo "✗ 缺少 coidx-mcp-server${EXE_SUFFIX}: ${MCP_SRC}" >&2
    exit 1
  fi
  # 原子替换拷贝：避免 macOS ad-hoc 签名二进制在运行期被原地覆写导致 SIGKILL。
  for bin in coidx-mcp-server coidx-build-index; do
    SRC="${COIDX_BIN_DIR}/${bin}${EXE_SUFFIX}"
    if [[ -f "$SRC" ]]; then
      DST="${DEST_DIR}/${bin}${EXE_SUFFIX}"
      TMP="${DST}.tmp.$$"
      cp "$SRC" "$TMP"
      chmod 0755 "$TMP"
      mv -f "$TMP" "$DST"
      echo "[build_code_search_plugin] 已捆绑: plugins/code-search/bin/${TARGET}/${bin}${EXE_SUFFIX}"
    fi
  done
fi

"${SCRIPT_DIR}/package_plugin.sh" --plugin code-search --cargo-pkg code-search --bins zhuye-code-search-server "${PASS_ARGS[@]}"
