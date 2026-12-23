"""能力覆盖层 · 核心极简基座、PluginProfile 预设与 Phase 1 默认开启插件（字段级断言）。

直接驱动真实 `zhuye` 二进制（`serve` JSONL 原始 wire 与 `exec`/`plugin` CLI），验证：
- P1: 默认 `standard` 预设握手先发 `plugins_configured` 再发 `session_configured`，支持 `query_plugins`；
- P2: `--disable-plugin` 关闭 `plan-mode` / `goal-mode` / `smart-prompt` 时工具消失、提示词退回纯净默认、控制 Op 与 `/prompt` 均返回 `Error(code="plugin_disabled")` + `submission_closed`；
- P3: `--plugin-profile pure` 退回纯基座，`--plugin <id>` 可选择性白名单放行；
- P4: `--plan-mode` 与禁用 `plan-mode` / `pure` 预设冲突时 Fail-closed 启动报错退出（不退化为无门禁状态）；
- P5: 默认模式下 `zhuye exec --plan-mode` 未产出计划退出码 `122` 兼容性保持不变；
- P6: `zhuye plugin list / info / disable / enable` 直接管理内建 bundled 插件（含裸名清理）。
"""

from __future__ import annotations

import json
import subprocess
import time
import tomllib
from pathlib import Path
from typing import Any

import pytest

from wire import (
    DRAIN_TIMEOUT,
    ZHUYE_BIN,
    first_event,
    msg_types,
    require_binary,
    run_cli,
)

pytestmark = pytest.mark.usefixtures("sandbox")


def _tool_text(msg: dict[str, Any]) -> str:
    content = msg.get("output", {}).get("content", [])
    return "".join(c.get("text", "") for c in content if isinstance(c, dict))


def test_P1_handshake_emits_plugins_configured_before_session_configured(serve_session) -> None:
    """P1: `serve` 握手顺序为 `plugins_configured` → `session_configured`，并响应 `query_plugins`。"""
    require_binary()
    with serve_session(env={"ZHUYE_MODEL": "mock"}) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        globals_list = s.global_events()
        types = [e["msg"]["type"] for e in globals_list]
        assert "plugins_configured" in types, f"握手缺少 plugins_configured: {types}"
        assert "session_configured" in types, f"握手缺少 session_configured: {types}"
        assert types.index("plugins_configured") < types.index("session_configured"), (
            f"plugins_configured 必须先于 session_configured 发送: {types}"
        )
        cfg_msg = next(e["msg"] for e in globals_list if e["msg"]["type"] == "plugins_configured")
        assert cfg_msg["profile"] == "standard"
        for expected in ("plan-mode", "goal-mode", "smart-prompt"):
            assert expected in cfg_msg["active_plugins"], (
                f"默认标准模式应启用 {expected}: {cfg_msg}"
            )

        evs = s.submit({"type": "query_plugins"}, timeout=DRAIN_TIMEOUT)
        ev_types = msg_types(evs)
        assert ev_types[-1] == "submission_closed", f"query_plugins 未正常收尾: {ev_types}"
        ps = first_event(evs, "plugin_state")
        assert ps is not None, f"未收到 plugin_state: {ev_types}"
        assert ps["msg"]["profile"] == "standard"
        assert "plan-mode" in ps["msg"]["active_plugins"]


def test_P2_disabled_plugins_hide_tools_and_fail_ops_closed(serve_session, mock_script) -> None:
    """P2: 禁用 `plan-mode`/`goal-mode`/`smart-prompt` 后工具不存在且控制 Op 返回 `plugin_disabled` + `submission_closed`。"""
    require_binary()
    script = mock_script([
        json.dumps({"type": "tool_call", "name": "EnterPlanMode", "args": {"task": "p"}}),
        json.dumps({"type": "tool_call", "name": "goal", "args": {"action": "status"}}),
        json.dumps({"type": "text", "text": "pure-fallback-ok"}),
    ])
    args = [
        "--disable-plugin", "plan-mode",
        "--disable-plugin", "goal-mode",
        "--disable-plugin", "smart-prompt",
    ]
    with serve_session(
        args=args,
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        ps = first_event(s.submit({"type": "query_plugins"}), "plugin_state")
        assert ps is not None
        for dis in ("plan-mode", "goal-mode", "smart-prompt"):
            assert dis not in ps["msg"]["active_plugins"]
            assert dis in ps["msg"]["disabled_plugins"]

        turn_evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "test disabled"}]},
            timeout=DRAIN_TIMEOUT,
        )
        ends = [e["msg"] for e in turn_evs if e["msg"]["type"] == "tool_call_end"]
        assert len(ends) == 2
        assert all(e["is_error"] is True and "tool not found" in _tool_text(e) for e in ends), ends

        for op in (
            {"type": "enter_plan_mode", "task": "blocked"},
            {"type": "exit_plan_mode"},
            {"type": "plan_approval", "id": "p1", "choice": "auto_mode"},
            {"type": "enter_goal_mode", "goal": "blocked"},
            {"type": "exit_goal_mode"},
            {"type": "prompt_command", "action": {"type": "list"}},
            {"type": "user_input", "items": [{"type": "text", "text": "/prompt list"}]},
        ):
            evs = s.submit(op, timeout=DRAIN_TIMEOUT)
            types = msg_types(evs)
            assert types[-1] == "submission_closed", f"禁用态 Op {op} 未收到 submission_closed: {types}"
            err = first_event(evs, "error")
            assert err is not None, f"禁用态 Op {op} 应返回 Error 事件: {evs}"
            assert err["msg"]["code"] == "plugin_disabled", f"错误码不符: {err}"


def test_P3_pure_profile_strips_non_core_and_allows_whitelist(serve_session, mock_script) -> None:
    """P3: `--plugin-profile pure` 退回纯基座，`--plugin` 可精确白名单放行。"""
    require_binary()
    script = mock_script([
        json.dumps({"type": "tool_call", "name": "goal", "args": {"action": "status"}}),
        json.dumps({"type": "text", "text": "ok"}),
    ])
    with serve_session(
        args=["--plugin-profile", "pure"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        ps = first_event(s.submit({"type": "query_plugins"}), "plugin_state")
        assert ps is not None
        assert ps["msg"]["profile"] == "pure"
        for name in ("plan-mode", "goal-mode", "smart-prompt", "web-search", "notebook"):
            assert name not in ps["msg"]["active_plugins"], f"pure 不应启用 {name}"
        evs = s.submit({"type": "user_input", "items": [{"type": "text", "text": "hi"}]}, timeout=DRAIN_TIMEOUT)
        ends = [e["msg"] for e in evs if e["msg"]["type"] == "tool_call_end"]
        assert ends and "tool not found: goal" in _tool_text(ends[0])

    # Pure + 白名单放行 goal-mode：goal 工具恢复可用，而 plan-mode 仍关闭。
    script2 = mock_script([
        json.dumps({"type": "tool_call", "name": "goal", "args": {"action": "status"}}),
        json.dumps({"type": "text", "text": "ok"}),
    ])
    with serve_session(
        args=["--plugin-profile", "pure", "--plugin", "goal-mode"],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script2)},
    ) as s2:
        s2.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        ps2 = first_event(s2.submit({"type": "query_plugins"}), "plugin_state")
        assert ps2 is not None
        assert ps2["msg"]["profile"] == "pure"
        assert "goal-mode" in ps2["msg"]["active_plugins"]
        assert "plan-mode" not in ps2["msg"]["active_plugins"]
        evs2 = s2.submit({"type": "user_input", "items": [{"type": "text", "text": "check goal"}]}, timeout=DRAIN_TIMEOUT)
        ends2 = [e["msg"] for e in evs2 if e["msg"]["type"] == "tool_call_end"]
        assert ends2 and ends2[0]["is_error"] is False and "目标模式未激活" in _tool_text(ends2[0])


def test_P4_plan_mode_conflict_fail_closed(sandbox) -> None:
    """P4: `--plan-mode` 与禁用 `plan-mode` 或 `pure` 预设冲突时立即非零失败（exec 与 serve）。"""
    require_binary()
    r1 = run_cli(
        sandbox,
        "exec",
        "--plan-mode",
        "--disable-plugin",
        "plan-mode",
        "plan",
        env={"ZHUYE_MODEL": "mock"},
        timeout=30,
    )
    assert r1.returncode != 0
    assert "plan-mode" in (r1.stdout + r1.stderr), r1.stdout + r1.stderr

    r2 = run_cli(
        sandbox,
        "exec",
        "--plan-mode",
        "--plugin-profile",
        "pure",
        "plan",
        env={"ZHUYE_MODEL": "mock"},
        timeout=30,
    )
    assert r2.returncode != 0
    assert "plan-mode" in (r2.stdout + r2.stderr), r2.stdout + r2.stderr

    serve_proc = subprocess.run(
        [str(ZHUYE_BIN), "serve", "--plan-mode", "--disable-plugin", "plan-mode"],
        cwd=str(sandbox.cwd),
        env=sandbox.env({"ZHUYE_MODEL": "mock"}),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert serve_proc.returncode != 0
    assert "plan-mode" in (serve_proc.stdout + serve_proc.stderr)


def test_P5_exec_plan_mode_default_exit_122_preserved(sandbox, mock_script) -> None:
    """P5: 默认配置下 `zhuye exec --plan-mode` 未产出计划仍按契约以退出码 122 退出。"""
    require_binary()
    script = mock_script(['{"type":"text","text":"只调研，未调 ExitPlanMode"}'])
    res = run_cli(
        sandbox,
        "exec",
        "--plan-mode",
        "调研一下",
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
        timeout=30,
    )
    assert res.returncode == 122, (
        f"exec --plan-mode 未产计划应退出 122，实得 {res.returncode}\n"
        f"stdout={res.stdout}\nstderr={res.stderr}"
    )


def test_P6_cli_plugin_commands_support_bundled_plugins(sandbox) -> None:
    """P6: `zhuye plugin list / info / disable / enable` 直接管理内建插件并清理裸名禁用。"""
    require_binary()
    ls = run_cli(sandbox, "plugin", "list", timeout=30)
    assert ls.returncode == 0, ls.stderr
    assert "plan-mode" in ls.stdout and "builtin" in ls.stdout

    info_res = run_cli(sandbox, "plugin", "info", "plan-mode", timeout=30)
    assert info_res.returncode == 0, info_res.stderr
    assert "scope           : builtin" in info_res.stdout
    assert "status          : enabled" in info_res.stdout

    dis = run_cli(sandbox, "plugin", "disable", "plan-mode", timeout=30)
    assert dis.returncode == 0, dis.stderr
    cfg = tomllib.loads((sandbox.home / ".zhuye" / "config.toml").read_text())
    assert "plan-mode" in cfg["plugins"]["disabled_plugins"]

    en = run_cli(sandbox, "plugin", "enable", "plan-mode@builtin", timeout=30)
    assert en.returncode == 0, en.stderr
    cfg2 = tomllib.loads((sandbox.home / ".zhuye" / "config.toml").read_text())
    assert "plan-mode" not in cfg2["plugins"].get("disabled_plugins", [])


def test_P7_serve_plugin_control_plane_and_error_reporting(serve_session) -> None:
    """P7: `set_plugin_enabled` / `update_plugin_config` / `reload_plugins` 返回真实快照并在失败时上报 error。"""
    require_binary()
    with serve_session(env={"ZHUYE_MODEL": "mock"}) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")

        # 1) 禁用内置插件并验证回发的 plugin_state。
        dis_id = s.send({"type": "set_plugin_enabled", "plugin_id": "goal-mode", "enabled": False})
        ev_dis = s.wait_event(dis_id, "plugin_state")
        assert "goal-mode" in ev_dis["msg"]["disabled_plugins"], ev_dis
        assert "goal-mode" not in ev_dis["msg"]["active_plugins"], ev_dis

        # 2) 重新启用内置插件不应产生假错误。
        en_id = s.send({"type": "set_plugin_enabled", "plugin_id": "goal-mode", "enabled": True})
        ev_en = s.wait_event(en_id, "plugin_state")
        assert "goal-mode" in ev_en["msg"]["active_plugins"], ev_en
        en_errs = [e for e in s.all_events() if e.get("id") == en_id and e.get("msg", {}).get("type") == "error"]
        assert not en_errs, f"重新启用内置插件不应产生假错误: {en_errs}"

        # 3) 更新配置与立即重载均应回发 plugin_state。
        cfg_id = s.send({"type": "update_plugin_config", "plugin_name": "turn-meter", "config": {"enabled": True}, "replace": False})
        ev_cfg = s.wait_event(cfg_id, "plugin_state")
        assert ev_cfg["msg"]["profile"] == "standard", ev_cfg

        rl_id = s.send({"type": "reload_plugins", "immediate": True})
        ev_rl = s.wait_event(rl_id, "plugin_state")
        assert "goal-mode" in ev_rl["msg"]["active_plugins"], ev_rl

        # 4) 启用不存在的插件：必须先发 plugin_control_failed error 再回真实 plugin_state。
        bad_id = s.send({"type": "set_plugin_enabled", "plugin_id": "no-such-plugin@inline", "enabled": True})
        bad_state = s.wait_event(bad_id, "plugin_state")
        bad_events = [e for e in s.all_events() if e.get("id") == bad_id]
        bad_types = [e["msg"]["type"] for e in bad_events]
        assert "error" in bad_types, f"启用不存在的插件必须发射 error: {bad_events}"
        assert bad_types.index("error") < bad_types.index("plugin_state"), bad_types
        err_ev = next(e for e in bad_events if e["msg"]["type"] == "error")
        assert err_ev["msg"]["code"] == "plugin_control_failed", err_ev
        assert "no-such-plugin@inline" in err_ev["msg"]["message"], err_ev
        assert "no-such-plugin@inline" not in bad_state["msg"]["active_plugins"], bad_state


def test_P8_serve_rejects_oversized_stdin_line_and_keeps_serving(serve_session) -> None:
    """P8: `zhuye serve` 超限 JSONL 行回报 invalid_submission，且后续请求仍可正常应答。"""
    require_binary()
    with serve_session(env={"ZHUYE_MODEL": "mock", "ZHUYE_SERVE_MAX_LINE_BYTES": "256"}) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        oversized = '{"id":"big","op":{"type":"user_input","items":[{"type":"text","text":"' + ("x" * 512) + '"}]}}'
        assert s._proc.stdin is not None
        s._proc.stdin.write(oversized + "\n")
        s._proc.stdin.flush()
        err = s.wait_global(lambda e: e.get("msg", {}).get("type") == "error")
        assert err["msg"]["code"] == "invalid_submission", err
        assert err["msg"]["details"]["max_bytes"] == 256, err

        # 超限行跳过后，会话应仍可处理正常请求。
        ps = first_event(s.submit({"type": "query_plugins"}), "plugin_state")
        assert ps is not None and ps["msg"]["profile"] == "standard"

