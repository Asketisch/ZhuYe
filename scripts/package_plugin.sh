#!/usr/bin/env bash
# ── scripts/package_plugin.sh ──────────────────────────────────────────
# 独立二进制插件统一构建、多架构落盘（plugins/<name>/bin/<triple>/）
# 与独立归档（dist/zhuye-plugin-<name>-<ver>-<triple>.tar.gz / .zip /
# -universal.tar.gz）打包脚本。
#
# 支持两种工作模式:
#   1) 独立构建 + 安装/打包:
#      ./scripts/package_plugin.sh --plugin kms --package
#      ./scripts/package_plugin.sh --plugin computer-use --features real --package
#   2) 仅从已构建目录分包（供 CI 单 runner 共编多 crate 后逐插件分包）:
#      ./scripts/package_plugin.sh --plugin kms --from-target-dir target/release --target x86_64-unknown-linux-gnu --package
#   3) 仅聚合多架构通用包（扫描 plugins/<name>/bin/<triple>/）:
#      ./scripts/package_plugin.sh --plugin kms --universal-only
#
# 所有归档均为单插件独立压缩包，绝不混装其它插件文件。
# ────────────────────────────────────────────────────────────────────────
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

usage() {
  cat <<'EOF'
用法: ./scripts/package_plugin.sh --plugin <name> [OPTIONS]

必选参数:
  --plugin <name>             插件目录名（plugins/<name>/），内置映射支持:
                              kms / shell / git-tools / computer-use

可选覆盖（非内置插件名时必传 --bins 与 --cargo-pkg 或 --from-target-dir）:
  --cargo-pkg <pkg>           Cargo package 名（传给 cargo build -p）
  --bins <b1,b2,...>          逗号分隔的二进制名列表（不含 .exe 后缀）
  --features <feat1,...>      传给 cargo build --features 的特性列表
  --from-target-dir <dir>     跳过 cargo build，直接从该目录读取已编好的二进制

构建与打包控制:
  --target <triple>           目标 rustc triple（默认使用当前宿主架构）
  --fast                      使用 release-fast profile（默认 release）
  --package                   打包单平台独立归档 dist/zhuye-plugin-<name>-<ver>-<triple>.tar.gz（Windows 附带 .zip）及 .sha256
  --package-universal         汇总 plugins/<name>/bin/<triple>/ 下全部已建架构打 -universal.tar.gz 及 .sha256
  --universal-only            跳过编译与单平台安装，仅执行 --package-universal
  -h, --help                  显示本帮助

示例:
  ./scripts/package_plugin.sh --plugin kms
  ./scripts/package_plugin.sh --plugin git-tools --fast --package --package-universal
  ./scripts/package_plugin.sh --plugin shell --from-target-dir target/x86_64-unknown-linux-gnu/release --target x86_64-unknown-linux-gnu --package
EOF
}

# ── 参数解析 ─────────────────────────────────────────────────────────────
PLUGIN=""
CARGO_PKG=""
BINS_CSV=""
FEATURES=""
FROM_TARGET_DIR=""
TARGET=""
PROFILE="release"
DO_PACKAGE=false
DO_PACKAGE_UNIVERSAL=false
UNIVERSAL_ONLY=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --plugin)             PLUGIN="${2:?--plugin 需要插件名}"; shift 2 ;;
    --plugin=*)           PLUGIN="${1#*=}"; shift ;;
    --cargo-pkg)          CARGO_PKG="${2:?--cargo-pkg 需要包名}"; shift 2 ;;
    --cargo-pkg=*)        CARGO_PKG="${1#*=}"; shift ;;
    --bins)               BINS_CSV="${2:?--bins 需要逗号分隔二进制列表}"; shift 2 ;;
    --bins=*)             BINS_CSV="${1#*=}"; shift ;;
    --features)           FEATURES="${2:?--features 需要特性名}"; shift 2 ;;
    --features=*)         FEATURES="${1#*=}"; shift ;;
    --from-target-dir)    FROM_TARGET_DIR="${2:?--from-target-dir 需要目录}"; shift 2 ;;
    --from-target-dir=*)  FROM_TARGET_DIR="${1#*=}"; shift ;;
    --target)             TARGET="${2:?--target 需要目标 triple}"; shift 2 ;;
    --target=*)           TARGET="${1#*=}"; shift ;;
    --fast)               PROFILE="release-fast"; shift ;;
    --package)            DO_PACKAGE=true; shift ;;
    --package-universal)  DO_PACKAGE_UNIVERSAL=true; shift ;;
    --universal-only)     UNIVERSAL_ONLY=true; DO_PACKAGE_UNIVERSAL=true; shift ;;
    -h|--help)            usage; exit 0 ;;
    *)                    echo "未知参数: $1" >&2; usage >&2; exit 1 ;;
  esac
done

if [[ -z "$PLUGIN" ]]; then
  echo "✗ 必须指定 --plugin <name>" >&2
  usage >&2
  exit 1
fi

PLUGIN_DIR="${ROOT}/plugins/${PLUGIN}"
if [[ ! -f "${PLUGIN_DIR}/plugin.toml" ]]; then
  echo "✗ 插件 manifest 不存在: ${PLUGIN_DIR}/plugin.toml" >&2
  exit 1
fi

# ── 内置插件映射表（可用显式参数覆盖）───────────────────────────────────
resolve_builtin_defaults() {
  case "$PLUGIN" in
    kms)
      CARGO_PKG="${CARGO_PKG:-zhuye-kms}"
      BINS_CSV="${BINS_CSV:-zhuye-kms-server}"
      ;;
    shell)
      CARGO_PKG="${CARGO_PKG:-zhuye-shell}"
      BINS_CSV="${BINS_CSV:-zhuye-shell-server}"
      ;;
    git-tools)
      CARGO_PKG="${CARGO_PKG:-zhuye-git-tools}"
      BINS_CSV="${BINS_CSV:-zhuye-git-tools-server,zhuye-cp-hook}"
      ;;
    computer-use)
      CARGO_PKG="${CARGO_PKG:-zhuye-computer-use}"
      BINS_CSV="${BINS_CSV:-zhuye-computer-use-server}"
      ;;
    *)
      ;;
  esac
}
resolve_builtin_defaults

# 提取 plugin.toml 中的版本号
extract_version() {
  local ver
  ver="$(sed -n 's/^[[:space:]]*version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "${PLUGIN_DIR}/plugin.toml" | head -n 1)"
  if [[ -z "$ver" ]]; then
    echo "✗ 无法从 ${PLUGIN_DIR}/plugin.toml 解析 version" >&2
    exit 1
  fi
  echo "$ver"
}

VERSION="$(extract_version)"

# 校验插件清单文件与拷贝可选资产，排除 macOS .DS_Store 与冗余开发目录
copy_plugin_assets() {
  local dst_root="$1"
  cp "${PLUGIN_DIR}/plugin.toml" "${dst_root}/plugin.toml"
  for opt_file in .mcp.json README.md README.en.md; do
    if [[ -f "${PLUGIN_DIR}/${opt_file}" ]]; then
      cp "${PLUGIN_DIR}/${opt_file}" "${dst_root}/${opt_file}"
    fi
  done
  for opt_dir in commands hooks; do
    if [[ -d "${PLUGIN_DIR}/${opt_dir}" ]]; then
      cp -R "${PLUGIN_DIR}/${opt_dir}" "${dst_root}/${opt_dir}"
    fi
  done
  # 清理系统元数据垃圾文件，避免跨平台打包带入 .DS_Store
  find "$dst_root" -name '.DS_Store' -delete
}

write_sha256() {
  local archive_path="$1"
  local dir base
  dir="$(dirname "$archive_path")"
  base="$(basename "$archive_path")"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$dir" && sha256sum "$base" > "${base}.sha256")
  elif command -v shasum >/dev/null 2>&1; then
    (cd "$dir" && shasum -a 256 "$base" > "${base}.sha256")
  elif command -v powershell.exe >/dev/null 2>&1; then
    (cd "$dir" && powershell.exe -NoProfile -Command \
      "[IO.File]::WriteAllText('${base}.sha256', ((Get-FileHash -Algorithm SHA256 '${base}').Hash.ToLower() + '  ${base}' + [char]10))")
  else
    echo "✗ 未找到 sha256sum / shasum，无法生成校验文件" >&2
    exit 1
  fi
}

create_zip() {
  local stage_parent="$1"
  local folder_name="$2"
  local out_zip="$3"
  if command -v zip >/dev/null 2>&1; then
    (cd "$stage_parent" && zip -r -q "$out_zip" "$folder_name")
  elif command -v powershell.exe >/dev/null 2>&1; then
    local ps_src ps_dst
    ps_src="$(cygpath -w "${stage_parent}/${folder_name}" 2>/dev/null || echo "${stage_parent}/${folder_name}")"
    ps_dst="$(cygpath -w "${out_zip}" 2>/dev/null || echo "${out_zip}")"
    powershell.exe -NoProfile -Command \
      "Compress-Archive -Path '${ps_src}' -DestinationPath '${ps_dst}' -Force"
  else
    echo "✗ Windows zip 打包需要 zip 或 powershell.exe" >&2
    exit 1
  fi
}

detect_host_triple() {
  local host=""
  if command -v rustc >/dev/null 2>&1; then
    host="$(rustc -vV 2>/dev/null | sed -n 's/^host: //p' || true)"
  fi
  if [[ -n "$host" ]]; then
    echo "$host"
    return
  fi
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) echo "aarch64-apple-darwin" ;;
    Darwin-x86_64) echo "x86_64-apple-darwin" ;;
    Linux-x86_64) echo "x86_64-unknown-linux-gnu" ;;
    Linux-aarch64|Linux-arm64) echo "aarch64-unknown-linux-gnu" ;;
    MINGW*-x86_64|MSYS*-x86_64|CYGWIN*-x86_64) echo "x86_64-pc-windows-msvc" ;;
    *)
      echo "✗ 无法推算宿主 target triple，请显式指定 --target <triple>" >&2
      exit 1
      ;;
  esac
}

# ── 步骤 1：编译并原子落盘到 plugins/<name>/bin/<triple>/ ─────────────────
if ! $UNIVERSAL_ONLY; then
  if [[ -z "$BINS_CSV" ]]; then
    echo "✗ 必须指定 --bins <b1,b2,...>（未内置插件 '${PLUGIN}' 的二进制清单）" >&2
    exit 1
  fi

  HOST_TRIPLE=""
  if [[ -z "$TARGET" || -z "$FROM_TARGET_DIR" ]]; then
    HOST_TRIPLE="$(detect_host_triple)"
  fi
  if [[ -z "$TARGET" ]]; then
    TARGET="$HOST_TRIPLE"
  fi

  EXE_SUFFIX=""
  if [[ "$TARGET" == *-windows-* ]]; then
    EXE_SUFFIX=".exe"
  fi

  if [[ -n "$FROM_TARGET_DIR" ]]; then
    SOURCE_BIN_DIR="$FROM_TARGET_DIR"
    echo "[package_plugin] 复用已构建目录: ${SOURCE_BIN_DIR} (plugin=${PLUGIN}, target=${TARGET})"
  else
    if [[ -z "$CARGO_PKG" ]]; then
      echo "✗ 未指定 --from-target-dir 时必须传入 --cargo-pkg <pkg>" >&2
      exit 1
    fi

    CARGO_ARGS=(build --profile "$PROFILE" -p "$CARGO_PKG")
    if [[ "$TARGET" != "$HOST_TRIPLE" ]]; then
      CARGO_ARGS+=(--target "$TARGET")
      TARGET_SUBDIR="${TARGET}/"
    else
      TARGET_SUBDIR=""
    fi

    if [[ -n "$FEATURES" ]]; then
      CARGO_ARGS+=(--features "$FEATURES")
    fi

    # 解析二进制列表并在多 bin crate 下用 --bins（单 bin crate 用 --bin 更精准）
    IFS=',' read -r -a BIN_ARRAY <<< "$BINS_CSV"
    if [[ ${#BIN_ARRAY[@]} -eq 1 ]]; then
      CARGO_ARGS+=(--bin "${BIN_ARRAY[0]}")
    else
      for b in "${BIN_ARRAY[@]}"; do
        CARGO_ARGS+=(--bin "$b")
      done
    fi

    # 统一 macOS 最低部署目标版本，确保交叉编译产物兼容 macOS 11+
    if [[ "$TARGET" == *-apple-darwin* ]]; then
      export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
      if [[ "$TARGET" != "$HOST_TRIPLE" && -z "${SDKROOT:-}" ]] && command -v xcrun >/dev/null 2>&1; then
        export SDKROOT="$(xcrun --show-sdk-path)"
      fi
    fi

    echo "[package_plugin] cargo ${CARGO_ARGS[*]}"
    cargo "${CARGO_ARGS[@]}"

    SOURCE_BIN_DIR="${ROOT}/target/${TARGET_SUBDIR}${PROFILE}"
  fi

  DEST_BIN_DIR="${PLUGIN_DIR}/bin/${TARGET}"
  mkdir -p "$DEST_BIN_DIR"

  IFS=',' read -r -a BIN_ARRAY <<< "$BINS_CSV"
  for b in "${BIN_ARRAY[@]}"; do
    SRC_BIN="${SOURCE_BIN_DIR}/${b}${EXE_SUFFIX}"
    if [[ ! -f "$SRC_BIN" ]]; then
      echo "✗ 缺少编译产物: ${SRC_BIN}" >&2
      exit 1
    fi
    DST_BIN="${DEST_BIN_DIR}/${b}${EXE_SUFFIX}"
    TMP_BIN="${DST_BIN}.tmp.$$"
    cp "$SRC_BIN" "$TMP_BIN"
    chmod 0755 "$TMP_BIN"
    mv -f "$TMP_BIN" "$DST_BIN"
    echo "[package_plugin] 已落盘: plugins/${PLUGIN}/bin/${TARGET}/${b}${EXE_SUFFIX}"
  done
fi

# ── 步骤 2：打包单平台独立归档 ───────────────────────────────────────────
if $DO_PACKAGE; then
  mkdir -p "${ROOT}/dist"
  STAGE="$(mktemp -d "${TMPDIR:-/tmp}/zhuye-pkg-${PLUGIN}.XXXXXX")"
  trap 'rm -rf "$STAGE"' EXIT

  PKG_ROOT="${STAGE}/${PLUGIN}"
  mkdir -p "${PKG_ROOT}/bin/${TARGET}"
  copy_plugin_assets "$PKG_ROOT"

  IFS=',' read -r -a BIN_ARRAY <<< "$BINS_CSV"
  for b in "${BIN_ARRAY[@]}"; do
    BUILT_BIN="${PLUGIN_DIR}/bin/${TARGET}/${b}${EXE_SUFFIX}"
    if [[ ! -f "$BUILT_BIN" ]]; then
      echo "✗ 待打包二进制不存在: ${BUILT_BIN}" >&2
      exit 1
    fi
    cp "$BUILT_BIN" "${PKG_ROOT}/bin/${TARGET}/${b}${EXE_SUFFIX}"
    chmod 0755 "${PKG_ROOT}/bin/${TARGET}/${b}${EXE_SUFFIX}"
  done

  OUT_BASE="zhuye-plugin-${PLUGIN}-${VERSION}-${TARGET}"
  OUT_TAR="${ROOT}/dist/${OUT_BASE}.tar.gz"
  # 禁用 macOS COPYFILE 扩展属性，避免 tar 内出现 ._ 前缀文件
  COPYFILE_DISABLE=1 tar -C "$STAGE" -czf "$OUT_TAR" "$PLUGIN"
  write_sha256 "$OUT_TAR"
  echo "[package_plugin] 已打包: dist/${OUT_BASE}.tar.gz (+ .sha256)"

  if [[ "$TARGET" == *-windows-* ]]; then
    OUT_ZIP="${ROOT}/dist/${OUT_BASE}.zip"
    rm -f "$OUT_ZIP"
    create_zip "$STAGE" "$PLUGIN" "$OUT_ZIP"
    write_sha256 "$OUT_ZIP"
    echo "[package_plugin] 已打包: dist/${OUT_BASE}.zip (+ .sha256)"
  fi

  rm -rf "$STAGE"
  trap - EXIT
fi

# ── 步骤 3：聚合多架构通用包 (-universal.tar.gz) ─────────────────────────
if $DO_PACKAGE_UNIVERSAL; then
  mkdir -p "${ROOT}/dist"
  STAGE_UNIV="$(mktemp -d "${TMPDIR:-/tmp}/zhuye-univ-${PLUGIN}.XXXXXX")"
  trap 'rm -rf "$STAGE_UNIV"' EXIT

  PKG_ROOT="${STAGE_UNIV}/${PLUGIN}"
  mkdir -p "${PKG_ROOT}/bin"
  copy_plugin_assets "$PKG_ROOT"

  # 仅收集 bin/<triple>/ 子目录（忽略历史平铺文件与 .gitignore）
  TRIPLE_COUNT=0
  if [[ -d "${PLUGIN_DIR}/bin" ]]; then
    for triple_dir in "${PLUGIN_DIR}/bin"/*; do
      [[ -d "$triple_dir" ]] || continue
      triple_name="$(basename "$triple_dir")"
      mkdir -p "${PKG_ROOT}/bin/${triple_name}"
      cp -R "${triple_dir}/." "${PKG_ROOT}/bin/${triple_name}/"
      find "${PKG_ROOT}/bin/${triple_name}" -type f -exec chmod 0755 {} +
      find "${PKG_ROOT}/bin/${triple_name}" -name '.DS_Store' -delete
      TRIPLE_COUNT=$((TRIPLE_COUNT + 1))
    done
  fi

  if [[ "$TRIPLE_COUNT" -eq 0 ]]; then
    echo "✗ plugins/${PLUGIN}/bin/ 下未发现任何 <triple>/ 目录，无法打 universal 包" >&2
    exit 1
  fi

  OUT_UNIV="${ROOT}/dist/zhuye-plugin-${PLUGIN}-${VERSION}-universal.tar.gz"
  COPYFILE_DISABLE=1 tar -C "$STAGE_UNIV" -czf "$OUT_UNIV" "$PLUGIN"
  write_sha256 "$OUT_UNIV"
  echo "[package_plugin] 已打包通用聚合包（含 ${TRIPLE_COUNT} 个平台）: dist/$(basename "$OUT_UNIV") (+ .sha256)"

  rm -rf "$STAGE_UNIV"
  trap - EXIT
fi
