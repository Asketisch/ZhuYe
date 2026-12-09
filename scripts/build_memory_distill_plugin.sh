#!/usr/bin/env bash
# 构建并可选打包独立发布插件 memory-distill（多平台多架构独立附件，不与主 agent 绑定发版）。
#
# 架构隔离与多平台布局：
#   - zhuye-memory-distill-hook   以 --no-default-features 构建（零 C++ 依赖，毫秒级冷启动）
#   - zhuye-memory-distill-server 按平台/参数开启 local-llm 及加速后端（Apple Silicon 默认开 metal）
#   - 产物写入 plugins/memory-distill/bin/<target-triple>/，多架构并存互不覆盖
#
# 用法：
#   ./scripts/build_memory_distill_plugin.sh [--fast] [--mock|--cpu-only|--metal|--cuda|--vulkan]
#       [--static-stdcxx] [--target <triple>] [--package] [--package-universal]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

PROFILE="release"
ACCEL=""
USE_MOCK=0
STATIC_STDCXX=0
TARGET_OVERRIDE=""
DO_PACKAGE=0
DO_PACKAGE_UNIVERSAL=0

while [[ $# -gt 0 ]]; do
  arg="$1"
  case "$arg" in
    --fast) PROFILE="release-fast"; shift ;;
    --mock) USE_MOCK=1; shift ;;
    --cpu-only) ACCEL="cpu"; shift ;;
    --metal) ACCEL="metal"; shift ;;
    --cuda) ACCEL="cuda"; shift ;;
    --vulkan) ACCEL="vulkan"; shift ;;
    --static-stdcxx) STATIC_STDCXX=1; shift ;;
    --target)
      TARGET_OVERRIDE="${2:?--target 需要指定 Rust target triple}"
      shift 2
      ;;
    --target=*)
      TARGET_OVERRIDE="${arg#--target=}"
      shift
      ;;
    --package) DO_PACKAGE=1; shift ;;
    --package-universal) DO_PACKAGE_UNIVERSAL=1; shift ;;
    -h|--help)
      sed -n '1,14p' "$0"
      exit 0
      ;;
    *)
      echo "未知参数: $arg" >&2
      exit 2
      ;;
  esac
done

HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
TARGET_TRIPLE="${TARGET_OVERRIDE:-$HOST_TRIPLE}"

EXE=""
if [[ "$TARGET_TRIPLE" == *"windows"* ]]; then
  EXE=".exe"
fi

if [[ "$USE_MOCK" -eq 0 && -z "$ACCEL" ]]; then
  if [[ "$TARGET_TRIPLE" == *"apple-darwin"* ]]; then
    if [[ "$TARGET_TRIPLE" == aarch64-* ]]; then
      ACCEL="metal"
    else
      # Intel Mac 兼容老旧 GPU/交叉编译：默认启用 cpu（仍保留 Accelerate BLAS），可显式传 --metal。
      ACCEL="cpu"
    fi
  else
    ACCEL="cpu"
  fi
fi

install_copy() {
  local src="$1" dst="$2"
  cp "$src" "$dst.tmp.install" && mv -f "$dst.tmp.install" "$dst"
}

write_sha256() {
  local file="$1"
  if command -v shasum >/dev/null 2>&1; then
    (cd "$(dirname "$file")" && shasum -a 256 "$(basename "$file")" > "$(basename "$file").sha256")
  elif command -v sha256sum >/dev/null 2>&1; then
    (cd "$(dirname "$file")" && sha256sum "$(basename "$file")" > "$(basename "$file").sha256")
  fi
}

stage_common_files() {
  local pkg_root="$1"
  mkdir -p "$pkg_root/bin" "$pkg_root/commands" "$pkg_root/hooks"
  cp plugins/memory-distill/plugin.toml "$pkg_root/"
  cp plugins/memory-distill/.mcp.json "$pkg_root/"
  cp plugins/memory-distill/README*.md "$pkg_root/"
  cp plugins/memory-distill/commands/*.md "$pkg_root/commands/"
  cp plugins/memory-distill/hooks/hooks.json "$pkg_root/hooks/"
}

BUILD_NEEDED=1
if [[ "$DO_PACKAGE_UNIVERSAL" -eq 1 && "$DO_PACKAGE" -eq 0 && -d plugins/memory-distill/bin ]]; then
  # 仅聚合已就位的 multi-arch bin/<triple>/ 目录时无需重编当前宿主。
  if find plugins/memory-distill/bin -mindepth 2 -maxdepth 2 -type f \( -name 'zhuye-memory-distill-server*' \) | grep -q .; then
    BUILD_NEEDED=0
  fi
fi

if [[ "$BUILD_NEEDED" -eq 1 ]]; then
  if [[ "$USE_MOCK" -eq 0 ]] && ! command -v cmake >/dev/null 2>&1; then
    echo "[ERROR] 启用 local-llm (llama-cpp-2) 需要 cmake，当前未检测到 cmake。" >&2
    echo "  macOS:  brew install cmake" >&2
    echo "  Ubuntu: sudo apt-get install -y cmake build-essential clang" >&2
    echo "  无 CMake 仅测协议结构可加: --mock" >&2
    exit 1
  fi

  TARGET_ARGS=()
  TARGET_DIR_PREFIX=""
  if [[ -n "$TARGET_OVERRIDE" ]]; then
    TARGET_ARGS=(--target "$TARGET_OVERRIDE")
    TARGET_DIR_PREFIX="${TARGET_OVERRIDE}/"
  fi

  # Apple 交叉编译与 CPU-only 环境变量保护：
  # 1) 上游 ggml/CMakeLists.txt 在 Apple 上默认 GGML_METAL=ON，传 --cpu-only 时必须显式关闭；
  # 2) 在 Apple Silicon runner 上交叉编译 x86_64-apple-darwin 时需透传 OSX 架构与 bindgen target。
  if [[ "$TARGET_TRIPLE" == *"apple-darwin"* ]]; then
    export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
    if [[ "$ACCEL" == "cpu" ]]; then
      export GGML_METAL=OFF
    fi
    if [[ "$TARGET_TRIPLE" == x86_64-* && "$HOST_TRIPLE" != "$TARGET_TRIPLE" ]]; then
      export CMAKE_OSX_ARCHITECTURES="${CMAKE_OSX_ARCHITECTURES:-x86_64}"
      export CMAKE_OSX_DEPLOYMENT_TARGET="${CMAKE_OSX_DEPLOYMENT_TARGET:-11.0}"
      SDK_ROOT="$(xcrun --sdk macosx --show-sdk-path 2>/dev/null || true)"
      if [[ -n "$SDK_ROOT" ]]; then
        export BINDGEN_EXTRA_CLANG_ARGS="--target=x86_64-apple-darwin -isysroot $SDK_ROOT ${BINDGEN_EXTRA_CLANG_ARGS:-}"
      else
        export BINDGEN_EXTRA_CLANG_ARGS="--target=x86_64-apple-darwin ${BINDGEN_EXTRA_CLANG_ARGS:-}"
      fi
    fi
  fi

  echo "── 1/2 构建轻量 Hook 二进制 ($TARGET_TRIPLE, 零 llama-cpp-2 依赖) ──"
  cargo build --profile "$PROFILE" ${TARGET_ARGS[@]+"${TARGET_ARGS[@]}"} -p zhuye-memory-distill --no-default-features --bin zhuye-memory-distill-hook

  echo "── 2/2 构建常驻 MCP Server ($TARGET_TRIPLE, mode=$([ "$USE_MOCK" -eq 1 ] && echo mock || echo "local-llm:$ACCEL")) ──"
  if [[ "$USE_MOCK" -eq 1 ]]; then
    cargo build --profile "$PROFILE" ${TARGET_ARGS[@]+"${TARGET_ARGS[@]}"} -p zhuye-memory-distill --no-default-features --bin zhuye-memory-distill-server
  else
    FEATURES="local-llm"
    if [[ "$ACCEL" != "cpu" ]]; then
      FEATURES="$FEATURES,$ACCEL"
    fi
    if [[ "$STATIC_STDCXX" -eq 1 ]]; then
      FEATURES="$FEATURES,static-stdcxx"
    fi
    cargo build --profile "$PROFILE" ${TARGET_ARGS[@]+"${TARGET_ARGS[@]}"} -p zhuye-memory-distill --features "$FEATURES" --bin zhuye-memory-distill-server
  fi

  BIN_DEST="plugins/memory-distill/bin/${TARGET_TRIPLE}"
  mkdir -p "$BIN_DEST"
  install_copy "target/${TARGET_DIR_PREFIX}${PROFILE}/zhuye-memory-distill-hook${EXE}" "${BIN_DEST}/zhuye-memory-distill-hook${EXE}"
  install_copy "target/${TARGET_DIR_PREFIX}${PROFILE}/zhuye-memory-distill-server${EXE}" "${BIN_DEST}/zhuye-memory-distill-server${EXE}"
  chmod +x "${BIN_DEST}/zhuye-memory-distill-hook${EXE}" "${BIN_DEST}/zhuye-memory-distill-server${EXE}" 2>/dev/null || true

  echo "构建完成: ${BIN_DEST}/"
fi

VER="$(sed -n 's/^version = "\([^"]*\)"/\1/p' plugins/memory-distill/plugin.toml | head -n 1)"

if [[ "$DO_PACKAGE" -eq 1 ]]; then
  BIN_SRC="plugins/memory-distill/bin/${TARGET_TRIPLE}"
  STAGE_DIR="$(mktemp -d)"
  PKG_ROOT="$STAGE_DIR/memory-distill"
  stage_common_files "$PKG_ROOT"
  mkdir -p "$PKG_ROOT/bin/${TARGET_TRIPLE}" "$ROOT/dist"
  cp "${BIN_SRC}/zhuye-memory-distill-server${EXE}" "$PKG_ROOT/bin/${TARGET_TRIPLE}/"
  cp "${BIN_SRC}/zhuye-memory-distill-hook${EXE}" "$PKG_ROOT/bin/${TARGET_TRIPLE}/"
  chmod +x "$PKG_ROOT/bin/${TARGET_TRIPLE}/zhuye-memory-distill-server${EXE}" "$PKG_ROOT/bin/${TARGET_TRIPLE}/zhuye-memory-distill-hook${EXE}" 2>/dev/null || true

  ARCHIVE_BASE="zhuye-plugin-memory-distill-${VER}-${TARGET_TRIPLE}"
  # 所有目标统一输出 .tar.gz（CLI `zhuye plugin install` 可零额外依赖直装）；Windows 额外附带 .zip 方便资源管理器手动解压。
  OUT_TGZ="$ROOT/dist/${ARCHIVE_BASE}.tar.gz"
  tar -C "$STAGE_DIR" -czf "$OUT_TGZ" memory-distill
  write_sha256 "$OUT_TGZ"
  echo "独立插件分发包已生成: $OUT_TGZ"

  if [[ -n "$EXE" ]]; then
    OUT_ZIP="$ROOT/dist/${ARCHIVE_BASE}.zip"
    (cd "$STAGE_DIR" && python3 -c "import shutil, sys; shutil.make_archive(sys.argv[1], 'zip', '.', 'memory-distill')" "${OUT_ZIP%.zip}")
    write_sha256 "$OUT_ZIP"
    echo "Windows 独立 ZIP 包已生成: $OUT_ZIP"
  fi
  rm -rf "$STAGE_DIR"
fi

if [[ "$DO_PACKAGE_UNIVERSAL" -eq 1 ]]; then
  STAGE_UNIV="$(mktemp -d)"
  PKG_UNIV="$STAGE_UNIV/memory-distill"
  stage_common_files "$PKG_UNIV"
  mkdir -p "$ROOT/dist"

  ARCH_COUNT=0
  for dir in plugins/memory-distill/bin/*/; do
    [[ -d "$dir" ]] || continue
    triple="$(basename "$dir")"
    mkdir -p "$PKG_UNIV/bin/$triple"
    cp "$dir"/zhuye-memory-distill-* "$PKG_UNIV/bin/$triple/"
    chmod +x "$PKG_UNIV/bin/$triple"/zhuye-memory-distill-* 2>/dev/null || true
    ARCH_COUNT=$((ARCH_COUNT + 1))
  done

  if [[ "$ARCH_COUNT" -eq 0 ]]; then
    rm -rf "$STAGE_UNIV"
    echo "[ERROR] plugins/memory-distill/bin/<triple>/ 下未找到任何已构建架构，无法打通用聚合包。" >&2
    exit 1
  fi

  OUT_UNIV="$ROOT/dist/zhuye-plugin-memory-distill-${VER}-universal.tar.gz"
  tar -C "$STAGE_UNIV" -czf "$OUT_UNIV" memory-distill
  write_sha256 "$OUT_UNIV"
  echo "多架构通用聚合包已生成 ($ARCH_COUNT 个目标): $OUT_UNIV"
  rm -rf "$STAGE_UNIV"
fi

echo "本地安装: zhuye plugin install plugins/memory-distill --scope user && zhuye plugin enable memory-distill@inline"
