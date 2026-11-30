"""单轮 `zhuye exec` 与全部 21 个顶层 CLI 子命令端到端场景。

覆盖面:
1. `cli_exec_headless`:`zhuye exec` 纯 JSONL 输出契约、`--image` 多模态附件、
   `--full-auto` 完全托管档、`--cwd` + `--auto-root` 向上寻根 + `--agent` +
   `--prompt-profile` + `--ephemeral-tasks`/`--ephemeral-teams`、`--plan-mode`
   退出码 122(无计划)与 0(`PlanReady` 自动审批收尾)、恢复三选一(`--resume` /
   `-c` / `-r 1`)及冲突互斥;
2. `cli_session_and_traces`:`zhuye session ls/show/rename/search/export/stats/fork/rm`
   与 `zhuye traces ls/show`;
3. `cli_config_secrets_and_doctor`:`zhuye login`、`zhuye config set/show/ls/unset/edit`
   (含 `--reveal` 脱敏对照)、`zhuye secrets set/list/get/delete`、`zhuye models list/pick`、
   `zhuye doctor` / `--check-network` / `--dump-config`;
4. `cli_ecosystem_and_ops`:无子命令默认提示、`zhuye version`、`zhuye update --check-only`、
   `zhuye init` / `--force`、`zhuye mcp add/ls/show/test/remove/registry`、
   `zhuye lsp list/status`、`zhuye hooks ls/disable/enable`、
   `zhuye preference ls/accept/reject/forget`、`zhuye plugin` 全家桶(含本地目录
   marketplace)、`zhuye skill install` 参数校验、`zhuye task` + `task team`、
   `zhuye discussion ls`、`zhuye workspace ls/clone`、`zhuye security audit`。
"""

from __future__ import annotations

import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
import shutil
import subprocess
import threading

import cli_e2e_lib as lib


# 最小合法 1x1 PNG(base64)。
_TINY_PNG_B64 = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLv"
    "AAAAAElFTkSuQmCC"
)


def _parse_jsonl(stdout: str) -> tuple[list[dict], list[str]]:
    """逐行解析 JSONL,返回 (合法对象列表, 非法行列表)。"""
    objs: list[dict] = []
    bad: list[str] = []
    for raw in stdout.splitlines():
        line = raw.strip()
        if not line:
            continue
        try:
            val = json.loads(line)
            if isinstance(val, dict):
                objs.append(val)
            else:
                bad.append(line)
        except json.JSONDecodeError:
            bad.append(line)
    return objs, bad


# ── 1. cli_exec_headless:zhuye exec 全旗标与退出码契约 ───────────────────────


def _gw_router_exec(request: dict, _req_no: int) -> list[dict] | None:
    user_blob = "\n".join(str(m.get("content") or "") for m in request.get("messages") or [] if m.get("role") == "user")
    if "ROOT_WRITE_PROBE" in user_blob:
        return [
            {"type": "tool_call", "name": "write", "args": {"path": "root_marker.txt", "content": "rooted\n"}},
            {"type": "text", "text": "已写入根标记。"},
        ]
    if "PLAN_FAIL_122" in user_blob:
        return [{"type": "text", "text": "仅做口头说明,未调用计划工具。"}]
    if "PLAN_PRODUCE_OK" in user_blob:
        return [
            {
                "type": "tool_call",
                "name": "PlanWrite",
                "args": {"path": "cli_plan.md", "content": "# CLI 计划\n- 步骤一\n- 步骤二\n"},
            },
            {"type": "tool_call", "name": "ExitPlanMode", "args": {}},
            {"type": "text", "text": "计划已提交。"},
        ]
    return [{"type": "text", "text": "EXEC_HEADLESS_DONE_101"}]


def _run_cli_exec_headless(cx: lib.Ctx) -> None:
    def setup(ws: str) -> None:
        os.makedirs(os.path.join(ws, ".git"), exist_ok=True)
        os.makedirs(os.path.join(ws, "sub", "nested"), exist_ok=True)
        agents_dir = os.path.join(ws, ".zhuye", "agents")
        os.makedirs(agents_dir, exist_ok=True)
        with open(os.path.join(agents_dir, "custom_cli_agent.md"), "w", encoding="utf-8") as f:
            f.write(
                "---\n"
                "name: custom_cli_agent\n"
                "description: CLI 端到端测试代理\n"
                "---\n"
                "你是 CLI 端到端测试专用代理。\n"
            )

    env = cx.env(router_override=_gw_router_exec, setup=setup)

    # 1) 基础单轮 JSONL 纯净度 + 会话/回合事件闭环
    r1 = lib.run_cli(cx, env, "exec", "请简短回复 EXEC_HEADLESS_DONE_101")
    ev1, bad1 = _parse_jsonl(r1.stdout)
    types1 = [lib.etype(e) for e in ev1]
    sid1 = next(
        (lib._msg(e).get("session_id") for e in ev1 if lib.etype(e) == "session_configured"),
        None,
    )
    cx.checks.add(
        "zhuye exec stdout 为纯净 JSONL 且含 session_configured/turn_started/turn_complete",
        r1.returncode == 0
        and not bad1
        and bool(sid1)
        and "turn_started" in types1
        and "turn_complete" in types1,
        f"rc={r1.returncode}, bad={bad1[:2]}, types={types1[:8]}",
    )

    # 2) --image 多模态输入
    img_path = os.path.join(env.work, "probe.png")
    with open(img_path, "wb") as f:
        f.write(base64.b64decode(_TINY_PNG_B64))
    r_img = lib.run_cli(cx, env, "exec", "--image", img_path, "请简短描述这张 1x1 测试图")
    ev_img, bad_img = _parse_jsonl(r_img.stdout)
    img_wire_ok = True
    if cx.gateway and env.gateway is not None and env.gateway.requests:
        last_req_dump = json.dumps(env.gateway.requests[-1], ensure_ascii=False)
        img_wire_ok = "image_url" in last_req_dump or "data:image/png;base64" in last_req_dump
    cx.checks.add(
        "zhuye exec --image 成功读取图片并经 wire 发送多模态请求",
        r_img.returncode == 0
        and not bad_img
        and any(lib.etype(e) == "turn_complete" for e in ev_img)
        and img_wire_ok,
        f"rc={r_img.returncode}, wire_ok={img_wire_ok}, stderr={r_img.stderr[-160:]}",
    )

    # 3) --full-auto 完全托管模式(permission_mode_changed 字段为 from/to)
    r_fa = lib.run_cli(cx, env, "exec", "--full-auto", "请简短回复 OK")
    ev_fa, _ = _parse_jsonl(r_fa.stdout)
    fa_modes = [
        lib._msg(e).get("to") or lib._msg(e).get("mode") or lib._msg(e).get("permission_mode")
        for e in ev_fa
        if lib.etype(e) in ("permission_mode_changed", "session_configured")
    ]
    cx.checks.add(
        "zhuye exec --full-auto 以 bubble 托管权限档运行并正常收口",
        r_fa.returncode == 0
        and any(str(m).lower() == "bubble" for m in fa_modes if m)
        and any(lib.etype(e) == "turn_complete" for e in ev_fa),
        f"rc={r_fa.returncode}, modes={fa_modes}",
    )

    # 4) 全局 --cwd + --auto-root + --agent + --prompt-profile + --ephemeral-tasks/teams
    nested_cwd = os.path.join(env.ws, "sub", "nested")
    r_root = lib.run_cli(
        cx,
        env,
        "--cwd",
        nested_cwd,
        "exec",
        "--auto-root",
        "--prompt-profile",
        "default",
        "--agent",
        "custom_cli_agent",
        "--ephemeral-tasks",
        "--ephemeral-teams",
        "ROOT_WRITE_PROBE 请在工作区根目录写入 root_marker.txt(内容 rooted)。",
        cwd=env.work,
    )
    root_marker_at_ws = os.path.isfile(os.path.join(env.ws, "root_marker.txt"))
    root_marker_at_nested = os.path.isfile(os.path.join(nested_cwd, "root_marker.txt"))
    tasks_dir = os.path.join(env.home, ".zhuye", "tasks")
    cx.checks.add(
        "全局 --cwd 配合 --auto-root 定位仓库根,且 --agent/--prompt-profile/--ephemeral-* 生效",
        r_root.returncode == 0
        and (root_marker_at_ws or not cx.gateway)
        and not root_marker_at_nested
        and not os.path.exists(tasks_dir),
        f"rc={r_root.returncode}, ws_marker={root_marker_at_ws}, nested_marker={root_marker_at_nested}",
    )

    # 5) 恢复三选一(--resume / -c / -r 1)与互斥校验(放在 plan-mode 之前,确保最近会话为普通完成态)
    r_conflict = lib.run_cli(cx, env, "exec", "--resume", str(sid1), "-c")
    r_res_id = lib.run_cli(cx, env, "exec", "--resume", str(sid1))
    r_res_c = lib.run_cli(cx, env, "exec", "-c")
    r_res_r = lib.run_cli(cx, env, "exec", "-r", "1")
    ev_id, _ = _parse_jsonl(r_res_id.stdout)
    ev_c, _ = _parse_jsonl(r_res_c.stdout)
    ev_r, _ = _parse_jsonl(r_res_r.stdout)
    cx.checks.add(
        "zhuye exec 恢复三选一(--resume/-c/-r 1)均跑通且冲突旗标在 clap 层拦截",
        r_conflict.returncode != 0
        and r_res_id.returncode == 0
        and r_res_c.returncode == 0
        and r_res_r.returncode == 0
        and any(lib.etype(e) == "turn_complete" for e in ev_id)
        and any(lib.etype(e) == "turn_complete" for e in ev_c)
        and any(lib.etype(e) == "turn_complete" for e in ev_r),
        f"conflict_rc={r_conflict.returncode}, id={r_res_id.returncode}, c={r_res_c.returncode}, r={r_res_r.returncode}",
    )

    # 6) --plan-mode 退出码 122(无计划)与 0(产出 PlanReady 自动审批收尾)
    if cx.gateway:
        r_pfail = lib.run_cli(cx, env, "exec", "--plan-mode", "PLAN_FAIL_122")
        r_pok = lib.run_cli(cx, env, "exec", "--plan-mode", "PLAN_PRODUCE_OK")
        ev_pok, _ = _parse_jsonl(r_pok.stdout)
        cx.checks.add(
            "zhuye exec --plan-mode 未产计划返退出码 122,产出 PlanReady 自动批准返 0",
            r_pfail.returncode == 122
            and r_pok.returncode == 0
            and any(lib.etype(e) == "plan_ready" for e in ev_pok),
            f"fail_rc={r_pfail.returncode}, ok_rc={r_pok.returncode}",
        )
    else:
        cx.checks.skip(
            "zhuye exec --plan-mode 未产计划返退出码 122,产出 PlanReady 自动批准返 0",
            "依赖确定性控制模型是否调用 ExitPlanMode,由网关轨精确覆盖",
        )


CLI_EXEC_HEADLESS = lib.Scenario(
    "cli_exec_headless",
    "CLI:zhuye exec 单轮 JSONL / --image / --full-auto / --auto-root / --plan-mode(122/0) / 恢复三选一",
    _run_cli_exec_headless,
    effort="low",
)


# ── 2. cli_session_and_traces:session 全子命令 + traces ls/show ──────────────


def _run_cli_session_and_traces(cx: lib.Ctx) -> None:
    env = cx.env(
        script_override=[{"type": "text", "text": "已记录锚点 UNIQUE_ROLLOUT_REPLY_8848"}],
        usage_override={"cached": 12},
    )
    s = cx.session(env)
    turn = s.turn("请记住检索锚点 UNIQUE_ROLLOUT_NEEDLE_8848 并简短确认。", timeout=cx.timeout())
    sid = s.session_id or ""
    s.shutdown()

    cx.checks.add("前置会话落盘成功", turn.completed and len(sid) >= 8, f"sid={sid}")

    # 1) session ls / show(前缀匹配) / rename(show 的 Title: 行反映新名称)
    r_ls = lib.run_cli(cx, env, "session", "ls", "-n", "10")
    r_show = lib.run_cli(cx, env, "session", "show", sid[:8])
    r_ren = lib.run_cli(cx, env, "session", "rename", sid[:8], "E2E重命名会话")
    r_show2 = lib.run_cli(cx, env, "session", "show", sid[:8])
    cx.checks.add(
        "zhuye session ls/show(前缀)/rename 完整闭环",
        r_ls.returncode == 0
        and sid in r_ls.stdout
        and r_show.returncode == 0
        and "UNIQUE_ROLLOUT_NEEDLE_8848" in r_show.stdout
        and r_ren.returncode == 0
        and "E2E重命名会话" in r_show2.stdout,
        f"ls={r_ls.stdout[:140]}, show2_head={r_show2.stdout[:160]}",
    )

    # 2) session search --json + export --out + stats --workspace
    r_search = lib.run_cli(cx, env, "session", "search", "NEEDLE_8848", "--json")
    search_hits, _ = _parse_jsonl(r_search.stdout)
    md_out = os.path.join(env.work, "exported_session.md")
    r_exp = lib.run_cli(cx, env, "session", "export", sid, "--out", md_out)
    md_text = open(md_out, encoding="utf-8").read() if os.path.isfile(md_out) else ""
    r_stats = lib.run_cli(cx, env, "session", "stats", "--workspace", env.ws)
    cx.checks.add(
        "zhuye session search --json / export --out(含 Usage) / stats --workspace 准确输出",
        r_search.returncode == 0
        and any(sid in json.dumps(h, ensure_ascii=False) for h in search_hits)
        and r_exp.returncode == 0
        and "UNIQUE_ROLLOUT_NEEDLE_8848" in md_text
        and "## Usage" in md_text
        and r_stats.returncode == 0
        and len(r_stats.stdout.strip()) > 0,
        f"hits={len(search_hits)}, md_len={len(md_text)}, stats={r_stats.stdout[:140]}",
    )

    # 3) session fork --branch + rm --yes
    r_fork = lib.run_cli(cx, env, "session", "fork", sid, "--branch", "feat-cli-fork")
    uuids = [u for u in re.findall(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", r_fork.stdout) if u != sid]
    child_id = uuids[0] if uuids else ""
    r_child_show = lib.run_cli(cx, env, "session", "show", child_id) if child_id else None
    r_rm = lib.run_cli(cx, env, "session", "rm", child_id, "--yes") if child_id else None
    r_after_rm = lib.run_cli(cx, env, "session", "show", child_id) if child_id else None
    cx.checks.add(
        "zhuye session fork 派生新子会话且 rm --yes 物理移除后不可再读",
        r_fork.returncode == 0
        and bool(child_id)
        and r_child_show is not None
        and r_child_show.returncode == 0
        and r_rm is not None
        and r_rm.returncode == 0
        and r_after_rm is not None
        and r_after_rm.returncode != 0,
        f"fork_out={r_fork.stdout[:140]}, child_id={child_id}",
    )

    # 4) traces ls / show(注意:TelemetrySink 使用独立 trace UUID,从 traces ls 提取)
    r_tls = lib.run_cli(cx, env, "traces", "ls", "-n", "5")
    trace_ids = re.findall(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", r_tls.stdout)
    trace_id = trace_ids[0] if trace_ids else ""
    r_tshow = lib.run_cli(cx, env, "traces", "show", trace_id[:8]) if trace_id else None
    cx.checks.add(
        "zhuye traces ls 列出 model-io 记录且 traces show 展开调用模型与 token 明细",
        r_tls.returncode == 0
        and bool(trace_id)
        and r_tshow is not None
        and r_tshow.returncode == 0
        and "Calls:" in r_tshow.stdout
        and "usage:" in r_tshow.stdout,
        f"tls={r_tls.stdout[:160]}, tshow={r_tshow.stdout[:160] if r_tshow else None}",
    )


CLI_SESSION_AND_TRACES = lib.Scenario(
    "cli_session_and_traces",
    "CLI:zhuye session(ls/show/rename/search/export/stats/fork/rm) + traces(ls/show)",
    _run_cli_session_and_traces,
    effort="low",
)


# ── 3. cli_config_secrets_and_doctor:login + config + secrets + models + doctor ──


class _CatalogHandler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:  # noqa: N802
        payload = {
            "object": "list",
            "data": [
                {
                    "id": "free-coder-mini:free",
                    "object": "model",
                    "owned_by": "e2e-lab",
                    "context_window": 65536,
                },
                {
                    "id": "pro-reasoner-xl",
                    "object": "model",
                    "owned_by": "e2e-lab",
                    "context_window": 131072,
                },
            ],
        }
        body = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt: str, *args) -> None:  # noqa: A002
        return


def _run_cli_config_secrets_and_doctor(cx: lib.Ctx) -> None:
    # 独立 env,清空 ZHUYE_MODEL 以免覆盖 config 里的 active.group = openai。
    env = cx.env(script_override=[{"type": "text", "text": "ok"}])
    env.proc_env.pop("ZHUYE_MODEL", None)

    server = ThreadingHTTPServer(("127.0.0.1", 0), _CatalogHandler)
    port = server.server_address[1]
    th = threading.Thread(target=server.serve_forever, daemon=True)
    th.start()

    secret_api_key = "sk-cli-secret-998877665544"
    try:
        # 1) login + config set/show/reveal/ls/unset/edit
        r_login = lib.run_cli(
            cx,
            env,
            "login",
            "--provider",
            "openai",
            "--api-key",
            secret_api_key,
            "--force",
        )
        r_set_url = lib.run_cli(
            cx,
            env,
            "config",
            "set",
            "openai.base_url",
            f"http://127.0.0.1:{port}/v1",
        )
        r_set_grp = lib.run_cli(cx, env, "config", "set", "active.group", "openai")
        r_set_tok = lib.run_cli(cx, env, "config", "set", "compact.trigger_tokens", "64000")
        r_show_mask = lib.run_cli(cx, env, "config", "show")
        r_show_rev = lib.run_cli(cx, env, "config", "show", "--reveal")
        r_ls = lib.run_cli(cx, env, "config", "ls")
        r_unset = lib.run_cli(cx, env, "config", "unset", "compact.trigger_tokens")
        r_edit = lib.run_cli(cx, env, "config", "edit", extra_env={"EDITOR": "true"}, timeout=15)
        cx.checks.add(
            "zhuye login 与 config set/show(默认脱敏 vs --reveal)/ls/unset/edit 全部生效",
            r_login.returncode == 0
            and r_set_url.returncode == 0
            and r_set_grp.returncode == 0
            and r_set_tok.returncode == 0
            and secret_api_key not in r_show_mask.stdout
            and secret_api_key in r_show_rev.stdout
            and "64000" in r_ls.stdout
            and r_unset.returncode == 0
            and r_edit.returncode == 0,
            f"mask_has_secret={secret_api_key in r_show_mask.stdout}, rev_has_secret={secret_api_key in r_show_rev.stdout}",
        )

        # 2) secrets set/list/get/delete(AES-256-GCM 加密存储)
        plain_secret = "vault_super_secret_val_42"
        r_sset = lib.run_cli(cx, env, "secrets", "set", "my_svc_token", stdin_text=plain_secret + "\n")
        r_slist = lib.run_cli(cx, env, "secrets", "list")
        r_sget = lib.run_cli(cx, env, "secrets", "get", "my_svc_token")
        r_sdel = lib.run_cli(cx, env, "secrets", "delete", "my_svc_token", "--yes")
        r_slist2 = lib.run_cli(cx, env, "secrets", "list")
        cx.checks.add(
            "zhuye secrets set/list(不泄密)/get(解密还原)/delete --yes 完整闭环",
            r_sset.returncode == 0
            and "my_svc_token" in r_slist.stdout
            and plain_secret not in r_slist.stdout
            and r_sget.stdout.strip() == plain_secret
            and r_sdel.returncode == 0
            and "my_svc_token" not in r_slist2.stdout,
            f"slist={r_slist.stdout.strip()}, sget={r_sget.stdout.strip()}",
        )

        # 3) models list --json / --free-only / pick
        r_mlist = lib.run_cli(cx, env, "models", "list", "--provider", "openai", "--json")
        m_json = json.loads(r_mlist.stdout) if r_mlist.returncode == 0 and r_mlist.stdout.strip() else {}
        r_mfree = lib.run_cli(
            cx,
            env,
            "models",
            "list",
            "--provider",
            "openai",
            "--free-only",
            "--json",
        )
        m_free_json = json.loads(r_mfree.stdout) if r_mfree.returncode == 0 and r_mfree.stdout.strip() else {}
        r_mpick = lib.run_cli(cx, env, "models", "pick", "--provider", "openai")
        cx.checks.add(
            "zhuye models list(--json/--free-only) 与 models pick 实时解析端点模型目录",
            r_mlist.returncode == 0
            and m_json.get("total") == 2
            and m_free_json.get("matched", 0) >= 1
            and r_mpick.returncode == 0
            and r_mpick.stdout.strip() == "free-coder-mini:free",
            f"m_json={m_json}, picked={r_mpick.stdout.strip()}",
        )

        # 4) doctor / --check-network / --dump-config
        r_doc = lib.run_cli(cx, env, "doctor")
        r_doc_net = lib.run_cli(cx, env, "doctor", "--check-network")
        r_doc_dump = lib.run_cli(cx, env, "doctor", "--dump-config")
        dump_obj = json.loads(r_doc_dump.stdout) if r_doc_dump.returncode == 0 and r_doc_dump.stdout.strip() else {}
        cx.checks.add(
            "zhuye doctor / --check-network(TCP+清单探测) / --dump-config(JSON快照且不泄密) 全部通过",
            r_doc.returncode == 0
            and "ZhuYe doctor" in r_doc.stdout
            and r_doc_net.returncode == 0
            and "reachable (tcp connect ok)" in r_doc_net.stdout
            and "2 total model(s)" in r_doc_net.stdout
            and r_doc_dump.returncode == 0
            and isinstance(dump_obj, dict)
            and bool(dump_obj)
            and secret_api_key not in r_doc_dump.stdout,
            f"doc_net_tail={r_doc_net.stdout[-200:]}, dump_keys={list(dump_obj.keys())[:8]}",
        )
    finally:
        server.shutdown()
        server.server_close()


CLI_CONFIG_SECRETS_AND_DOCTOR = lib.Scenario(
    "cli_config_secrets_and_doctor",
    "CLI:zhuye login + config + secrets + models(list/pick) + doctor(--check-network/--dump-config)",
    _run_cli_config_secrets_and_doctor,
    gateway_only=True,
)


# ── 4. cli_ecosystem_and_ops:其余全部顶层 CLI 子命令 ─────────────────────────


def _run_cli_ecosystem_and_ops(cx: lib.Ctx) -> None:
    mock_mcp = lib.find_helper_bin(cx, "mock_mcp_server")
    mock_lsp = lib.find_helper_bin(cx, "mock_lsp_server")
    extra_toml = (
        "[lsp_servers.mocklsp]\n"
        f'command = "{mock_lsp}"\n'
        'file_patterns = [{ glob = "**/*.rs", language_id = "rust" }]\n'
    )
    env = cx.env(
        script_override=[{"type": "text", "text": "ok"}],
        extra_toml=extra_toml,
    )

    # 1) 无子命令用法提示 + version + update --check-only + init/--force
    r_bare = lib.run_cli(cx, env)
    r_ver = lib.run_cli(cx, env, "version")
    r_upd = lib.run_cli(cx, env, "update", "--check-only")
    init_dir = os.path.join(env.work, "init_proj")
    os.makedirs(init_dir, exist_ok=True)
    r_init1 = lib.run_cli(cx, env, "--cwd", init_dir, "init")
    agents_md = os.path.join(init_dir, "AGENTS.md")
    with open(agents_md, "w", encoding="utf-8") as f:
        f.write("CUSTOM_HANDWRITTEN_AGENTS_MD\n")
    r_init_skip = lib.run_cli(cx, env, "--cwd", init_dir, "init")
    preserved = "CUSTOM_HANDWRITTEN_AGENTS_MD" in open(agents_md, encoding="utf-8").read()
    r_init_force = lib.run_cli(cx, env, "--cwd", init_dir, "init", "--force")
    overwritten = "CUSTOM_HANDWRITTEN_AGENTS_MD" not in open(agents_md, encoding="utf-8").read()
    cx.checks.add(
        "无子命令提示 / version / update --check-only / init(默认保留与 --force 覆盖) 契约正确",
        r_bare.returncode == 0
        and "zhuye exec" in r_bare.stdout
        and r_ver.returncode == 0
        and bool(re.match(r"^zhuye \d+\.\d+\.\d+", r_ver.stdout.strip()))
        and r_upd.returncode == 0
        and r_init1.returncode == 0
        and r_init_skip.returncode == 0
        and preserved
        and r_init_force.returncode == 0
        and overwritten,
        f"ver={r_ver.stdout.strip()}, preserved={preserved}, overwritten={overwritten}",
    )

    # 2) mcp(add/ls/show/test/remove/registry) + lsp(list/status)
    r_madd = lib.run_cli(cx, env, "mcp", "add", "climock", "--command", mock_mcp)
    r_mls = lib.run_cli(cx, env, "mcp", "ls")
    r_mshow = lib.run_cli(cx, env, "mcp", "show", "climock")
    r_mtest = lib.run_cli(cx, env, "mcp", "test", "climock", timeout=15)
    r_mrm = lib.run_cli(cx, env, "mcp", "remove", "climock")
    r_mrls = lib.run_cli(cx, env, "mcp", "registry", "ls")
    r_mrshow = lib.run_cli(cx, env, "mcp", "registry", "show", "filesystem")
    r_llist = lib.run_cli(cx, env, "lsp", "list")
    r_lstat = lib.run_cli(cx, env, "lsp", "status", "mocklsp")
    cx.checks.add(
        "zhuye mcp(add/ls/show/test 真握手/remove/registry) 与 lsp(list/status) 完整闭环",
        r_madd.returncode == 0
        and "climock" in r_mls.stdout
        and "[mcp_servers.climock]" in r_mshow.stdout
        and r_mtest.returncode == 0
        and "tools available" in r_mtest.stdout
        and r_mrm.returncode == 0
        and "filesystem" in r_mrls.stdout
        and r_mrshow.returncode == 0
        and r_llist.returncode == 0
        and r_lstat.returncode == 0,
        f"mtest={r_mtest.stdout[:160]}, llist={r_llist.stdout[:120]}, lstat={r_lstat.stdout[:120]}",
    )

    # 3) hooks(ls/disable/enable) + preference(ls/accept/reject/forget)
    r_hls1 = lib.run_cli(cx, env, "hooks", "ls")
    r_hdis = lib.run_cli(cx, env, "hooks", "disable", "search_budget")
    r_hls2 = lib.run_cli(cx, env, "hooks", "ls")
    r_hena = lib.run_cli(cx, env, "hooks", "enable", "search_budget")

    pref_path = os.path.join(env.home, ".zhuye", "preferences.json")
    with open(pref_path, "w", encoding="utf-8") as f:
        json.dump(
            {
                "prefs": {
                    "code_style": {
                        "key": "code_style",
                        "value": "concise_rust",
                        "status": "pending",
                        "observations": 2,
                        "evidence": ["e2e"],
                    },
                    "noisy_hint": {
                        "key": "noisy_hint",
                        "value": "verbose",
                        "status": "pending",
                        "observations": 1,
                        "evidence": ["e2e"],
                    },
                }
            },
            f,
        )
    r_pls1 = lib.run_cli(cx, env, "preference", "ls")
    r_pacc = lib.run_cli(cx, env, "preference", "accept", "code_style")
    r_prej = lib.run_cli(cx, env, "preference", "reject", "noisy_hint")
    r_pls2 = lib.run_cli(cx, env, "preference", "ls")
    r_pfgt = lib.run_cli(cx, env, "preference", "forget", "code_style")
    r_pls3 = lib.run_cli(cx, env, "preference", "ls")
    cx.checks.add(
        "zhuye hooks(ls/disable/enable) 与 preference(ls/accept/reject/forget) 状态机闭环",
        r_hls1.returncode == 0
        and r_hdis.returncode == 0
        and "disabled" in r_hls2.stdout.lower()
        and r_hena.returncode == 0
        and "code_style" in r_pls1.stdout
        and r_pacc.returncode == 0
        and r_prej.returncode == 0
        and "active" in r_pls2.stdout
        and "rejected" in r_pls2.stdout
        and r_pfgt.returncode == 0
        and "code_style" not in r_pls3.stdout,
        f"pls2={r_pls2.stdout[:180]}, pls3={r_pls3.stdout[:120]}",
    )

    # 4) plugin 全家桶 + 本地目录 marketplace + skill install 离线参数校验
    plug_dir = os.path.join(env.work, "cliplug")
    os.makedirs(plug_dir, exist_ok=True)
    with open(os.path.join(plug_dir, "plugin.toml"), "w", encoding="utf-8") as f:
        f.write('name = "cliplug"\nversion = "0.1.0"\ndescription = "CLI 插件生命周期探针"\n')

    r_pins = lib.run_cli(cx, env, "plugin", "install", plug_dir)
    plug_id = "cliplug@inline"
    r_plist = lib.run_cli(cx, env, "plugin", "list")
    r_pinfo = lib.run_cli(cx, env, "plugin", "info", plug_id)
    r_pshow = lib.run_cli(cx, env, "plugin", "show", plug_id)
    r_pdis = lib.run_cli(cx, env, "plugin", "disable", plug_id)
    r_pena = lib.run_cli(cx, env, "plugin", "enable", plug_id)
    r_puni = lib.run_cli(cx, env, "plugin", "uninstall", plug_id, "--yes")

    mkt_dir = os.path.join(env.work, "local_mkt")
    mkt_manifest = os.path.join(mkt_dir, ".claude-plugin/marketplace.json")
    os.makedirs(os.path.dirname(mkt_manifest), exist_ok=True)
    with open(mkt_manifest, "w", encoding="utf-8") as f:
        json.dump({"name": "localmkt", "owner": {"name": "e2e"}, "plugins": []}, f)

    r_mkadd = lib.run_cli(
        cx,
        env,
        "plugin",
        "marketplace",
        "add",
        "localmkt",
        "--from",
        "directory",
        "--path",
        mkt_dir,
    )
    r_mkls = lib.run_cli(cx, env, "plugin", "marketplace", "ls")
    r_mkref = lib.run_cli(cx, env, "plugin", "marketplace", "refresh", "--name", "localmkt")
    r_mkrm = lib.run_cli(cx, env, "plugin", "marketplace", "remove", "localmkt")

    # 修复原因/依据:skill install 在线路径硬编码请求 api.github.com,离线网关轨下
    # 用非法单段仓库名核验 CLI 路由与 normalize_repo(`owner/repo`)前置校验,避免外网耦合。
    r_skill = lib.run_cli(
        cx,
        env,
        "skill",
        "install",
        "invalid-single-segment",
        "--dir",
        os.path.join(env.work, "skills_out"),
    )
    cx.checks.add(
        "zhuye plugin(install/list/info/show/disable/enable/uninstall + marketplace) 与 skill 校验闭环",
        r_pins.returncode == 0
        and "cliplug" in r_plist.stdout
        and r_pinfo.returncode == 0
        and r_pshow.returncode == 0
        and r_pdis.returncode == 0
        and r_pena.returncode == 0
        and r_puni.returncode == 0
        and r_mkadd.returncode == 0
        and "localmkt" in r_mkls.stdout
        and r_mkref.returncode == 0
        and r_mkrm.returncode == 0
        and r_skill.returncode != 0
        and "owner/repo" in (r_skill.stderr + r_skill.stdout),
        f"plist={r_plist.stdout[:120]}, mkls={r_mkls.stdout[:120]}, skill_err={(r_skill.stderr + r_skill.stdout)[:120]}",
    )

    # 5) task(create/ls/show/update/stop/purge) + task team(create/ls/show/sync/delete) + discussion ls
    r_tc = lib.run_cli(
        cx,
        env,
        "task",
        "create",
        "--subject",
        "CLI任务一",
        "--description",
        "测试描述",
        "--list",
        "e2elist",
    )
    r_tls = lib.run_cli(cx, env, "task", "ls", "--list", "e2elist")
    r_tsh = lib.run_cli(cx, env, "task", "show", "--list", "e2elist", "1")
    r_tup = lib.run_cli(
        cx,
        env,
        "task",
        "update",
        "1",
        "--list",
        "e2elist",
        "--status",
        "in_progress",
        "--subject",
        "CLI任务一已更新",
    )
    r_tstp = lib.run_cli(cx, env, "task", "stop", "1", "--list", "e2elist")
    r_tprg = lib.run_cli(cx, env, "task", "purge", "--list", "e2elist", "--yes")

    r_tmc = lib.run_cli(cx, env, "task", "team", "create", "alpha_cli_team", "--description", "CLI团队")
    r_tmls = lib.run_cli(cx, env, "task", "team", "ls")
    r_tmsh = lib.run_cli(cx, env, "task", "team", "show", "alpha_cli_team")
    r_tmsy = lib.run_cli(cx, env, "task", "team", "sync", "--list-specs")
    r_tmdel = lib.run_cli(cx, env, "task", "team", "delete", "alpha_cli_team", "--yes")
    r_dls = lib.run_cli(cx, env, "discussion", "ls")
    cx.checks.add(
        "zhuye task 全子命令 / task team 全子命令 / discussion ls 全部跑通",
        r_tc.returncode == 0
        and "CLI任务一" in r_tls.stdout
        and r_tsh.returncode == 0
        and r_tup.returncode == 0
        and r_tstp.returncode == 0
        and r_tprg.returncode == 0
        and r_tmc.returncode == 0
        and "alpha_cli_team" in r_tmls.stdout
        and r_tmsh.returncode == 0
        and r_tmsy.returncode == 0
        and r_tmdel.returncode == 0
        and r_dls.returncode == 0,
        f"tls={r_tls.stdout[:120]}, tmls={r_tmls.stdout[:120]}",
    )

    # 6) workspace(ls/clone 本地 git 源) + security audit
    src_repo = os.path.join(env.work, "src_git_repo")
    os.makedirs(src_repo, exist_ok=True)
    subprocess.run(["git", "init", "-q"], cwd=src_repo, check=True)
    subprocess.run(["git", "config", "user.email", "e2e@example.com"], cwd=src_repo, check=True)
    subprocess.run(["git", "config", "user.name", "E2E"], cwd=src_repo, check=True)
    with open(os.path.join(src_repo, "README.md"), "w", encoding="utf-8") as f:
        f.write("# Local Clone Source\n")
    subprocess.run(["git", "add", "README.md"], cwd=src_repo, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=src_repo, check=True)

    clone_dest = os.path.join(env.work, "cloned_ws")
    if os.path.exists(clone_dest):
        shutil.rmtree(clone_dest)
    r_wls = lib.run_cli(cx, env, "workspace", "ls")
    r_wcl = lib.run_cli(cx, env, "workspace", "clone", src_repo, "-d", clone_dest)
    r_sec = lib.run_cli(cx, env, "security", "audit", "--path", src_repo, timeout=30)
    cx.checks.add(
        "zhuye workspace(ls/clone 本地 git 仓库) 与 security audit 正常完成",
        r_wls.returncode == 0
        and r_wcl.returncode == 0
        and os.path.isfile(os.path.join(clone_dest, "README.md"))
        and r_sec.returncode == 0
        and "ZhuYe security audit" in r_sec.stdout,
        f"wcl={r_wcl.returncode}, sec_head={r_sec.stdout[:120]}",
    )


CLI_ECOSYSTEM_AND_OPS = lib.Scenario(
    "cli_ecosystem_and_ops",
    "CLI:version/update/init/mcp/lsp/hooks/preference/plugin/skill/task/discussion/workspace/security",
    _run_cli_ecosystem_and_ops,
    gateway_only=True,
)


SCENARIOS = [
    CLI_EXEC_HEADLESS,
    CLI_SESSION_AND_TRACES,
    CLI_CONFIG_SECRETS_AND_DOCTOR,
    CLI_ECOSYSTEM_AND_OPS,
]
