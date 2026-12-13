"""能力覆盖层 · 默认 RuntimePlugin 集合、受控 ui_hints 与核心回归验证（字段级断言）。

直接驱动真实 `zhuye` 二进制（`serve` JSONL 原始 wire 与 CLI），验证：
1. 默认 `standard` 模式下 `plugins_configured` 包含全部默认开启插件并上报受控 `ui_hints`；
2. 禁用 `btw` / `arena` / `workflow-dag` 时工具从注册表消失并从 `active_plugins` 剔除；
3. `[token_budget].per_turn_input_tokens` 超限在发起模型请求前 fail-closed 报错并中止回合；
4. CLI 帮助清单、`mcp auth` 入口、`update` 路径及 `compact.trigger_ratio` 读写不覆盖兄弟字段。
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from wire import DRAIN_TIMEOUT, first_event, msg_types, require_binary, run_cli

pytestmark = pytest.mark.usefixtures("sandbox")


def _tool_text(msg: dict[str, Any]) -> str:
    content = msg.get("output", {}).get("content", [])
    return "".join(c.get("text", "") for c in content if isinstance(c, dict))


def test_default_runtime_plugins_and_ui_hints_in_handshake(serve_session) -> None:
    """标准模式下 handshake 的 `plugins_configured` 含全部核心默认插件及有效 `ui_hints`。"""
    require_binary()
    with serve_session(env={"ZHUYE_MODEL": "mock"}) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        cfg_msg = next(
            e["msg"]
            for e in s.global_events()
            if e.get("msg", {}).get("type") == "plugins_configured"
        )
        active = set(cfg_msg["active_plugins"])
        for plugin_id in (
            "plan-mode",
            "goal-mode",
            "smart-prompt",
            "model-routing",
            "privacy-masking",
            "deliverables",
            "btw",
            "arena",
            "memory-curator",
            "skill-curator",
            "turn-meter",
            "harness-profile",
            "workflow-dag",
            "spill-locator",
        ):
            assert plugin_id in active, f"默认未激活插件 {plugin_id}: {sorted(active)}"

        ui_hints = cfg_msg.get("ui_hints") or []
        assert len(ui_hints) >= 1, f"默认插件应上报非空 ui_hints: {cfg_msg}"
        valid_slots = {"extension_center", "composer_menu", "telemetry_tab"}
        for contrib in ui_hints:
            assert isinstance(contrib.get("plugin"), str) and contrib["plugin"]
            entries = contrib.get("entries")
            assert isinstance(entries, list) and entries
            for entry in entries:
                assert entry["slot"] in valid_slots, entry
                assert isinstance(entry.get("id"), str) and entry["id"]
                assert isinstance(entry.get("label"), str) and entry["label"]


def test_disable_btw_arena_workflow_plugins_hides_tools(serve_session, mock_script) -> None:
    """禁用 `btw` / `arena` / `workflow-dag` 后对应工具不可调用且快照反映禁用状态。"""
    require_binary()
    script = mock_script(
        [
            json.dumps({"type": "tool_call", "name": "btw", "args": {"question": "hi"}}),
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "arena_compare",
                    "args": {"prompt": "cmp", "models": ["mock/a", "mock/b"]},
                }
            ),
            json.dumps(
                {
                    "type": "tool_call",
                    "name": "workflow_run_dag",
                    "args": {"nodes": [], "edges": []},
                }
            ),
            json.dumps({"type": "text", "text": "tools-hidden-ok"}),
        ]
    )
    with serve_session(
        args=[
            "--disable-plugin",
            "btw",
            "--disable-plugin",
            "arena",
            "--disable-plugin",
            "workflow-dag",
        ],
        env={"ZHUYE_MODEL": "mock", "ZHUYE_MOCK_SCRIPT": str(script)},
    ) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        ps = first_event(s.submit({"type": "query_plugins"}), "plugin_state")
        assert ps is not None
        for dis in ("btw", "arena", "workflow-dag"):
            assert dis not in ps["msg"]["active_plugins"]
            assert dis in ps["msg"]["disabled_plugins"]

        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "probe hidden tools"}]},
            timeout=DRAIN_TIMEOUT,
        )
        ends = [e["msg"] for e in evs if e.get("msg", {}).get("type") == "tool_call_end"]
        assert len(ends) == 3, ends
        assert all(e["is_error"] is True and "tool not found" in _tool_text(e) for e in ends), ends


def test_per_turn_input_tokens_exceeded_blocks_before_model_call(
    sandbox, serve_session
) -> None:
    """`[token_budget].per_turn_input_tokens` 超限时发射结构化 error 并以 turn_aborted 收尾。"""
    require_binary()
    sandbox.write_config("\n[token_budget]\nper_turn_input_tokens = 4\n")
    with serve_session(env={"ZHUYE_MODEL": "mock"}) as s:
        s.wait_global(lambda e: e.get("msg", {}).get("type") == "session_configured")
        evs = s.submit(
            {
                "type": "user_input",
                "items": [
                    {
                        "type": "text",
                        "text": "This user message intentionally exceeds the four token input limit.",
                    }
                ],
            },
            timeout=DRAIN_TIMEOUT,
        )
        err = first_event(evs, "error")
        assert err is not None, f"未收到 error 事件: {msg_types(evs)}"
        assert err["msg"]["code"] == "per_turn_input_tokens_exceeded"
        assert err["msg"]["details"]["per_turn_input_tokens"] == 4
        assert err["msg"]["details"]["estimated_input_tokens"] > 4
        assert "turn_aborted" in msg_types(evs)


def test_cli_polish_mcp_auth_and_compact_trigger_ratio_regression(sandbox) -> None:
    """校验 CLI help、`mcp auth`、`update` 路径及 `compact.trigger_ratio` 持久化保留。"""
    require_binary()
    help_proc = run_cli(sandbox, "--help")
    assert help_proc.returncode == 0
    for cmd in ("hooks", "preference", "skill"):
        assert cmd in help_proc.stdout

    mcp_help = run_cli(sandbox, "mcp", "--help")
    assert mcp_help.returncode == 0
    assert "auth" in mcp_help.stdout

    upd_proc = run_cli(sandbox, "update", "--check-only")
    assert upd_proc.returncode == 0
    assert "crates/runtime/cli" in upd_proc.stdout
    assert "crates/zhuye-cli" not in upd_proc.stdout

    set_ratio = run_cli(sandbox, "config", "set", "compact.trigger_ratio", "0.75")
    assert set_ratio.returncode == 0, set_ratio.stderr
    set_tokens = run_cli(sandbox, "config", "set", "compact.trigger_tokens", "16000")
    assert set_tokens.returncode == 0, set_tokens.stderr
    ls_proc = run_cli(sandbox, "config", "ls")
    assert ls_proc.returncode == 0, ls_proc.stderr
    assert "compact.trigger_ratio" in ls_proc.stdout and "0.75" in ls_proc.stdout
    assert "compact.trigger_tokens" in ls_proc.stdout and "16000" in ls_proc.stdout
