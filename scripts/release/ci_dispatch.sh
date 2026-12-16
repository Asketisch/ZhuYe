#!/usr/bin/env bash
# scripts/release/ci_dispatch.sh —— 触发 ZhuYe GitHub Actions（develop 预演 / main 发版演练）并可选 --watch 等全绿。
#
# 用法:
#   ./scripts/release/ci_dispatch.sh [--ref develop|main] [--with-release] [--watch] [--timeout 3600] [--dry-run]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
REF=""
WITH_RELEASE=false
WATCH=false
DRY_RUN=false
TIMEOUT=3600

die() { echo "FAIL: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
    case "$1" in
        --ref)          REF="${2:?--ref 需要参数}"; shift 2 ;;
        --ref=*)        REF="${1#--ref=}"; shift ;;
        --with-release) WITH_RELEASE=true; shift ;;
        --watch)        WATCH=true; shift ;;
        --timeout)      TIMEOUT="${2:?--timeout 需要参数}"; shift 2 ;;
        --timeout=*)    TIMEOUT="${1#--timeout=}"; shift ;;
        --dry-run)      DRY_RUN=true; shift ;;
        -h|--help)      sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *)              die "未知参数: $1" ;;
    esac
done

command -v gh >/dev/null 2>&1 || die "未检测到 gh CLI"

SLUG="$(python3 - "$ROOT" <<'PY'
import re, subprocess, sys
url = subprocess.check_output(["git", "-C", sys.argv[1], "remote", "get-url", "origin"], text=True).strip()
m = re.search(r"github\.com[:/]([^/]+/[^/.]+?)(?:\.git)?$", url)
assert m, f"无法解析 GitHub slug: {url}"
print(m.group(1))
PY
)"
BRANCH="${REF:-$(git -C "$ROOT" rev-parse --abbrev-ref HEAD)}"

dispatch() {
    local wf="$1"
    shift
    echo "  + gh workflow run $wf --repo $SLUG --ref $BRANCH $*"
    if ! $DRY_RUN; then
        gh workflow run "$wf" --repo "$SLUG" --ref "$BRANCH" "$@"
    fi
}

echo "── 触发远端演练: $SLUG (ref=$BRANCH) ──"
dispatch "ci.yml"
dispatch "docs-gate.yml"
EXPECTED=("CI" "docs-gate")
if $WITH_RELEASE; then
    [ "$BRANCH" = "main" ] || die "ZhuYe release.yml / release-sdks.yml 仅允许 main 分支触发"
    dispatch "release.yml"
    dispatch "release-sdks.yml" -f dry_run=true
    EXPECTED+=("release" "release-sdks")
fi

if ! $WATCH; then
    exit 0
fi

SHA="$(git -C "$ROOT" rev-parse "origin/${BRANCH}" 2>/dev/null || git -C "$ROOT" rev-parse HEAD)"
echo "── 等待远端工作流完成 (sha=${SHA:0:12}) ──"
if $DRY_RUN; then
    echo "  (dry-run) 跳过远端轮询"
    exit 0
fi

python3 - "$SLUG" "$SHA" "$TIMEOUT" "${EXPECTED[@]}" <<'PY'
import json, subprocess, sys, time

slug, sha, timeout_s = sys.argv[1], sys.argv[2], int(sys.argv[3])
expected = sys.argv[4:]
deadline = time.monotonic() + timeout_s
grace_deadline = time.monotonic() + 75

while True:
    runs = json.loads(subprocess.check_output(
        ["gh", "run", "list", "--repo", slug, "--commit", sha, "--limit", "50",
         "--json", "databaseId,workflowName,status,conclusion,createdAt,url"],
        text=True,
    ))
    by_wf = {}
    for r in sorted(runs, key=lambda x: (x.get("createdAt") or "", x.get("databaseId") or 0), reverse=True):
        if r.get("conclusion") == "cancelled":
            continue
        wf = r.get("workflowName")
        if wf and wf not in by_wf:
            by_wf[wf] = r

    lines, any_running, any_missing, any_fail = [], False, False, False
    for wf in expected:
        r = by_wf.get(wf)
        if not r:
            any_missing = True
            lines.append(f"  [MISSING] {wf:<14} 尚未创建 run")
            continue
        st, conc, url = r.get("status"), r.get("conclusion"), r.get("url") or ""
        if st != "completed":
            any_running = True
            lines.append(f"  [RUNNING] {wf:<14} ({st}) {url}")
        elif conc == "success":
            lines.append(f"  [PASS]    {wf:<14} {url}")
        else:
            any_fail = True
            lines.append(f"  [FAIL]    {wf:<14} ({conc}) {url}")

    print(f"\n[{time.strftime('%H:%M:%S')}] {slug} @ {sha[:12]}")
    print("\n".join(lines))
    if any_fail:
        raise SystemExit(1)
    if not any_running and not any_missing:
        print(f"✅ {slug} @ {sha[:12]} 全部工作流通过。")
        raise SystemExit(0)
    if any_missing and not any_running and time.monotonic() > grace_deadline:
        print("FAIL: 部分工作流未触发，请检查路径过滤或派发分支。", file=sys.stderr)
        raise SystemExit(1)
    if time.monotonic() >= deadline:
        print("FAIL: 等待远端工作流超时。", file=sys.stderr)
        raise SystemExit(1)
    time.sleep(15)
PY
