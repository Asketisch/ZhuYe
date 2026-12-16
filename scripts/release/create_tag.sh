#!/usr/bin/env bash
# scripts/release/create_tag.sh —— 两段式严谨发版入口（平时不增负，发版同 SHA 演练过再打 tag）。
#
# 用法:
#   阶段一（本地终检 + 版本 bump + 推 main，暂不打 tag）:
#     ./scripts/release/create_tag.sh --prepare [ver] [--full] [--dispatch] [--watch] [--no-push] [--dry-run] [--yes]
#
#   阶段二（校验远端全绿后原地打 v<ver> tag 并推送）:
#     ./scripts/release/create_tag.sh --tag [ver] [--skip-remote-check] [--no-push] [--dry-run] [--yes]
#
#   查看当前 HEAD 本地版本与远端演练就绪状态:
#     ./scripts/release/create_tag.sh --status [ver] [--watch] [--watch-timeout 3600]
#
# 其它选项:
#   --skip-preflight      跳过阶段一的本地 release_preflight.sh 检查
#   --skip-remote-check   阶段二跳过远端 gh Actions 全绿校验（离线/应急用）
#   --one-shot            显式沿用旧版单步 bump+tag+push（必须配合 --skip-remote-check）
#
# ⚠️ 推送 v* tag 会同时触发两条正式发布流水线:
#   - release.yml      → CLI 二进制与预编译插件发到 GitHub Release(公开)
#   - release-sdks.yml → Python SDK 发 PyPI、TS SDK 发 npm(公开且不可撤回)

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PY_PROJECT="$ROOT/sdks/python/pyproject.toml"
PY_INIT="$ROOT/sdks/python/zhuye/__init__.py"
TS_PACKAGE="$ROOT/sdks/typescript/package.json"
CARGO_TOML="$ROOT/Cargo.toml"

die() { echo "FAIL: $*" >&2; exit 1; }

# ── 四处版本号读取(与流水线 gate / release_sdk.sh 保持同一口径)──────────
cargo_version() {
  awk '/^\[workspace\.package\]/{f=1;next} /^\[/{f=0} f && /^version = /{print; exit}' \
    "$CARGO_TOML" | cut -d'"' -f2
}
python_version() {
  sed -n 's/^version = "\(.*\)"/\1/p' "$PY_PROJECT" | head -n1
}
py_init_version() {
  sed -n 's/^__version__ = "\(.*\)"/\1/p' "$PY_INIT" | head -n1
}
ts_version() {
  node -p "require('$TS_PACKAGE').version"
}
versions_consistent() {
  local c p i t
  c="$(cargo_version)"; p="$(python_version)"; i="$(py_init_version)"; t="$(ts_version)"
  [ -n "$c" ] && [ "$c" = "$p" ] && [ "$p" = "$i" ] && [ "$i" = "$t" ]
}

is_semver() {
  printf '%s' "$1" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'
}

usage() {
  sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'
  exit "${1:-0}"
}

ensure_clean_main() {
  local branch
  branch="$(git -C "$ROOT" rev-parse --abbrev-ref HEAD)"
  # 分支约束属于安全边界(不可绕过):发版必须落在 main 上，
  # 否则版本提交或 tag 会落到未合并分支，流水线拿到的代码与 main 不符。
  [ "$branch" = "main" ] || die "当前分支是 $branch —— 本脚本只能在 main 分支使用。"

  [ -z "$(git -C "$ROOT" status --porcelain)" ] \
    || die "工作区不干净 —— 发版前请先提交或暂存(stash)无关改动。"
}

sync_check_origin_main() {
  local require_exact="${1:-false}"
  if git -C "$ROOT" fetch origin main --quiet 2>/dev/null; then
    local behind ahead
    behind="$(git -C "$ROOT" rev-list --count HEAD..origin/main)"
    [ "$behind" = "0" ] || die "本地 main 落后 origin/main $behind 个提交 —— 先 git pull。"
    if [ "$require_exact" = "true" ]; then
      ahead="$(git -C "$ROOT" rev-list --count origin/main..HEAD)"
      [ "$ahead" = "0" ] || die "本地 main 领先 origin/main $ahead 个提交尚未推送 —— 请先执行 --prepare 或 git push origin main。"
    fi
  else
    if [ "$require_exact" = "true" ]; then
      die "无法 fetch origin/main（离线？）—— 阶段二需确认当前 HEAD 已推送至 origin/main；若确定已推送可改用 git push --no-verify 或离线流程。"
    fi
    echo "WARN: 无法 fetch origin(离线?)—— 跳过远端同步校验。"
  fi
}

require_versions_and_catalog() {
  versions_consistent || die "四处版本不一致 —— 先修复后再发版:
  Rust workspace: $(cargo_version)
  Python SDK:     $(python_version)
  Python __version__: $(py_init_version)
  TS SDK:         $(ts_version)"

  # 主版本发版前确保 README / 插件目录表格已同步且不存在独立 tag 覆写，
  # 避免新 Release 成为 latest 后文档里的插件下载链接仍指向旧 tag 或缺失版本。
  python3 "$ROOT/scripts/release/sync_plugin_tables.py" --check --require-latest \
    || die "插件目录表格未同步或存在非 latest 的 release_tag 覆写 —— 请修复并同步后再继续。"
}

compute_next_version() {
  local cur="$1" arg="$2" new
  if [ -n "$arg" ]; then
    new="${arg#v}"
    is_semver "$new" || die "非法版本号:$arg(应为 0.2.0 这样的三段式)"
  else
    local last="${cur##*.}"
    printf '%s' "$last" | grep -Eq '^[0-9]+$' \
      || die "当前版本 $cur 带预发布后缀,无法自动 +1 —— 请显式指定目标版本。"
    new="${cur%.*}.$((last + 1))"
  fi
  [ "$new" != "$cur" ] || die "目标版本 $new 与当前版本相同,无事可做。"
  printf '%s' "$new"
}

bump_versions_and_lock() {
  local old="$1" new="$2"
  # 与 release_sdk.sh bump 同款锚点替换:只动四处版本锚点行,不碰依赖版本。
  python3 - "$CARGO_TOML" "$PY_PROJECT" "$PY_INIT" "$TS_PACKAGE" "$old" "$new" <<'PYEOF'
import pathlib, sys

cargo, pyproject, pyinit, ts, old, new = sys.argv[1:7]

def replace_line(path, old_line, new_line, anchor=None):
    p = pathlib.Path(path)
    text = p.read_text(encoding="utf-8")
    if anchor:  # 仅限 TOML 指定段内(如 [workspace.package])
        lines, inside, done, out = text.splitlines(keepends=True), False, False, []
        for ln in lines:
            if ln.startswith("["):
                inside = ln.startswith(anchor)
            if inside and not done and ln.rstrip("\n") == old_line:
                ln, done = new_line + "\n", True
            out.append(ln)
        assert done, f"{path} 的 {anchor} 段中未找到 {old_line!r}"
        p.write_text("".join(out), encoding="utf-8")
    else:
        assert text.count(old_line) == 1, f"{path} 中 {old_line!r} 不唯一或缺失"
        p.write_text(text.replace(old_line, new_line), encoding="utf-8")

replace_line(cargo,    f'version = "{old}"',      f'version = "{new}"',      "[workspace.package]")
replace_line(pyproject, f'version = "{old}"',      f'version = "{new}"')
replace_line(pyinit,   f'__version__ = "{old}"',   f'__version__ = "{new}"')
replace_line(ts,       f'"version": "{old}"',      f'"version": "{new}"')
PYEOF

  # cargo check 全量通过顺便验证编译;lock 的版本记录随之刷新。
  cargo check --workspace --quiet 2>/dev/null

  local cur2 stale_lock
  cur2="$(cargo_version)"
  [ "$cur2" = "$new" ] && versions_consistent \
    || die "bump 后四处版本复核失败(当前 Rust workspace:$cur2,期望 $new)。"
  git -C "$ROOT" diff --quiet -- Cargo.lock \
    && die "Cargo.lock 未被刷新 —— 请手动执行 cargo check --workspace 后重试。"
  stale_lock="$(awk -v want="\"$new\"" '
    /^name = "zhuye/ { n = $3 }
    /^version = /   { if (n != "" && $3 != want) print n, $3; n = "" }
  ' "$ROOT/Cargo.lock")"
  [ -z "$stale_lock" ] || die "Cargo.lock 中 zhuye 包仍有旧版本:$stale_lock"
}

dispatch_rehearsals() {
  command -v gh >/dev/null 2>&1 || die "未检测到 gh CLI，无法自动触发演练（可手动在 GitHub Actions 触发）。"
  echo
  echo "── 触发远端 6 平台演练工作流（main 分支, dry-run）──"
  gh workflow run release.yml --ref main
  gh workflow run release-sdks.yml --ref main -f dry_run=true
  echo "✓ 已触发 release.yml 与 release-sdks.yml (dry_run=true)，CI 与 docs-gate 会由 main 推送自动触发。"
}

wait_for_release_ready() {
  local ver="$1" timeout_s="${2:-3600}" grace_s="${3:-90}"
  python3 - "$ROOT/scripts/release/check_release_ready.py" "v$ver" "$timeout_s" "$grace_s" <<'PYEOF'
import json, subprocess, sys, time

checker, tag, timeout_s, grace_s = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
deadline = time.monotonic() + timeout_s
grace_deadline = time.monotonic() + grace_s

while True:
    proc = subprocess.run(
        ["python3", checker, "--tag", tag, "--commit", "HEAD", "--json"],
        capture_output=True, text=True, check=False,
    )
    if proc.returncode == 2 or not proc.stdout.strip():
        print(proc.stderr or proc.stdout, file=sys.stderr)
        raise SystemExit(2)
    data = json.loads(proc.stdout)
    local_errors = data.get("local_errors") or []
    if local_errors:
        for e in local_errors:
            print(f"✗ {e}", file=sys.stderr)
        raise SystemExit(1)

    wfs = data.get("workflows") or []
    lines = []
    any_fail = False
    any_running = False
    any_missing = False
    for w in wfs:
        st = w.get("state")
        name = w.get("workflow")
        detail = w.get("detail") or ""
        url = w.get("url") or ""
        if st == "fail":
            any_fail = True
        elif st == "running":
            any_running = True
        elif st == "missing":
            any_missing = True
        lines.append(f"  [{st.upper():<7}] {name:<14} {detail} {url}".rstrip())

    print(f"\n[{time.strftime('%H:%M:%S')}] {tag} @ {(data.get('commit') or '')[:12]}")
    print("\n".join(lines))

    if any_fail:
        raise SystemExit(1)
    if data.get("ok"):
        print(f"✅ {tag} 全部远端工作流已通过，可执行: ./scripts/release/create_tag.sh --tag {tag}")
        raise SystemExit(0)
    if any_missing and not any_running and time.monotonic() > grace_deadline:
        print("FAIL: 部分远端工作流仍未触发，请确认推送或手动 dispatch。", file=sys.stderr)
        raise SystemExit(1)
    if time.monotonic() >= deadline:
        print("FAIL: 等待远端工作流超时。", file=sys.stderr)
        raise SystemExit(1)
    time.sleep(15)
PYEOF
}

print_next_after_prepare() {
  local ver="$1"
  echo
  echo "下一步（等待当前 HEAD 在远端 4 条工作流全绿后，再原地打 tag）:"
  if ! $DISPATCH; then
    echo "  1. 触发 6 平台演练（或在 Actions 页手动 Run workflow）:"
    echo "     gh workflow run release.yml --ref main"
    echo "     gh workflow run release-sdks.yml --ref main -f dry_run=true"
    echo "  2. 查看当前 commit 演练状态:"
  else
    echo "  1. 查看当前 commit 演练状态:"
  fi
  echo "     ./scripts/release/create_tag.sh --status $ver"
  echo "  3. 确认 4 条工作流全部 [PASS] 后，原地打 tag 发布:"
  echo "     ./scripts/release/create_tag.sh --tag $ver"
}

# ── 参数解析 -------------------------------------------------------------
MODE=""
DRY_RUN=false
NO_PUSH=false
ASSUME_YES=false
FULL_PREFLIGHT=false
SKIP_PREFLIGHT=false
SKIP_REMOTE_CHECK=false
DISPATCH=false
WATCH=false
WATCH_TIMEOUT=3600
VER_ARG=""

for arg in "$@"; do
  case "$arg" in
    --prepare)          MODE="prepare" ;;
    --tag)              MODE="tag" ;;
    --status)           MODE="status" ;;
    --one-shot)         MODE="one-shot" ;;
    --dry-run)          DRY_RUN=true ;;
    --no-push)          NO_PUSH=true ;;
    --yes|-y)           ASSUME_YES=true ;;
    --full)             FULL_PREFLIGHT=true ;;
    --skip-preflight)   SKIP_PREFLIGHT=true ;;
    --skip-remote-check) SKIP_REMOTE_CHECK=true ;;
    --dispatch)         DISPATCH=true ;;
    --watch)            WATCH=true ;;
    --watch-timeout=*)  WATCH_TIMEOUT="${arg#--watch-timeout=}" ;;
    --watch-timeout)    die "--watch-timeout 请使用 --watch-timeout=<秒>" ;;
    -h|--help)          usage 0 ;;
    -*)                 die "未知参数: ${arg}（运行 --help 查看用法）" ;;
    *) [ -z "$VER_ARG" ] || die "只能指定一个版本,已收到:$VER_ARG 与 $arg"
       VER_ARG="$arg" ;;
  esac
done

if [ -z "$MODE" ]; then
  echo "FAIL: 为防误触发未经全平台演练的 tag 发布，本脚本已拆分为两段式流程：" >&2
  echo "  1. 先提交版本 bump 到 main 并演练: ./scripts/release/create_tag.sh --prepare [ver] [--dispatch]" >&2
  echo "  2. 查看当前 HEAD 全绿状态:          ./scripts/release/create_tag.sh --status [ver]" >&2
  echo "  3. 全绿后原地打 tag 正式发布:       ./scripts/release/create_tag.sh --tag [ver]" >&2
  echo "（如确需强制单步执行，请显式传入 --one-shot --skip-remote-check）" >&2
  exit 2
fi

# ── --status：只读检查当前 HEAD 发版就绪度 ───────────────────────────────
if [ "$MODE" = "status" ]; then
  ver="${VER_ARG#v}"
  [ -n "$ver" ] || ver="$(cargo_version)"
  if $WATCH; then
    wait_for_release_ready "$ver" "$WATCH_TIMEOUT" 15
    exit $?
  fi
  python3 "$ROOT/scripts/release/check_release_ready.py" --tag "v$ver" --commit HEAD
  exit $?
fi

# ── --prepare：阶段一（本地终检 + bump + 提交 + 推 main，不打 tag）──────
if [ "$MODE" = "prepare" ]; then
  ensure_clean_main
  sync_check_origin_main false
  require_versions_and_catalog

  CUR="$(cargo_version)"
  NEW="$(compute_next_version "$CUR" "$VER_ARG")"
  git -C "$ROOT" rev-parse -q --verify "refs/tags/v$NEW" >/dev/null \
    && die "tag v$NEW 已存在 —— 换一个版本,或先清理旧 tag。"

  echo "阶段一（发版准备）: $CUR → ${NEW}（提交 main，暂不打 tag v${NEW}）"

  if $DRY_RUN; then
    echo
    echo "── dry-run: 将执行以下动作 ──"
    if $SKIP_PREFLIGHT; then
      echo "  1. (--skip-preflight) 跳过本地发布终检"
    elif $FULL_PREFLIGHT; then
      echo "  1. 运行 ./scripts/release/release_preflight.sh --full --require-latest"
    else
      echo "  1. 运行 ./scripts/release/release_preflight.sh --require-latest"
    fi
    echo "  2. bump 四处版本 ($CUR → $NEW) + cargo check --workspace 刷新 Cargo.lock"
    echo "  3. git commit -m 'build(release): 版本 bump $NEW'（不打 tag）"
    $NO_PUSH && echo "  4. (--no-push) 不推送 main" \
              || echo "  4. git push origin main"
    $DISPATCH && ! $NO_PUSH && echo "  5. 触发 release.yml 与 release-sdks.yml (dry_run=true) 远端演练"
    exit 0
  fi

  if ! $SKIP_PREFLIGHT; then
    if $FULL_PREFLIGHT; then
      "$ROOT/scripts/release/release_preflight.sh" --full --require-latest
    else
      "$ROOT/scripts/release/release_preflight.sh" --require-latest
    fi
  fi

  bump_versions_and_lock "$CUR" "$NEW"

  git -C "$ROOT" add "$CARGO_TOML" "$ROOT/Cargo.lock" "$PY_PROJECT" "$PY_INIT" "$TS_PACKAGE"
  git -C "$ROOT" commit -m "build(release): 版本 bump $NEW"
  echo
  echo "✓ 已提交 build(release): 版本 bump ${NEW}（尚未打 tag）。"

  if $NO_PUSH; then
    echo "(--no-push) 未推送 main。后续手动执行:"
    echo "  git push origin main"
    print_next_after_prepare "$NEW"
    exit 0
  fi

  if ! $ASSUME_YES; then
    read -r -p "确认推送 main 以触发 CI / 演练? 输入 yes 继续: " ans
    [ "$ans" = "yes" ] || { echo "已取消推送（版本提交保留在本地 main）。"; exit 1; }
  fi
  git -C "$ROOT" push origin main
  echo "✓ main 已推送。"

  if $DISPATCH; then
    dispatch_rehearsals
  fi
  if $WATCH; then
    wait_for_release_ready "$NEW" "$WATCH_TIMEOUT" 90
  else
    print_next_after_prepare "$NEW"
  fi
  exit 0
fi

# ── --tag：阶段二（校验远端全绿后原地打 v<ver> tag 并推送）───────────────
if [ "$MODE" = "tag" ]; then
  ensure_clean_main
  sync_check_origin_main true
  require_versions_and_catalog

  CUR="$(cargo_version)"
  if [ -n "$VER_ARG" ]; then
    TARGET="${VER_ARG#v}"
    is_semver "$TARGET" || die "非法版本号:$VER_ARG(应为 0.2.0 这样的三段式)"
    [ "$TARGET" = "$CUR" ] || die "当前版本为 $CUR 与目标 v$TARGET 不一致 —— 请先运行 ./scripts/release/create_tag.sh --prepare ${TARGET}。"
  else
    TARGET="$CUR"
  fi

  git -C "$ROOT" rev-parse -q --verify "refs/tags/v$TARGET" >/dev/null \
    && die "tag v$TARGET 已存在 —— 换一个版本,或先清理旧 tag。"

  echo "阶段二（原地打 Tag 发布）: v$TARGET @ $(git -C "$ROOT" rev-parse --short HEAD)"

  if ! $SKIP_PREFLIGHT; then
    "$ROOT/scripts/release/release_preflight.sh" --fast --require-latest
  fi

  if ! $SKIP_REMOTE_CHECK; then
    python3 "$ROOT/scripts/release/check_release_ready.py" --tag "v$TARGET" --commit HEAD \
      || die "当前 HEAD 尚未满足远端全部工作流全绿门禁（可用 --skip-remote-check 应急跳过）。"
  else
    echo "WARN: 已使用 --skip-remote-check 跳过远端 GitHub Actions 绿灯检查。"
  fi

  if $DRY_RUN; then
    echo
    echo "── dry-run: 将执行以下动作 ──"
    echo "  1. git tag -a v$TARGET (当前 HEAD)"
    $NO_PUSH && echo "  2. (--no-push) 不推送 tag" \
              || echo "  2. git push origin v${TARGET}（触发正式发布: GitHub Release + PyPI + npm）"
    exit 0
  fi

  git -C "$ROOT" tag -a "v$TARGET" -m "zhuye v$TARGET(CLI + Python/TS SDK 统一版本)"
  echo "✓ 本地 tag v$TARGET 已创建。"

  if $NO_PUSH; then
    echo "(--no-push) 未推送。后续手动执行:"
    echo "  git push origin v$TARGET"
    exit 0
  fi

  echo
  echo "⚠️  推送 v$TARGET 将触发正式发布:"
  echo "   - release.yml      → CLI 二进制与插件发到 GitHub Release(公开)"
  echo "   - release-sdks.yml → Python SDK 发 PyPI、TS SDK 发 npm(公开且不可撤回)"
  if ! $ASSUME_YES; then
    read -r -p "确认推送 v$TARGET? 输入 yes 继续: " ans
    [ "$ans" = "yes" ] || { echo "已取消推送（tag v$TARGET 保留在本地）。"; exit 1; }
  fi

  if $SKIP_REMOTE_CHECK; then
    ZHUYE_SKIP_REMOTE_TAG_GATE=1 git -C "$ROOT" push origin "v$TARGET"
  else
    git -C "$ROOT" push origin "v$TARGET"
  fi
  echo "✓ tag v$TARGET 已推送,正式发布流水线已触发。"
  exit 0
fi

# ── --one-shot：显式兼容旧单步模式（禁止静默绕过远端校验）─────────────────
if [ "$MODE" = "one-shot" ]; then
  if ! $SKIP_REMOTE_CHECK && ! $DRY_RUN && ! $NO_PUSH; then
    die "--one-shot 会直接创建新 commit 并推送 tag，无法提前取得远端演练绿灯；请改用 --prepare + --tag，或显式补充 --skip-remote-check。"
  fi
  ensure_clean_main
  sync_check_origin_main false
  require_versions_and_catalog

  CUR="$(cargo_version)"
  NEW="$(compute_next_version "$CUR" "$VER_ARG")"
  git -C "$ROOT" rev-parse -q --verify "refs/tags/v$NEW" >/dev/null \
    && die "tag v$NEW 已存在 —— 换一个版本,或先清理旧 tag。"

  echo "单步发版计划（--one-shot）:$CUR → $NEW,tag v$NEW"
  if $DRY_RUN; then
    echo "dry-run 结束,未改动任何东西。"
    exit 0
  fi

  if ! $SKIP_PREFLIGHT; then
    "$ROOT/scripts/release/release_preflight.sh" --require-latest
  fi
  bump_versions_and_lock "$CUR" "$NEW"
  git -C "$ROOT" add "$CARGO_TOML" "$ROOT/Cargo.lock" "$PY_PROJECT" "$PY_INIT" "$TS_PACKAGE"
  git -C "$ROOT" commit -m "build(release): 版本 bump $NEW"
  git -C "$ROOT" tag -a "v$NEW" -m "zhuye v$NEW(CLI + Python/TS SDK 统一版本)"

  if $NO_PUSH; then
    echo "(--no-push) 本地提交与 tag v$NEW 已创建，未推送。"
    exit 0
  fi
  if ! $ASSUME_YES; then
    read -r -p "确认推送 main 与 v$NEW? 输入 yes 继续: " ans
    [ "$ans" = "yes" ] || { echo "已取消（tag 与版本提交保留在本地）。"; exit 1; }
  fi
  ZHUYE_SKIP_REMOTE_TAG_GATE=1 git -C "$ROOT" push origin main "v$NEW"
  echo "tag v$NEW 已推送。"
fi
