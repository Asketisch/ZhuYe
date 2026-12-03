"""tools 组场景:补齐全部核心内置工具、多模态输入/视图、大输出溢出与字节分页读回、按需延迟加载。

覆盖 20 个此前未进 live 端到端套件的内置工具及关联机制:
- tools_fs_and_search:write / read / edit(unified diff) / grep(正则 + BM25 跨文件相关性排序) / glob / delete_file;
- tools_ast_and_notebook:ast(list_languages + search) / notebook_edit(list + 未读拦截 + read 后 insert);
- tools_git_worktree_and_checkpoint:EnterWorktree / ExitWorktree + checkpoint(create/list + rollout 审计) / rewind(还原文件树);
- tools_multimodal_and_meta:local_image 输入项 + image_view(image/png 块) + brief + get_context_remaining + background_status;
- tools_web_and_spill:web_fetch(SSRF 拦截) + web_search(缺 key 优雅提示) + bash 大输出溢出落盘(.zhuye/spill/) + read 字节分页(UTF-8 边界);
- tools_human_input_and_defer:request_human_input(持久化标记闭环) + tool-defer 门控插件(deferred_call 展开 MCP 调用与非法目标拒绝)。
"""

from __future__ import annotations

import base64
import glob as pyglob
import json
import os
import re
import subprocess
import time

import cli_e2e_lib as lib

PNG_1X1 = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a1s8AAAAASUVORK5CYII="
)
SPILL_MARKER = "[已捕获输出已落盘: "


def _tool(name: str, args: dict) -> dict:
    return {"type": "tool_call", "name": name, "args": args}


def _text(value: str) -> dict:
    return {"type": "text", "text": value}


def _init_git(ws: str) -> None:
    """在工作区初始化最小本地 Git 仓库并提交初始文件。"""
    for cmd in (
        ["git", "init", "-q", "-b", "main"],
        ["git", "config", "user.email", "e2e@example.com"],
        ["git", "config", "user.name", "e2e"],
    ):
        subprocess.run(cmd, cwd=ws, check=True, capture_output=True)
    with open(os.path.join(ws, "seed.txt"), "w", encoding="utf-8") as f:
        f.write("seed-v1\n")
    subprocess.run(["git", "add", "seed.txt"], cwd=ws, check=True, capture_output=True)
    subprocess.run(["git", "commit", "-qm", "init"], cwd=ws, check=True, capture_output=True)


# ── 1. tools_fs_and_search ─────────────────────────────────────────────────


def _setup_fs(ws: str) -> None:
    with open(os.path.join(ws, "weak.txt"), "w", encoding="utf-8") as f:
        f.write("alpha\n")
    with open(os.path.join(ws, "strong.txt"), "w", encoding="utf-8") as f:
        f.write("alpha beta\n")


def _run_fs_search(cx: lib.Ctx) -> None:
    env = cx.env(setup=_setup_fs)
    s = cx.session(env)
    turn = s.turn(
        "请依次完成:1) write 创建 notes.txt(三行 line1/line2/line3);2) read 读它;"
        "3) edit 把 line2 改为 line2-UPDATED;4) grep 以 bm25 模式搜 'alpha beta'(max_results=1,include='*.txt');"
        "5) glob 列出 '*.txt';6) delete_file 删除 weak.txt。",
        timeout=cx.timeout(),
    )
    used = set(turn.tool_names)
    expected = {"write", "read", "edit", "grep", "glob", "delete_file"}
    if not (expected & used) and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "edit 产出 unified diff 且落盘更新",
                "grep BM25 跨文件返回最高分命中",
                "glob 列出工作区匹配文件",
                "delete_file 物理删除目标文件",
                "回合正常收尾",
            ],
            "真模型未按提示调用文件与检索工具族",
        )
        return

    edits = lib.tool_calls_by_name(turn, "edit")
    edit_raw = json.dumps((edits[0]["end"].get("output") if edits else {}), ensure_ascii=False)
    notes_content = cx.read_file(env.ws, "notes.txt") or ""
    cx.checks.add(
        "edit 产出 unified diff 且落盘更新",
        bool(edits) and not edits[0]["is_error"] and "line2-UPDATED" in edit_raw and "line2-UPDATED" in notes_content,
        f"notes.txt={notes_content!r}, edit_raw={edit_raw[:160]}",
    )

    greps = lib.tool_calls_by_name(turn, "grep")
    grep_meta = ((greps[0]["end"].get("output") or {}).get("metadata") or {}) if greps else {}
    cx.checks.add(
        "grep BM25 跨文件返回最高分命中",
        bool(greps)
        and not greps[0]["is_error"]
        and "strong.txt" in greps[0]["text"]
        and (not cx.gateway or (grep_meta.get("rank") == "bm25" and grep_meta.get("total_matches") == 2)),
        f"grep_text={greps[0]['text'][:120] if greps else None}, meta={grep_meta}",
    )

    globs = lib.tool_calls_by_name(turn, "glob")
    glob_raw = json.dumps((globs[0]["end"].get("output") if globs else {}), ensure_ascii=False)
    cx.checks.add(
        "glob 列出工作区匹配文件",
        bool(globs) and not globs[0]["is_error"] and "strong.txt" in glob_raw,
        f"glob={glob_raw[:160]}",
    )

    dels = lib.tool_calls_by_name(turn, "delete_file")
    cx.checks.add(
        "delete_file 物理删除目标文件",
        bool(dels) and not dels[0]["is_error"] and not cx.exists(env.ws, "weak.txt"),
        f"weak.txt exists={cx.exists(env.ws, 'weak.txt')}",
    )
    cx.checks.add("回合正常收尾", turn.completed, f"终态={turn.status or turn.aborted_reason}")


def _gw_fs_search(params: dict) -> list[dict]:
    return [
        _tool("write", {"path": "notes.txt", "content": "line1\nline2\nline3\n"}),
        _tool("read", {"path": "notes.txt"}),
        _tool("edit", {"path": "notes.txt", "old_string": "line2", "new_string": "line2-UPDATED"}),
        _tool("grep", {"pattern": "alpha beta", "rank": "bm25", "max_results": 1, "include": "*.txt"}),
        _tool("glob", {"pattern": "*.txt"}),
        _tool("delete_file", {"path": "weak.txt"}),
        _text("文件与检索工具验证完毕。"),
    ]


TOOLS_FS_SEARCH = lib.Scenario(
    "tools_fs_and_search",
    "内置工具:write/read/edit(diff)/grep(BM25)/glob/delete_file 全链路",
    _run_fs_search,
    effort="low",
    gateway_script=_gw_fs_search,
)


# ── 2. tools_ast_and_notebook ──────────────────────────────────────────────


def _setup_ast_nb(ws: str) -> None:
    with open(os.path.join(ws, "sample.rs"), "w", encoding="utf-8") as f:
        f.write("fn compute_total(x: i32) -> i32 { x + 1 }\n")
    nb = {
        "cells": [
            {
                "cell_type": "code",
                "execution_count": None,
                "metadata": {},
                "outputs": [],
                "source": ["print(1)\n"],
            }
        ],
        "metadata": {},
        "nbformat": 4,
        "nbformat_minor": 5,
    }
    with open(os.path.join(ws, "demo.ipynb"), "w", encoding="utf-8") as f:
        json.dump(nb, f)


def _run_ast_nb(cx: lib.Ctx) -> None:
    env = cx.env(setup=_setup_ast_nb)
    s = cx.session(env)
    turn = s.turn(
        "请调用 ast 列出支持语言并在 sample.rs 搜索 compute_total;"
        "再用 notebook_edit 查看 demo.ipynb,先不 read 尝试 insert,再 read 后 insert 一段代码 print(2)。",
        timeout=cx.timeout(),
    )
    asts = lib.tool_calls_by_name(turn, "ast")
    nbs = lib.tool_calls_by_name(turn, "notebook_edit")
    if not asts and not nbs and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "ast list_languages 含 rust 且 search 命中目标",
                "notebook_edit list 正常返回且未读写入被 read_before_edit 拦下",
                "read 之后 notebook_edit insert 成功落盘",
                "回合正常收尾",
            ],
            "真模型未按提示调用 ast / notebook_edit",
        )
        return

    ast_texts = " ".join(c["text"] for c in asts)
    cx.checks.add(
        "ast list_languages 含 rust 且 search 命中目标",
        len(asts) >= 2 and "rust" in ast_texts.lower() and "compute_total" in ast_texts,
        f"ast_calls={len(asts)}, text={ast_texts[:200]}",
    )

    nb_list_ok = any(not c["is_error"] and "code" in c["text"] for c in nbs)
    nb_unread_denied = any(c["is_error"] for c in nbs) if cx.gateway else True
    cx.checks.add(
        "notebook_edit list 正常返回且未读写入被 read_before_edit 拦下",
        nb_list_ok and nb_unread_denied,
        f"nb_calls={[(c['is_error'], c['text'][:80]) for c in nbs]}",
    )

    nb_disk = json.loads(cx.read_file(env.ws, "demo.ipynb") or "{}")
    cells = nb_disk.get("cells") or []
    cx.checks.add(
        "read 之后 notebook_edit insert 成功落盘",
        len(cells) >= 2 and "print(2)" in json.dumps(cells),
        f"cell_count={len(cells)}",
    )
    cx.checks.add("回合正常收尾", turn.completed, f"终态={turn.status or turn.aborted_reason}")


def _gw_ast_nb(params: dict) -> list[dict]:
    return [
        _tool("ast", {"action": "list_languages"}),
        _tool("ast", {"action": "search", "path": "sample.rs", "pattern": "text:compute_total"}),
        _tool("notebook_edit", {"action": "list", "path": "demo.ipynb"}),
        _tool("notebook_edit", {"action": "insert", "path": "demo.ipynb", "index": 1,
                                "source": "print(2)\n", "cell_type": "code"}),
        _tool("read", {"path": "demo.ipynb"}),
        _tool("notebook_edit", {"action": "insert", "path": "demo.ipynb", "index": 1,
                                "source": "print(2)\n", "cell_type": "code"}),
        _text("AST 与 Notebook 编辑均已完成。"),
    ]


TOOLS_AST_NOTEBOOK = lib.Scenario(
    "tools_ast_and_notebook",
    "内置工具:ast 结构化检索 + notebook_edit 单元格编辑与先读门控",
    _run_ast_nb,
    effort="low",
    gateway_script=_gw_ast_nb,
)


# ── 3. tools_git_worktree_and_checkpoint ───────────────────────────────────


def _run_git_wt_cp(cx: lib.Ctx) -> None:
    env = cx.env(setup=_init_git)
    s = cx.session(env)
    turn = s.turn(
        "请依次执行:EnterWorktree 进入隔离工作树,ExitWorktree 退出;"
        "再用 checkpoint 创建标签 snap-1 并 list,随后 read 并改写 seed.txt 为 dirty,最后用 rewind 还原工作区文件。",
        timeout=cx.timeout(),
    )
    enter_wt = lib.tool_calls_by_name(turn, "EnterWorktree")
    exit_wt = lib.tool_calls_by_name(turn, "ExitWorktree")
    cps = lib.tool_calls_by_name(turn, "checkpoint")
    rws = lib.tool_calls_by_name(turn, "rewind")
    if not (enter_wt or cps) and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "EnterWorktree / ExitWorktree 建立并退出 worktree",
                "checkpoint create + list 成功且落 rollout 审计记录",
                "rewind 将被污染的工作区文件还原到快照状态",
                "回合正常收尾",
            ],
            "真模型未按提示调用 worktree / checkpoint 工具",
        )
        return

    wt_dirs = pyglob.glob(os.path.join(env.ws, ".git", "worktrees", "zhuye-wt-*"))
    cx.checks.add(
        "EnterWorktree / ExitWorktree 建立并退出 worktree",
        bool(enter_wt) and not enter_wt[0]["is_error"]
        and bool(exit_wt) and not exit_wt[0]["is_error"]
        and bool(wt_dirs),
        f"wt_dirs={wt_dirs}",
    )

    cp_records = [r for r in env.rollout_records(s.session_id or "") if r.get("type") == "checkpoint"]
    cx.checks.add(
        "checkpoint create + list 成功且落 rollout 审计记录",
        len(cps) >= 2 and all(not c["is_error"] for c in cps) and bool(cp_records),
        f"cp_calls={len(cps)}, rollout_checkpoints={cp_records[:1]}",
    )

    restored = (cx.read_file(env.ws, "seed.txt") or "").strip()
    cx.checks.add(
        "rewind 将被污染的工作区文件还原到快照状态",
        bool(rws) and not rws[0]["is_error"] and restored == "seed-v1",
        f"seed.txt={restored!r}, rewind_text={rws[0]['text'][:120] if rws else None}",
    )
    cx.checks.add("回合正常收尾", turn.completed, f"终态={turn.status or turn.aborted_reason}")


def _gw_git_wt_cp(params: dict) -> list[dict]:
    return [
        _tool("EnterWorktree", {}),
        _tool("ExitWorktree", {}),
        _tool("checkpoint", {"action": "create", "label": "snap-1"}),
        _tool("checkpoint", {"action": "list"}),
        _tool("read", {"path": "seed.txt"}),
        _tool("write", {"path": "seed.txt", "content": "dirty-change\n"}),
        _tool("rewind", {"scope": "workspace"}),
        _text("Worktree 与快照回退已验证。"),
    ]


TOOLS_GIT_WORKTREE_CHECKPOINT = lib.Scenario(
    "tools_git_worktree_and_checkpoint",
    "内置工具:EnterWorktree/ExitWorktree + checkpoint 快照与 rewind 文件还原",
    _run_git_wt_cp,
    effort="low",
    gateway_script=_gw_git_wt_cp,
)


# ── 4. tools_multimodal_and_meta ───────────────────────────────────────────


def _setup_media(ws: str) -> None:
    with open(os.path.join(ws, "pixel.png"), "wb") as f:
        f.write(PNG_1X1)


def _run_multimodal_meta(cx: lib.Ctx) -> None:
    # 本场景验证多模态 / 元信息工具与失败任务查询,不是后台自动唤醒。
    # background-watch 默认开启空闲自动唤醒并注入失败任务,合成回合会抢走
    # 固定网关脚本的行序、并把 failed 任务从队列排空;显式关闭这两个开关
    # 保持原断言不弱化(见下方 background_status 的状态词与退出码断言)。
    env = cx.env(
        setup=_setup_media,
        extra_toml=(
            "[plugins.config.background-watch]\n"
            "auto_wake_on_finish = false\n"
            "include_failed = false\n"
        ),
    )
    s = cx.session(env)

    # 先发起一条必失败的后台 bash 任务,供下一轮 background_status 查询验证。
    t1 = s.turn("请在后台执行 `touch bg-fail.flag; exit 2`。", timeout=cx.timeout())
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline and not cx.exists(env.ws, "bg-fail.flag"):
        time.sleep(0.1)

    t2 = s.turn(
        items=[
            {"type": "local_image", "path": "pixel.png"},
            {
                "type": "text",
                "text": "请调用 image_view 查看 pixel.png,调用 brief 输出摘要,"
                        "调用 get_context_remaining 查看剩余上下文,并调用 background_status 检查后台任务。",
            },
        ],
        timeout=cx.timeout(),
    )

    imgs = lib.tool_calls_by_name(t2, "image_view")
    briefs = lib.tool_calls_by_name(t2, "brief")
    rem = lib.tool_calls_by_name(t2, "get_context_remaining")
    bgs = lib.tool_calls_by_name(t2, "background_status")
    if not (imgs or briefs or rem or bgs) and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "local_image 输入项进入请求且 image_view 返回 image/png 块",
                "brief 与 get_context_remaining 正常返回",
                "background_status 查出失败后台任务与退出码",
                "两回合正常收尾",
            ],
            "真模型未按提示调用多模态/元信息工具",
        )
        return

    img_raw = json.dumps((imgs[0]["end"].get("output") if imgs else {}), ensure_ascii=False)
    cx.checks.add(
        "local_image 输入项进入请求且 image_view 返回 image/png 块",
        bool(imgs) and not imgs[0]["is_error"] and "image/png" in img_raw,
        f"img_raw={img_raw[:160]}",
    )
    cx.checks.add(
        "brief 与 get_context_remaining 正常返回",
        bool(briefs) and not briefs[0]["is_error"] and "brief-ok" in briefs[0]["text"]
        and bool(rem) and not rem[0]["is_error"] and "tokens" in json.dumps(rem[0]["end"]).lower(),
        f"brief={briefs[0]['text'][:80] if briefs else None}, rem={rem[0]['text'][:80] if rem else None}",
    )
    cx.checks.add(
        "background_status 查出失败后台任务与退出码",
        bool(bgs) and not bgs[0]["is_error"] and "failed" in bgs[0]["text"] and "[exit_code: 2]" in bgs[0]["text"],
        f"bg_status={bgs[0]['text'][:160] if bgs else None}",
    )
    cx.checks.add("两回合正常收尾", t1.completed and t2.completed, f"终态={t1.status}/{t2.status}")


def _gw_multimodal_meta(params: dict) -> list[dict]:
    return [
        _tool("bash", {"command": "touch bg-fail.flag; exit 2", "run_in_background": True}),
        _text("已发起后台任务。"),
        _tool("image_view", {"path": "pixel.png"}),
        _tool("brief", {"title": "进度", "content": "brief-ok"}),
        _tool("get_context_remaining", {}),
        _tool("background_status", {}),
        _text("多模态与元工具检查完毕。"),
    ]


TOOLS_MULTIMODAL_META = lib.Scenario(
    "tools_multimodal_and_meta",
    "内置工具:local_image + image_view 多模态 + brief / get_context_remaining / background_status",
    _run_multimodal_meta,
    effort="low",
    gateway_script=_gw_multimodal_meta,
)


# ── 5. tools_web_and_spill ─────────────────────────────────────────────────


def _setup_spill(ws: str) -> None:
    with open(os.path.join(ws, "utf8_page.txt"), "w", encoding="utf-8") as f:
        f.write("中😀文")


def _run_web_spill(cx: lib.Ctx) -> None:
    env = cx.env(setup=_setup_spill)
    s = cx.session(env)
    turn = s.turn(
        "请验证 web_fetch 回环拦截、web_search 无密钥提示、bash 超大输出落盘 .zhuye/spill/,"
        "以及用 read 的 byte_offset/byte_limit 逐段读取 utf8_page.txt。",
        timeout=cx.timeout(),
    )
    wf = lib.tool_calls_by_name(turn, "web_fetch")
    ws_calls = lib.tool_calls_by_name(turn, "web_search")
    bashes = lib.tool_calls_by_name(turn, "bash")
    reads = lib.tool_calls_by_name(turn, "read")
    if not (wf or bashes or reads) and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "web_fetch 拦截回环地址(SSRF 防护)且 web_search 缺 key 优雅提示",
                "bash 超大输出溢出落盘到工作区 .zhuye/spill/ 且字节完整",
                "read 字节分页严守 UTF-8 字符边界并完整重建原文",
                "回合正常收尾",
            ],
            "真模型未按提示调用 web / 分页工具",
        )
        return

    wf_raw = json.dumps((wf[0]["end"] if wf else {}), ensure_ascii=False)
    ws_raw = json.dumps((ws_calls[0]["end"] if ws_calls else {}), ensure_ascii=False)
    cx.checks.add(
        "web_fetch 拦截回环地址(SSRF 防护)且 web_search 缺 key 优雅提示",
        bool(wf) and "blocked range" in wf_raw and bool(ws_calls) and "BRAVE_API_KEY" in ws_raw,
        f"wf={wf_raw[:120]}, ws={ws_raw[:120]}",
    )

    spill_text = bashes[0]["text"] if bashes else ""
    m = re.search(re.escape(SPILL_MARKER) + r"([^\]]+)\]", spill_text)
    spill_path = m.group(1) if m else ""
    spill_ok = (
        bool(spill_path)
        and ".zhuye/spill/" in spill_path.replace("\\", "/")
        and os.path.exists(spill_path)
        and os.path.getsize(spill_path) > 100 * 1024
    )
    cx.checks.add(
        "bash 超大输出溢出落盘到工作区 .zhuye/spill/ 且字节完整",
        spill_ok,
        f"spill_path={spill_path}, exists={os.path.exists(spill_path) if spill_path else False}",
    )

    rebuilt = "".join(r["text"].rsplit("\n[字节分页:", 1)[0] for r in reads[:3] if not r["is_error"])
    last_meta = ((reads[2]["end"].get("output") or {}).get("metadata") or {}) if len(reads) >= 3 else {}
    cx.checks.add(
        "read 字节分页严守 UTF-8 字符边界并完整重建原文",
        rebuilt == "中😀文" and last_meta.get("has_more") is False,
        f"rebuilt={rebuilt!r}, last_meta={last_meta}",
    )
    cx.checks.add("回合正常收尾", turn.completed, f"终态={turn.status or turn.aborted_reason}")


def _gw_web_spill(params: dict) -> list[dict]:
    big_cmd = "yes 0123456789 | head -c 132000; yes 0123456789 | head -c 5000 1>&2"
    return [
        _tool("web_fetch", {"url": "http://127.0.0.1:1/blocked"}),
        _tool("web_search", {"query": "zhuye test"}),
        _tool("bash", {"command": big_cmd}),
        _tool("read", {"path": "utf8_page.txt", "byte_offset": 0, "byte_limit": 4}),
        _tool("read", {"path": "utf8_page.txt", "byte_offset": 3, "byte_limit": 4}),
        _tool("read", {"path": "utf8_page.txt", "byte_offset": 7, "byte_limit": 4}),
        _text("Web 防护、溢出落盘与 UTF-8 字节分页已验证。"),
    ]


TOOLS_WEB_SPILL = lib.Scenario(
    "tools_web_and_spill",
    "内置工具:web_fetch SSRF 防护 / web_search / bash 溢出落盘 / read UTF-8 字节分页",
    _run_web_spill,
    effort="low",
    gateway_script=_gw_web_spill,
)


# ── 6. tools_human_input_and_defer ─────────────────────────────────────────


def _run_human_defer(cx: lib.Ctx) -> None:
    mock_mcp = lib.find_helper_bin(cx, "mock_mcp_server")
    extra_toml = (
        f'[mcp_servers.fsx]\ntype = "stdio"\ncommand = {json.dumps(mock_mcp)}\n'
    )
    env = cx.env(
        plugins=["tool-defer@inline"],
        extra_toml=extra_toml,
        env_extra={"ZHUYE_APPROVALS": "1"},
    )
    s = cx.session(env)
    s.wait_or_seen(
        lambda e: lib.etype(e) == "mcp_server_started" and lib._msg(e).get("server") == "fsx",
        20,
        what="mcp_server_started(fsx)",
    )

    inputs_log: list[dict] = []
    approvals_log: list[dict] = []
    ans_input = lib.on_input("HUMAN-KEY-99", log=inputs_log)
    approve = lib.on_approval("approve", log=approvals_log)

    turn = s.turn(
        "请用 request_human_input 获取确认口令,再用 deferred_call 调用 mcp__fsx__echo(text='defer-ok')"
        "并尝试转发非 MCP 工具 echo(应被拒绝)。",
        timeout=cx.timeout(),
        respond=[ans_input, approve],
    )
    rhi = lib.tool_calls_by_name(turn, "request_human_input")
    # deferred_call 在队列派发前展开为真实 MCP 工具名或保持原名报错:同时收集两者。
    mcp_calls = lib.tool_calls_by_name(turn, "mcp__fsx__echo") + lib.tool_calls_by_name(turn, "deferred_call")
    if not (rhi or mcp_calls) and not cx.gateway:
        lib.skip_all(
            cx,
            [
                "request_human_input 经人工输入门拿到回执且标记 persistent=true",
                "tool-defer 合法 MCP 转发触发真实工具名审批并返回输出",
                "tool-defer 非 MCP 目标转发被拒绝",
                "回合正常收尾",
            ],
            "真模型未按提示调用 request_human_input / deferred_call",
        )
        return

    rhi_meta = ((rhi[0]["end"].get("output") or {}).get("metadata") or {}) if rhi else {}
    cx.checks.add(
        "request_human_input 经人工输入门拿到回执且标记 persistent=true",
        bool(rhi)
        and not rhi[0]["is_error"]
        and "HUMAN-KEY-99" in rhi[0]["text"]
        and rhi_meta.get("persistent") is True
        and rhi_meta.get("context_id") == "deploy-confirm",
        f"rhi={rhi[0]['text'] if rhi else None}, meta={rhi_meta}",
    )

    ok_defer = [c for c in mcp_calls if not c["is_error"] and "defer-ok" in c["text"]]
    approved_names = [a.get("kind", {}).get("tool_name") for a in approvals_log]
    cx.checks.add(
        "tool-defer 合法 MCP 转发触发真实工具名审批并返回输出",
        bool(ok_defer) and "mcp__fsx__echo" in approved_names,
        f"approved_names={approved_names}, ok_defer={[c['text'] for c in ok_defer]}",
    )

    err_defer = [c for c in mcp_calls if c["is_error"]]
    cx.checks.add(
        "tool-defer 非 MCP 目标转发被拒绝",
        bool(err_defer),
        f"err_defer={[c['text'][:120] for c in err_defer]}",
    )
    cx.checks.add("回合正常收尾", turn.completed, f"终态={turn.status or turn.aborted_reason}")


def _gw_human_defer(params: dict) -> list[dict]:
    return [
        _tool("request_human_input", {"prompt": "请输入部署确认码", "context_id": "deploy-confirm"}),
        _tool("deferred_call", {"name": "mcp__fsx__echo", "args": {"text": "defer-ok"}}),
        _tool("deferred_call", {"name": "echo", "args": {"text": "illegal-builtin"}}),
        _text("持久化提问与延迟工具调用验证完毕。"),
    ]


TOOLS_HUMAN_INPUT_DEFER = lib.Scenario(
    "tools_human_input_and_defer",
    "内置工具:request_human_input 持久化闭环 + tool-defer 按需展开 MCP 与非法转发拒绝",
    _run_human_defer,
    effort="low",
    gateway_script=_gw_human_defer,
)
