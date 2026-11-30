#!/usr/bin/env python3
"""cli_e2e_run.py —— 单场景执行器(由 cli_e2e.sh 逐场景调用)。

一个场景一个进程:崩溃 / 超时 / serve 异常都被隔离在本进程内,结果经
`--result` JSON 交付,套件入口把每个检查项折成一条 tcase。

双轨模式:
- `--gateway`:本地 HTTP/SSE 假网关回放预置模型响应数据(真实 Provider 链路,零 token);
- 不带 `--gateway`:连接 cli_e2e.toml 中的真实大模型服务运行。

退出码:0 = PASS;2 = SKIP(环境性跳过或当前模式下场景不适用);
1 = FAIL。结果 JSON 形状:

    {"scenario", "title", "status": "PASS|FAIL|SKIP",
     "checks": [{"name", "status": "pass|fail|skip", "detail"}],
     "metrics": {...}, "session_id", "work"}
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# 共享网关设施位于 tests/functional/gateway.py。
sys.path.insert(0, os.path.join(os.path.dirname(HERE), "functional"))

import cli_e2e_lib as lib  # noqa: E402
from cli_e2e_scenarios import SCENARIOS  # noqa: E402


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--scenario", required=True, help="场景名(见 cli_e2e_scenarios)")
    ap.add_argument("--bin", required=True, help="zhuye CLI 二进制路径")
    ap.add_argument("--work", required=True, help="本场景的临时工作根(隔离 HOME / 工作区落此)")
    ap.add_argument("--toml", required=True, help="测试配置 cli_e2e.toml")
    ap.add_argument("--result", required=True, help="结果 JSON 输出路径")
    ap.add_argument(
        "--gateway",
        action="store_true",
        help="网关模式(本地假 provider 按真实 HTTP/SSE wire 回放模型响应数据,零 token)",
    )
    args = ap.parse_args()

    if args.scenario not in SCENARIOS:
        print(f"未知场景:{args.scenario}(可用:{', '.join(sorted(SCENARIOS))})", file=sys.stderr)
        return 1
    scenario = SCENARIOS[args.scenario]
    cfg = lib.load_config(args.toml)
    # 场景参数 = 注册默认值 ← toml [scenarios.<name>](字段级覆盖)。
    params = {**scenario.defaults, **(cfg.get("scenarios") or {}).get(args.scenario, {})}

    result = {
        "scenario": scenario.name,
        "title": scenario.title,
        "status": "FAIL",
        "checks": [],
        "metrics": {},
        "session_id": None,
        "work": args.work,
    }
    if not args.gateway and scenario.gateway_only:
        result["status"] = "SKIP"
        result["checks"] = [
            {
                "name": "真实模型适用性",
                "status": "skip",
                "detail": "场景依赖本地网关确定性构造(小窗口阈值/HTTP 429/流内断连/特定方言),仅在网关模式运行",
            }
        ]
        return finish(result, args.result)

    cx = lib.Ctx(scenario, cfg, params, args.work, args.bin, gateway=args.gateway)
    try:
        scenario.run(cx)
    except lib.WaitTimeout as e:
        cx.checks.add("场景执行未超时", False, str(e))
    except lib.SessionDied as e:
        cx.checks.add("serve 进程存活到场景结束", False, str(e))
    except Exception:
        cx.checks.add("场景执行无未捕获异常", False, traceback.format_exc(limit=8))
    finally:
        result["session_id"] = next((s.session_id for s in cx.sessions if s.session_id), None)
        cx.close_all()
    result["checks"] = cx.checks.items
    result["metrics"] = cx.metrics
    result["status"] = cx.checks.status
    return finish(result, args.result)


def finish(result: dict, path: str) -> int:
    with open(path, "w", encoding="utf-8") as f:
        json.dump(result, f, ensure_ascii=False, indent=2)
    print(json.dumps(result, ensure_ascii=False))
    return {"PASS": 0, "SKIP": 2}.get(result["status"], 1)


if __name__ == "__main__":
    sys.exit(main())
