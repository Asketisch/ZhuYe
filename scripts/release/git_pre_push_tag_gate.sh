#!/usr/bin/env bash
# scripts/release/git_pre_push_tag_gate.sh —— Git pre-push 发布 tag 专属守卫。
#
# 设计原则（平时零负担，只在推送发布 tag 时拦截）：
# - 普通分支推送（无 refs/tags/v* 或 refs/tags/plugin-*）直接放行，零额外耗时；
# - 仅当检测到推送发布 tag 时：
#   1. 运行 ./scripts/release/release_preflight.sh --fast（秒级纯静态门禁，不重编译）；
#   2. 解引用 tag 对应的底层 commit SHA，调用 scripts/release/check_release_ready.py
#      校验版本一致且远端 CI / docs-gate / 对应 release 演练全绿；
#   3. 确认被标记的 commit 已合入 origin/main，防本地孤立分支发版。
#
# 紧急逃生：
#   ZHUYE_SKIP_REMOTE_TAG_GATE=1 git push ...   # 仅跳过远端 gh 状态校验
#   ZHUYE_SKIP_TAG_GATE=1 git push ...          # 或 git push --no-verify 跳过整个钩子
#
# 安装到当前仓库（含 worktree）：
#   ./scripts/release/git_pre_push_tag_gate.sh --install

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

if [ "${1:-}" = "--install" ]; then
  HOOK_PATH="$(git -C "$ROOT" rev-parse --git-path hooks/pre-push)"
  mkdir -p "$(dirname "$HOOK_PATH")"
  cat > "$HOOK_PATH" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
REPO_ROOT="$(git rev-parse --show-toplevel)"
exec "$REPO_ROOT/scripts/release/git_pre_push_tag_gate.sh" "$@"
EOF
  chmod +x "$HOOK_PATH"
  echo "✅ 已安装 pre-push 发布 tag 门禁到: $HOOK_PATH"
  exit 0
fi

if [ "${ZHUYE_SKIP_TAG_GATE:-0}" = "1" ]; then
  exit 0
fi

ZERO_SHA="0000000000000000000000000000000000000000"
RELEASE_TAGS=()

# Git pre-push 从 stdin 传入: <local_ref> <local_sha> <remote_ref> <remote_sha>
while read -r _local_ref local_sha remote_ref _remote_sha; do
  [ -n "${remote_ref:-}" ] || continue
  # 删除远端 tag（local_sha 全 0）直接放行
  [ "$local_sha" != "$ZERO_SHA" ] || continue
  case "$remote_ref" in
    refs/tags/v*|refs/tags/plugin-*)
      RELEASE_TAGS+=("${remote_ref#refs/tags/}:${local_sha}")
      ;;
  esac
done

# 普通分支推送不含发布 tag：直接退出 0，不产生任何本地检查开销。
if [ "${#RELEASE_TAGS[@]}" -eq 0 ]; then
  exit 0
fi

echo
echo "🔒 检测到发布 tag 推送，执行发版严谨门禁（平时分支推送不会触发）..."

NEED_REQUIRE_LATEST=false
for entry in "${RELEASE_TAGS[@]}"; do
  tag_name="${entry%%:*}"
  case "$tag_name" in
    v*) NEED_REQUIRE_LATEST=true ;;
  esac
done

# 先做秒级本地版本/tag 命名核对，命名或版本不一致时 0.1s 内直接阻断。
for entry in "${RELEASE_TAGS[@]}"; do
  tag_name="${entry%%:*}"
  obj_sha="${entry##*:}"
  commit_sha="$(git -C "$ROOT" rev-parse --verify "${obj_sha}^{commit}")"
  python3 "$ROOT/scripts/release/check_release_ready.py" \
    --tag "$tag_name" \
    --commit "$commit_sha" \
    --skip-remote >/dev/null
done

if $NEED_REQUIRE_LATEST; then
  "$ROOT/scripts/release/release_preflight.sh" --fast --require-latest
else
  "$ROOT/scripts/release/release_preflight.sh" --fast
fi

# 检查 tagged commit 是否已进入 origin/main（若远端存在 origin/main 引用）。
git -C "$ROOT" fetch origin main --quiet 2>/dev/null || true

REMOTE_FLAG=()
if [ "${ZHUYE_SKIP_REMOTE_TAG_GATE:-0}" = "1" ]; then
  echo "WARN: 已设置 ZHUYE_SKIP_REMOTE_TAG_GATE=1，跳过远端 GitHub Actions 绿灯校验。"
  REMOTE_FLAG+=(--skip-remote)
fi

# 修复原因：macOS 自带 bash 3.2 在 set -u 下展开空数组 "${ARR[@]}" 报 unbound variable
# （bash 4.4+ 才修复），会把正常发版的 pre-push 门禁误杀。改用条件展开语法，
# bash 3.2 与 5.x 行为一致：数组为空时整体省略，非空时逐词展开。
for entry in "${RELEASE_TAGS[@]}"; do
  tag_name="${entry%%:*}"
  obj_sha="${entry##*:}"
  # annotated tag 的 local_sha 是 tag 对象，必须解引用成底层 commit SHA 才能查 Actions。
  commit_sha="$(git -C "$ROOT" rev-parse --verify "${obj_sha}^{commit}")"

  if [ "${ZHUYE_SKIP_REMOTE_TAG_GATE:-0}" != "1" ] \
    && git -C "$ROOT" rev-parse --verify --quiet refs/remotes/origin/main >/dev/null; then
    if ! git -C "$ROOT" merge-base --is-ancestor "$commit_sha" refs/remotes/origin/main; then
      echo "FAIL: tag $tag_name 指向的 commit (${commit_sha:0:12}) 尚未合入并推送到 origin/main。" >&2
      echo "请先使用 ./scripts/release/create_tag.sh --prepare 推送 main 并等待演练全绿后再推 tag。" >&2
      exit 1
    fi
  fi

  python3 "$ROOT/scripts/release/check_release_ready.py" \
    --tag "$tag_name" \
    --commit "$commit_sha" \
    ${REMOTE_FLAG[@]+"${REMOTE_FLAG[@]}"}
done

echo "✅ 发布 tag 门禁全部通过，允许推送。"
