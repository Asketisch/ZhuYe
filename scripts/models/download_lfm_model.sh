#!/usr/bin/env bash
# 显式下载推荐端侧记忆沉淀模型（默认 LFM2.5-350M-QAD-Q4_0.gguf）到 ~/.zhuye/models/。
# 本脚本仅在用户显式执行时触发网络请求，不在构建/测试阶段自动运行。
#
# 用法：
#   ./scripts/models/download_lfm_model.sh [quant] [dest_dir]
#   quant 可选: QAD-Q4_0 (默认, ~209 MiB) | Q4_K_M (~219 MiB) | Q8_0 (~362 MiB)
set -euo pipefail

QUANT="${1:-QAD-Q4_0}"
ZHUYE_HOME_DIR="${ZHUYE_HOME:-$HOME/.zhuye}"
DEST_DIR="${2:-$ZHUYE_HOME_DIR/models}"

case "$QUANT" in
  QAD-Q4_0|Q4_K_M|Q5_K_M|Q6_K|Q8_0|Q4_0) ;;
  *)
    echo "不支持的量化规格: $QUANT (可选: QAD-Q4_0 / Q4_K_M / Q5_K_M / Q6_K / Q8_0 / Q4_0)" >&2
    exit 2
    ;;
esac

FILE_NAME="LFM2.5-350M-${QUANT}.gguf"
URL="https://huggingface.co/LiquidAI/LFM2.5-350M-GGUF/resolve/main/${FILE_NAME}"
DEST_PATH="${DEST_DIR}/${FILE_NAME}"

cat <<'NOTICE'
────────────────────────────────────────────────────────────
模型许可提醒：LiquidAI/LFM2.5-350M-GGUF 遵循 LFM Open License v1.0
（年营收 >= $10,000,000 USD 的商业实体无商用授权；如需商业无限制使用，
请在 config.toml 中配置其他 Apache-2.0 / MIT 协议的兼容 GGUF 模型）。
────────────────────────────────────────────────────────────
NOTICE

mkdir -p "$DEST_DIR"
TMP_PATH="${DEST_PATH}.part"
echo "正在下载 ${URL} -> ${DEST_PATH} ..."
curl -fL --progress-bar "$URL" -o "$TMP_PATH"
mv -f "$TMP_PATH" "$DEST_PATH"

if command -v shasum >/dev/null 2>&1; then
  echo "SHA-256: $(shasum -a 256 "$DEST_PATH")"
elif command -v sha256sum >/dev/null 2>&1; then
  echo "SHA-256: $(sha256sum "$DEST_PATH")"
fi

echo
echo "下载完成！请将以下配置写入 ${ZHUYE_HOME_DIR}/config.toml（CLI 与桌面端共用）："
echo
echo "[plugins.config.memory-distill]"
echo "model_path = \"${DEST_PATH}\""
