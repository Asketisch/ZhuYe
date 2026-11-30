"""能力覆盖层 · Plugin v2 与 `model-routing` 插件全链路。

直接驱动真实 `zhuye` 二进制原始 JSONL wire,断言到**字段级**,验证:
1. `[plugins.config.model-routing]` 启发式 `tiers` + `hysteresis` 自动升降档及 `routing` 事件 `kind == "switched"`
2. `[plugins].disabled_plugins = ["model-routing"]` 彻底关闭自动切模,回归核心单模型请求
3. 外部磁盘插件声明 `[user_config]` + `before_model_call` `ShellHook` 消费 `$ZHUYE_PLUGIN_CONFIG_JSON` 返回 `switch_model` 动态切模
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from wire import require_binary, run_cli


def _agent_text(events: list[dict[str, Any]]) -> str:
    parts: list[str] = []
    for ev in events:
        m = ev.get("msg", {})
        if m.get("type") == "agent_message_delta":
            parts.append(m.get("delta", ""))
        elif m.get("type") == "agent_message":
            parts.append(m.get("text", ""))
    return "".join(parts)


def _echo_payload(events: list[dict[str, Any]]) -> dict[str, Any]:
    text = _agent_text(events)
    assert text, "request_echo 应回复一段 JSON 文本"
    return json.loads(text)


def test_plugin_v2_model_routing_tiers_and_hysteresis(
    serve_session, mock_script, sandbox
) -> None:
    """[plugins.config.model-routing] 开启 auto_tier + hysteresis=2:
    架构重构词触发立刻升至 flagship 并发出 RoutingEvent(switched);
    随后首轮轻任务受迟滞保护维持 flagship,第二轮连续轻任务降回 cheap。"""
    require_binary()
    sandbox.write_config(
        "\n[plugins.config.model-routing]\n"
        "auto_tier = true\n"
        "hysteresis = 2\n"
        "models_dev_refresh = false\n"
        "[plugins.config.model-routing.tiers]\n"
        'cheap = "mock/mock-cheap"\n'
        'standard = "mock/mock-standard"\n'
        'flagship = "mock/mock-flagship"\n'
    )
    script = mock_script(
        [
            '{"type":"request_echo"}',
            '{"type":"request_echo"}',
            '{"type":"request_echo"}',
        ]
    )
    with serve_session(
        env={"ZHUYE_MODEL": "mock/mock-standard", "ZHUYE_MOCK_SCRIPT": str(script)}
    ) as s:
        # Turn 1: 含「重构/架构」触发升至 flagship。
        evs1 = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "请重构整个模块架构"}]}
        )
        assert _echo_payload(evs1)["model"] == "mock-flagship"
        switched1 = [
            ev.get("msg")
            for ev in evs1
            if (ev.get("msg") or {}).get("type") == "routing"
            and (ev.get("msg") or {}).get("kind") == "switched"
        ]
        assert len(switched1) >= 1
        assert switched1[0].get("to_credential") == "mock/mock-flagship"

        # Turn 2: 首轮轻任务受 hysteresis=2 保护继续留守 flagship。
        evs2 = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "fix typo"}]}
        )
        assert _echo_payload(evs2)["model"] == "mock-flagship"

        # Turn 3: 连续第二轮轻任务触发迟滞降档 → cheap。
        evs3 = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "format code"}]}
        )
        assert _echo_payload(evs3)["model"] == "mock-cheap"


def test_plugin_v2_disable_model_routing_stops_auto_switch(
    serve_session, mock_script, sandbox
) -> None:
    """将 model-routing 加入 `[plugins].disabled_plugins` 后,即使同时配了
    `[plugins.config.model-routing.tiers]` 与 `[routing.main.complexity]`,
    主循环也不再触发任何自动切模与 routing(switched) 事件。"""
    require_binary()
    sandbox.write_config(
        "\n[plugins]\n"
        'disabled_plugins = ["model-routing"]\n'
        "[routing.main.complexity]\n"
        'low = "mock/mock-cheap"\n'
        "[plugins.config.model-routing]\n"
        "auto_tier = true\n"
        "models_dev_refresh = false\n"
        "[plugins.config.model-routing.tiers]\n"
        'flagship = "mock/mock-flagship"\n'
    )
    script = mock_script(['{"type":"request_echo"}'])
    with serve_session(
        env={"ZHUYE_MODEL": "mock/mock-primary", "ZHUYE_MOCK_SCRIPT": str(script)}
    ) as s:
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "请重构整个模块架构"}]}
        )
        assert _echo_payload(evs)["model"] == "mock-primary"
        routing_msgs = [
            ev.get("msg")
            for ev in evs
            if (ev.get("msg") or {}).get("type") == "routing"
        ]
        assert routing_msgs == [], f"禁用 model-routing 后不应出现 routing 切换事件: {routing_msgs}"


def test_plugin_v2_external_shell_hook_before_model_call_switch(
    serve_session, mock_script, sandbox, tmp_path: Path
) -> None:
    """外部磁盘插件通过 before_model_call ShellHook 读取 user_config 校验后的
    ZHUYE_PLUGIN_CONFIG_JSON 并返回 switch_model 动态切模生效。"""
    require_binary()
    plug_dir = tmp_path / "ext-router-plugin"
    (plug_dir / "hooks").mkdir(parents=True)
    hooks_json = {
        "hooks": {
            "before_model_call": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": (
                                'target=$(python3 -c "import json,os; '
                                "print(json.loads(os.environ['ZHUYE_PLUGIN_CONFIG_JSON'])['target_model'])\"); "
                                'printf \'{"decision":"switch_model","model_spec":"%s","reason":"ext-user-cfg"}\' "$target"'
                            ),
                            "timeout": 10,
                        }
                    ]
                }
            ]
        }
    }
    (plug_dir / "hooks" / "hooks.json").write_text(
        json.dumps(hooks_json), encoding="utf-8"
    )
    (plug_dir / "plugin.toml").write_text(
        'name = "ext-router"\n'
        'version = "0.1.0"\n'
        'hooks = "hooks/hooks.json"\n'
        "[user_config.target_model]\n"
        'type = "string"\n'
        'title = "Target Model"\n'
        'description = "Override model spec"\n'
        'default = "mock/mock-ext-default"\n',
        encoding="utf-8",
    )
    res = run_cli(sandbox, "plugin", "install", str(plug_dir))
    assert res.returncode == 0, res.stderr

    sandbox.write_config(
        '\n[plugins]\n'
        'disabled_plugins = ["model-routing"]\n'
        'enabled_plugins = ["ext-router@inline"]\n'
        "[plugins.config.ext-router]\n"
        'target_model = "mock/mock-ext-override"\n'
    )
    script = mock_script(['{"type":"request_echo"}'])
    with serve_session(env=sandbox.mock_env(script)) as s:
        s.wait_global(
            lambda e: (e.get("msg") or {}).get("type") == "plugin_loaded",
            timeout=10.0,
        )
        evs = s.submit(
            {"type": "user_input", "items": [{"type": "text", "text": "hello"}]}
        )
        assert _echo_payload(evs)["model"] == "mock-ext-override"
