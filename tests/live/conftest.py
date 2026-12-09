"""实模型演练层 · 公共设施(模型来源、能力探测、隔离环境)。

## 这一层测什么

能力覆盖层(`tests/functional/`)用 mock provider,断言确定性行为;
本层用**真实模型**跑同一条引擎链路,断言的是**协议形状与运行时行为**
(事件序、终态、工具调用成对、失败分类),**不断言具体回答文本** ——
真实模型的输出不确定,逐字断言只会制造假失败。

## 模型从哪来

**从 provider 接口实时获取**,不写死模型 id:

1. `ZHUYE_LIVE_MODELS` 显式给了逗号分隔列表 → 用它;
2. 否则调 `zhuye models list --free-only --json` 拿清单 →
   逐个做**能力探测**(带 `tools` 的最小请求;provider 拒绝 tools 的模型
   标为「跳过」而不是「失败」)→ 取前 N 个。

模型集合由上游决定,随时可能增删 —— 写死必然腐烂。

## 跑法

```bash
ZHUYE_LIVE=1 ./tests/run_all.sh live                      # 真模型(需外网与额度)
ZHUYE_LIVE=1 ZHUYE_LIVE_GATEWAY=1 ./tests/run_all.sh live  # 本地假 provider,零 token
```

不设 `ZHUYE_LIVE=1` 时全部用例 skip,退出码 0,**不发起任何网络请求**。

## 网关后端(`ZHUYE_LIVE_GATEWAY=1`)

与实模型后端跑**同一批用例、同一套协议形状断言**,但模型调用由能力
覆盖层的共享假 provider(`tests/functional/gateway.py`)在本进程内应答
—— 走真实 HTTP/SSE wire,零 token、零外网,可进 CI。

本层的断言本就是协议形状级(与模型内容无关),适合确定性复跑;差别在:

- `live_matrix` 不探测外网,恒为单个虚拟模型(支持 tools);
- 模型回复由**按用户输入匹配的确定脚本**给出 —— 实模型后端里「模型
  没按预期调用工具就 skip」的分支在网关后端下必然不触发,工具类断言
  变成硬断言(这正是实模型后端测不到的确定性);
- 限流类用例(X1)由网关注入 429 确定性触发,而不是等上游碰巧限流。
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path

import pytest

# 复用能力覆盖层的原始 wire 设施(不复制一份)。
_TESTS_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(_TESTS_DIR / "functional"))

from gateway import ScriptedGateway  # noqa: E402
from wire import ZHUYE_BIN, Sandbox  # noqa: E402

# 实模型首字可能很慢(免费池实测 >30s,思考阶段可静默 60~70s),
# 因此 live 层的事件等待预算比 mock 层宽得多。
LIVE_DRAIN_TIMEOUT = float(os.environ.get("ZHUYE_LIVE_DRAIN_TIMEOUT", "180"))

# 免费池默认车道:Kilo 公共网关(免 Key、无客户端指纹门)。
DEFAULT_BASE_URL = os.environ.get(
    "ZHUYE_LIVE_BASE_URL", "https://api.kilo.ai/api/gateway"
)
# 免 Key 端点:默认空字符串(配合「空 api_key 不发 Authorization 头」)。
DEFAULT_API_KEY = os.environ.get("ZHUYE_LIVE_API_KEY", "")

# 模型矩阵规模(仅在未显式指定模型时生效)。
MODEL_COUNT = int(os.environ.get("ZHUYE_LIVE_MODEL_COUNT", "3"))

# 单个模型的能力探测超时(秒)—— 探测失败即视为「该模型不可用」。
PROBE_TIMEOUT = float(os.environ.get("ZHUYE_LIVE_PROBE_TIMEOUT", "90"))


def live_enabled() -> bool:
    """是否启用实模型层(默认关闭)。"""
    return os.environ.get("ZHUYE_LIVE", "").strip() not in ("", "0", "false")


def gateway_backend() -> bool:
    """是否用本地假 provider 后端(网关模式)替代真实模型。"""
    return os.environ.get("ZHUYE_LIVE_GATEWAY", "").strip() not in ("", "0", "false")


# 网关后端下每个 `live_session` 最多应答的模型调用数(脚本耗尽后网关回
# 固定兜底文案,用例不会挂死)。
_GATEWAY_MODEL = "gateway-live-1"


def _tool_call(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


def _text(text: str) -> dict:
    return {"type": "text", "text": text}


def gateway_script_for(prompt: str) -> list[dict]:
    """按用户输入给 live 层用例选确定脚本。

    live 层用例的输入文本是固定的;按关键词路由到能触发该用例被测行为
    的脚本。未命中关键词的输入一律回一句话(协议形状用例只需有正文)。
    """
    if "definitely_not_a_registered_tool" in prompt:
        # T2:调用不存在的工具 → is_error,随后正常收尾。
        return [_tool_call("definitely_not_a_registered_tool", {}), _text("该工具不存在。")]
    if "echo live-probe" in prompt:
        # T3:工具输出流式回传(bash 执行 echo)。
        return [_tool_call("bash", {"command": "echo live-probe"}), _text("已执行 echo。")]
    if "streamed-args-probe" in prompt:
        # T4:工具参数分片流式下发(tool_call_delta -> tool_call_args_delta)。
        return [
            {"type": "tool_call_delta", "name": "echo", "chunks": ['{"text":', '"streamed-args-probe"}']},
            _text("参数分片工具已完成。"),
        ]
    if "read" in prompt and "probe.txt" in prompt:
        # T1:读真实存在的文件。
        return [_tool_call("read", {"path": "probe.txt"}), _text("已读取 probe.txt。")]
    if "echo" in prompt and "hello" in prompt:
        # M2:调 echo 工具。
        return [_tool_call("echo", {"text": "hello"}), _text("hello")]
    if "JSON" in prompt or "json" in prompt:
        # M3:结构化输出(纯提示约束)。
        return [_text('{"ok": true, "lang": "zh"}')]
    marker_pos = prompt.find("ZX-MARK-")
    if marker_pos >= 0:
        # M4:长上下文锚定 —— 复述标记。
        marker = prompt[marker_pos:].split("。")[0].split(",")[0].strip()
        return [_text(marker)]
    return [_text("好的,收到。")]


# ── 模型清单(从 provider 接口获取)──────────────────────────────────────────


def fetch_free_models(base_url: str, api_key: str) -> list[dict]:
    """拉取 provider 的免费模型清单。

    走 `zhuye models list --free-only --json` —— 免费判定规则只有一份
    实现(在 Rust 侧),不在 Python 里重写一遍。
    """
    home = Path(os.environ.get("ZHUYE_LIVE_TMP_HOME", "/tmp")) / "zhuye-live-models"
    home.mkdir(parents=True, exist_ok=True)
    (home / ".zhuye").mkdir(exist_ok=True)
    (home / ".zhuye/config.toml").write_text(
        "[active]\nprovider = \"openai\"\n\n"
        "[openai]\n"
        f"api_key = \"{api_key}\"\n"
        f"base_url = \"{base_url}\"\n"
        "timeout_secs = 300\n"
        "model = \"free\"\n\n"
        "[[openai.credentials]]\n"
        "label = \"live\"\n"
        f"api_key = \"{api_key}\"\n"
        f"base_url = \"{base_url}\"\n"
        "model = \"free\"\n"
    )
    env = Sandbox(home=home, cwd=home).env()
    proc = subprocess.run(
        [str(ZHUYE_BIN), "models", "list", "--free-only", "--json"],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"zhuye models list 失败(rc={proc.returncode}):{proc.stderr.strip()}"
        )
    payload = json.loads(proc.stdout)
    return payload.get("models", [])


def probe_tool_support(base_url: str, api_key: str, model: str) -> tuple[bool, str]:
    """能力探测:该模型是否支持 tools。

    返回 `(supported, reason)`。**关键区分**:provider 拒绝 tools(400)与
    上游限流/故障(429/5xx/网络)是两回事 —— 前者说明「该模型不支持
    tools」,后者只说明「现在问不了」。把 429 当成「不支持 tools」会
    误杀本来可用的模型。
    """
    body = json.dumps(
        {
            "model": model,
            "messages": [{"role": "user", "content": "Say OK"}],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "probe_tool",
                        "description": "probe",
                        "parameters": {
                            "type": "object",
                            "properties": {"x": {"type": "string"}},
                        },
                    },
                }
            ],
            "max_tokens": 64,
            "stream": False,
        }
    ).encode()
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}/v1/chat/completions",
        data=body,
        method="POST",
        headers={"Content-Type": "application/json"},
    )
    if api_key:
        req.add_header("Authorization", f"Bearer {api_key}")
    try:
        with urllib.request.urlopen(req, timeout=PROBE_TIMEOUT) as resp:
            return resp.status == 200, f"http_{resp.status}"
    except urllib.error.HTTPError as exc:
        detail = ""
        try:
            detail = exc.read().decode("utf-8", "replace")[:160]
        except Exception:  # noqa: BLE001 - 诊断信息尽力而为
            pass
        if exc.code == 429 or exc.code >= 500:
            # 限流 / 上游故障 —— 「暂时问不了」,不是「不支持 tools」。
            return True, f"unavailable_http_{exc.code}"
        return False, f"http_{exc.code}:{detail}"
    except Exception as exc:  # noqa: BLE001 - 网络异常:同样按「暂时问不了」处理
        return True, f"unavailable:{exc}"


def resolve_models() -> list[tuple[str, bool, str]]:
    """解析本次要跑的模型矩阵。

    返回 `[(model_id, supports_tools, reason)]`。
    """
    explicit = os.environ.get("ZHUYE_LIVE_MODELS", "").strip()
    if explicit:
        candidates = [m.strip() for m in explicit.split(",") if m.strip()]
        probed: list[tuple[str, bool, str]] = []
        for model in candidates:
            ok, reason = probe_tool_support(DEFAULT_BASE_URL, DEFAULT_API_KEY, model)
            probed.append((model, ok, reason))
        return probed

    entries = fetch_free_models(DEFAULT_BASE_URL, DEFAULT_API_KEY)
    if not entries:
        raise RuntimeError(
            "provider 清单里没有免费模型;检查 ZHUYE_LIVE_BASE_URL / 出口地区"
        )
    # 清单按 id 排序后取前 N 个 —— 确定性可复现。
    entries = sorted(entries, key=lambda e: e.get("id", ""))
    picked: list[tuple[str, bool, str]] = []
    for entry in entries:
        if len(picked) >= MODEL_COUNT:
            break
        model = entry.get("id")
        if not model:
            continue
        ok, reason = probe_tool_support(DEFAULT_BASE_URL, DEFAULT_API_KEY, model)
        picked.append((model, ok, reason))
    return picked


# ── fixtures ───────────────────────────────────────────────────────────────


@pytest.fixture(scope="session")
def live_gateway():
    """网关后端的常驻假 provider(session 级,所有用例共享)。

    回复脚本由 `_route` 按请求里的**最后一条用户输入**选段;限流类用例
    (输入含「限流观察」)确定性地先吃一次 HTTP 429 再正常应答。
    """
    if not (live_enabled() and gateway_backend()):
        yield None
        return

    def _route(request: dict, req_no: int) -> list[dict] | None:
        prompt = ""
        # 跳过引擎合成的 `<system-reminder>` 尾部提醒消息(turn-meter / 来源说明 /
        # hook 注入):脚本路由必须命中「最后一条真实用户输入」,否则关键词选段
        # 会落空走到兜底应答(T2/T3 等按关键词路由的用例会拿到错误脚本)。
        for message in reversed(request.get("messages") or []):
            if message.get("role") != "user":
                continue
            content = message.get("content")
            if isinstance(content, str):
                text = content
            elif isinstance(content, list):
                text = " ".join(str(b.get("text", "")) for b in content if isinstance(b, dict))
            else:
                continue
            if text.lstrip().startswith("<system-reminder>"):
                continue
            prompt = text
            break
        if "限流观察" in prompt:
            # X1:确定性地触发一次 429(之后凭据进入冷却,引擎发 routing 事件)。
            return [{"type": "status", "code": 429, "retry_after": 60}]
        return gateway_script_for(prompt)

    gateway = ScriptedGateway(dialect="openai", script=[], router=_route,
                              usage={"input": 120, "output": 30})
    yield gateway
    gateway.close()


@pytest.fixture(scope="session")
def live_matrix(live_gateway) -> list[tuple[str, bool, str]]:
    """模型矩阵(session 级)。未启用时整个 session 跳过。"""
    if not live_enabled():
        pytest.skip("实模型层未启用(设 ZHUYE_LIVE=1 开启)")
    if gateway_backend():
        # 网关后端:单个虚拟模型,确定支持 tools,不探测外网。
        return [(_GATEWAY_MODEL, True, "gateway")]
    try:
        matrix = resolve_models()
    except Exception as exc:  # noqa: BLE001 - 清单拉取失败 = 环境不可用
        pytest.skip(f"无法获取模型清单:{exc}")
    if not matrix:
        pytest.skip("没有可用模型")
    return matrix


@pytest.fixture()
def live_sandbox(tmp_path: Path, live_matrix, live_gateway) -> Sandbox:
    """隔离 HOME + cwd,并写入指向模型来源的配置。

    配置里用**具体模型 id**(由清单选出)而不是 `free` —— live 层要能精确
    断言「本轮跑的是哪个模型」。网关后端下指向 session 级的本地假 provider。
    """
    home = tmp_path / "home"
    cwd = tmp_path / "cwd"
    (home / ".zhuye").mkdir(parents=True)
    cwd.mkdir(parents=True)
    model = live_matrix[0][0]
    if gateway_backend():
        assert live_gateway is not None
        base_url, api_key, group = live_gateway.base_url, "", "livegw"
    else:
        base_url, api_key, group = DEFAULT_BASE_URL, DEFAULT_API_KEY, "openai"
    if gateway_backend():
        assert live_gateway is not None
        base_url, api_key, group_id = live_gateway.base_url, "", "livegw"
    else:
        base_url, api_key, group_id = DEFAULT_BASE_URL, DEFAULT_API_KEY, "openai"
    # 模型组(v2 唯一接入单元):组 id = 模型 spec 前缀。真实后端沿用保留
    # 组名 `openai`(兼容历史配置形态);网关后端用自定义组 id。
    (home / ".zhuye/config.toml").write_text(
        "# 实模型演练层配置:关闭全部内置 hook(只验引擎行为,不验 hook 计时)\n"
        "[hooks]\nenabled = []\n\n"
        "[[model_group]]\n"
        f'id = "{group_id}"\n'
        'endpoint = "openai"\n'
        f"api_key = {json.dumps(api_key)}\n"
        f"base_url = {json.dumps(base_url)}\n"
        "timeout_secs = 300\n"
        f"model = {json.dumps(model)}\n\n"
        "[active]\n"
        f'group = "{group_id}"\n'
    )
    if gateway_backend():
        # T1 让模型读的真实文件夹具(真模型后端下模型读不到会自行处理;
        # 网关后端脚本直接调 read,夹具必须存在才能硬断言成功)。
        (cwd / "probe.txt").write_text("live-probe\n", encoding="utf-8")
    return Sandbox(home=home, cwd=cwd)


@pytest.fixture()
def live_session(live_sandbox, live_matrix):
    """起 `zhuye serve` 会话(真实模型或网关后端的本地假 provider)。"""
    from wire import ServeSession

    created: list[ServeSession] = []
    # 模型 spec 前缀 = 配置里的组 id;两种后端统一经 ZHUYE_MODEL 显式指定,
    # 不依赖「首个有凭据的组」的兜底解析。
    spec = f"{'livegw' if gateway_backend() else 'openai'}/{live_matrix[0][0]}"

    def _make(args: list[str] | None = None, env: dict[str, str] | None = None):
        merged = {"ZHUYE_MODEL": spec, **(env or {})}
        s = ServeSession(
            live_sandbox,
            args=args,
            env=merged,
            timeout=LIVE_DRAIN_TIMEOUT,
        )
        created.append(s)
        return s

    yield _make
    for s in created:
        try:
            s.close(timeout=5.0)
        except Exception:  # noqa: BLE001 - 收尾尽力而为
            pass


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    """把各阶段的 report 挂到 item 上(诊断 fixture 需要知道是否失败)。"""
    outcome = yield
    rep = outcome.get_result()
    setattr(item, f"rep_{rep.when}", rep)


@pytest.fixture(autouse=True)
def _live_diagnostics(request, live_sandbox):
    """用例失败时打印配置路径与脱敏后的 serve stderr。"""
    yield
    rep = getattr(request.node, "rep_call", None)
    if rep is not None and rep.failed:
        cfg = live_sandbox.home / ".zhuye/config.toml"
        print("\n──── 实模型层失败诊断 ────")
        print(f"[config] {cfg}")
        for stderr in sorted(live_sandbox.cwd.glob("serve-*.stderr")):
            print("[serve stderr] 末尾 30 行:")
            lines = stderr.read_text(errors="replace")
            if DEFAULT_API_KEY:
                lines = lines.replace(DEFAULT_API_KEY, "[已隐藏]")
            print("\n".join(lines.splitlines()[-30:]))
        print("─────────────────────────")
