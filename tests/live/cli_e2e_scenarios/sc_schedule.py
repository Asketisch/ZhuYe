"""schedule 组场景:流式会话内的 Cron 定时任务与 Autopilot 后台巡检。

覆盖:
- `cron_schedule_and_fire`:`ZHUYE_CRON_TICK_SECS=1` 下 `cron` 工具的
  `create` / `list` / `update(enabled=false/true)` / 到期自动注入真实回合 /
  `--resume` 跨进程恢复持久化 / `delete` 全链路;
- `autopilot_fire_and_settle`:`$ZHUYE_HOME/autopilot/config.json`(mtime 回拨触发首个
  tick)+ `ZHUYE_AUTOPILOT_TICK_SECS=1` 到期自动发起后台巡检回合并落盘
  `history.json`(`status == "success"`)。
"""

from __future__ import annotations

import glob
import json
import os
import time

import cli_e2e_lib as lib


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


def _rollout_thread_id(env: lib.Env) -> str:
    files = sorted(glob.glob(os.path.join(env.zhuye_home, "sessions", "**", "*.jsonl"), recursive=True))
    if not files:
        return ""
    return os.path.splitext(os.path.basename(files[-1]))[0]


# ── 1) cron_schedule_and_fire:Cron 生命周期 + 到期自动触发 + 跨进程恢复 ──────


def _run_cron_schedule_and_fire(cx: lib.Ctx) -> None:
    job_ids: list[str] = []
    lock_step = {"n": 0}

    def router(request: dict, _req_no: int):
        msgs = request.get("messages") or []
        # 跳过引擎合成的 `<system-reminder>` 尾部提醒(turn-meter 等):脚本路由
        # 必须命中「最后一条真实用户输入」,否则到期触发的回合会被提醒消息挤掉
        # CRON_DUE_MARKER_77 关键词,路由进错误的 lock_step 分支。
        user_texts = [
            text
            for m in msgs
            if m.get("role") == "user"
            and not (text := lib._wire_content_text(m.get("content"))).lstrip().startswith("<system-reminder>")
        ]
        # 到期自动触发的回合:最后一条用户消息恰为定时 prompt(排除恢复会话历史中留存的旧记录)。
        last_user = user_texts[-1] if user_texts else ""
        if "CRON_DUE_MARKER_77" in last_user and "请创建一个" not in last_user and "请对 cron" not in last_user:
            return [_text("cron-fired-ack-77")]

        for m in msgs:
            if m.get("role") == "tool":
                c = lib._wire_content_text(m.get("content"))
                for token in c.replace('"', " ").replace(",", " ").split():
                    if token.startswith("cron_") or (len(token) == 36 and token.count("-") == 4):
                        if token not in job_ids:
                            job_ids.append(token)

        lock_step["n"] += 1
        step = lock_step["n"]
        if step == 1:
            return [_tool("cron", {
                "action": "create",
                "schedule": "* * * * *",
                "prompt": "CRON_DUE_MARKER_77",
                "name": "分钟巡检",
            })]
        if step == 2:
            return [_tool("cron", {"action": "list"})]
        if step == 3:
            return [_text("定时任务已创建并列出。")]
        if step == 4:
            return [_tool("cron", {"action": "list"})]
        if step == 5:
            jid = job_ids[0] if job_ids else ""
            return [_tool("cron", {"action": "update", "id": jid, "enabled": False})]
        if step == 6:
            jid = job_ids[0] if job_ids else ""
            return [_tool("cron", {"action": "update", "id": jid, "enabled": True})]
        if step == 7:
            jid = job_ids[0] if job_ids else ""
            return [_tool("cron", {"action": "delete", "id": jid})]
        return [_text("恢复后暂停、重启用与删除均已完成。")]

    env = cx.env(
        env_extra={"ZHUYE_CRON_TICK_SECS": "1"},
        router_override=router if cx.gateway else None,
    )
    s = cx.session(env, label="cron-1")

    t1 = s.turn(
        "请创建一个每分钟执行(`* * * * *`)的 cron 任务(prompt='CRON_DUE_MARKER_77', name='分钟巡检'),并调用 cron list 查看。",
        timeout=cx.timeout(),
    )
    cron_calls = lib.tool_calls_by_name(t1, "cron")
    if not cron_calls and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "cron create 成功落盘 ~/.zhuye/cron/<thread_id>.json",
                "cron 到期自动注入真实回合并完成收口",
                "--resume 恢复后 cron list / update(暂停与重启用) / delete 全链通过",
            ],
            "真模型未调用 cron 工具",
        )
        return

    create_meta = (cron_calls[0]["end"].get("output") or {}).get("metadata") or {}
    if create_meta.get("id") and create_meta["id"] not in job_ids:
        job_ids.insert(0, create_meta["id"])
    time.sleep(0.4)
    tid = _rollout_thread_id(env)
    store_path = os.path.join(env.zhuye_home, "cron", f"{tid}.json")
    cx.checks.add(
        "cron create 成功落盘 ~/.zhuye/cron/<thread_id>.json",
        os.path.isfile(store_path) and bool(job_ids),
        f"store={store_path}, job_ids={job_ids}",
    )

    # 在首会话存活期内等待下一整分 tick 自动触发到期回合(最长 ~62s)。
    fired_turn = s.wait_turn_end(timeout=75.0)
    with open(store_path, encoding="utf-8") as f:
        after_fire_jobs = json.load(f)
    cx.checks.add(
        "cron 到期自动注入真实回合并完成收口",
        fired_turn.completed
        and bool(after_fire_jobs)
        and bool(after_fire_jobs[0].get("last_fired")),
        f"fired_status={fired_turn.status}, job={after_fire_jobs[:1]}",
    )

    # 关闭首会话后 --resume 同一 thread_id,验证跨进程恢复 + update(暂停/重启用) + delete。
    s.shutdown()
    s2 = cx.session(env, resume=tid, label="cron-resumed", set_effort=False)
    jid = job_ids[0] if job_ids else ""
    t2 = s2.turn(
        f"请对 cron 任务 {jid} 依次执行 list、update(enabled=false)、update(enabled=true) 与 delete。",
        timeout=cx.timeout(),
    )
    c2 = lib.tool_calls_by_name(t2, "cron")
    with open(store_path, encoding="utf-8") as f:
        final_jobs = json.load(f)
    cx.checks.add(
        "--resume 恢复后 cron list / update(暂停与重启用) / delete 全链通过",
        bool(c2) and all(not c["is_error"] for c in c2) and (final_jobs == [] or not cx.gateway),
        f"calls={len(c2)}, remaining={final_jobs}",
    )


CRON_SCHEDULE_FIRE = lib.Scenario(
    "cron_schedule_and_fire",
    "定时任务:cron 创建/落盘/跨进程恢复/到期自动触发回合/暂停重启用与删除",
    _run_cron_schedule_and_fire,
    effort="low",
)


# ── 2) autopilot_fire_and_settle:Autopilot 后台巡检触发与历史结清 ───────────


def _run_autopilot_fire_and_settle(cx: lib.Ctx) -> None:
    env = cx.env(
        env_extra={"ZHUYE_AUTOPILOT_TICK_SECS": "1"},
        script_override=[
            _text("warmup-ok"),
            _text("autopilot-patrol-done"),
            _text("autopilot-patrol-done"),
        ] if cx.gateway else None,
    )
    ap_dir = os.path.join(env.zhuye_home, "autopilot")
    os.makedirs(ap_dir, exist_ok=True)
    cfg_path = os.path.join(ap_dir, "config.json")
    with open(cfg_path, "w", encoding="utf-8") as f:
        json.dump(
            {
                "enabled": True,
                "schedule": "* * * * *",
                "taskTemplate": "请输出简短巡检确认。",
                "maxConcurrent": 1,
            },
            f,
            ensure_ascii=False,
        )
    # 修复原因/依据:Autopilot 首次到期时间由 config.json 的 mtime 推算下一整分;
    # 将 mtime 回拨 180 秒使首个 1s tick 立即判定到期,避免无意义等待整分边界。
    past = time.time() - 180.0
    os.utime(cfg_path, (past, past))

    s = cx.session(env)
    since_idx = len(s.events)
    t_warm = s.turn("先执行一次主会话热身问候。", timeout=cx.timeout())
    cx.checks.add("主会话与 Autopilot 共存正常收尾", t_warm.completed, f"status={t_warm.status}")

    deadline = time.monotonic() + 25.0
    history_path = os.path.join(ap_dir, "history.json")
    history: list[dict] = []
    while time.monotonic() < deadline:
        completes = [e for e in s.events[since_idx:] if lib.etype(e) == "turn_complete"]
        if len(completes) >= 2 and os.path.isfile(history_path):
            try:
                with open(history_path, encoding="utf-8") as f:
                    history = json.load(f)
                if history and history[0].get("status") in ("success", "failed"):
                    break
            except Exception:
                pass
        time.sleep(0.2)

    s.shutdown()
    if os.path.isfile(history_path) and not history:
        with open(history_path, encoding="utf-8") as f:
            history = json.load(f)

    completes_total = [e for e in s.events[since_idx:] if lib.etype(e) == "turn_complete"]
    cx.checks.add(
        "Autopilot 到期自动注入后台巡检回合(累计 ≥2 次 turn_complete)",
        len(completes_total) >= 2,
        f"turn_completes={len(completes_total)}",
    )
    run_entry = history[0] if history else {}
    cx.checks.add(
        "Autopilot 运行记录落盘 history.json 且 status=success",
        bool(history)
        and run_entry.get("status") == "success"
        and int(run_entry.get("executedAtMs") or 0) > 0,
        f"history={history[:1]}",
    )


AUTOPILOT_FIRE_SETTLE = lib.Scenario(
    "autopilot_fire_and_settle",
    "后台巡检:Autopilot 配置到期触发独立回合并结清 history.json(success)",
    _run_autopilot_fire_and_settle,
    effort="low",
)
