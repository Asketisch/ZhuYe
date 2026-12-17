#!/usr/bin/env bash
# tests/rust/cli_core.sh —— 核心 CLI 子命令端到端(隔离 HOME + mock provider)。
#
# 覆盖:exec(单轮/工具调用/plan-mode/resume 三选一/参数互斥)、
#       serve(握手/远程工具/interrupt/优雅退出)、session 全生命周期、
#       traces、login、config、doctor、version、capabilities、update、--cwd 全局旗标、
#       --help 子命令清单。
#
# 用法:由 tests/rust/run.sh source;也可独立执行。

source "$(dirname "${BASH_SOURCE[0]}")/../lib.sh"

require_binary

# ════════════════════════════════════════════════════════════════════════
# 组 1:顶层信息类
# ════════════════════════════════════════════════════════════════════════
cli_core_info() {
    make_isolated_env
    trap cleanup_isolated_env RETURN

    tcase "version 打印版本号" "$ZHUYE_BIN" version
    tcase "--version 打印版本号" "$ZHUYE_BIN" --version
    tcase "update 打印升级说明" "$ZHUYE_BIN" update
    tcase "doctor 干净配置下退出 0" "$ZHUYE_BIN" doctor

    # capabilities --json 输出三组线格式变体清单(字段级对齐见 functional/cli)。
    "$ZHUYE_BIN" capabilities --json > capabilities.json 2>&1
    tcase "capabilities --json 含 Op 清单" grep -q '"op_count"' capabilities.json
    tcase "capabilities --json 含 EventMsg 清单" grep -q '"event_count"' capabilities.json
    tcase "capabilities --json 含 RolloutRecord 清单" grep -q '"rollout_record_count"' capabilities.json
    # plugin install-release 的参数面(直装闭环的字段级断言见 functional/runtime)。
    "$ZHUYE_BIN" plugin --help > plugin_help.txt 2>&1
    tcase "plugin --help 含 install-release" grep -q 'install-release' plugin_help.txt
    # 修复原因/依据:ef496a76 起 --repo 改为可选项(默认 Asketisch/ZhuYe-Plugins),
    # 裸跑 install-release 不再是 clap 参数错误(exit 2),而会真连 api.github.com ——
    # CI 不触网。改用不可达 api-base 离线验证「参数面通过、失败发生在网络阶段」:
    # 退出码必须是 1(anyhow 错误)而非 2(参数解析);NO_PROXY 防环境代理劫持 localhost。
    tcase "plugin install-release --help 含 --repo" "$ZHUYE_BIN" plugin install-release --help
    tcase "plugin install-release 缺 --repo 走默认仓库(离线桩失败退出 1)" \
        test "$(env NO_PROXY='*' no_proxy='*' "$ZHUYE_BIN" plugin install-release demo --api-base http://127.0.0.1:9 >/dev/null 2>&1; echo $?)" = 1

    # --help 应列出全部核心与扩展子命令(防意外删改命令)
    "$ZHUYE_BIN" --help > help.txt 2>&1
    local sub
    for sub in exec serve mcp-serve discussion login mcp config session traces secrets doctor \
        models eval plugin lsp hooks preference task pipeline security workspace update init skill version capabilities; do
        tcase "--help 含子命令 $sub" grep -qE "^  $sub" help.txt
    done

    # --cwd 全局旗标:对任意子命令生效
    tcase "--cwd 全局旗标生效" "$ZHUYE_BIN" --cwd "$ISO_CWD" session ls
}

# ════════════════════════════════════════════════════════════════════════
# 组 2:exec —— headless 单轮
# ════════════════════════════════════════════════════════════════════════
cli_core_exec() {
    make_isolated_env
    trap cleanup_isolated_env RETURN

    # 2a. 默认 mock 回复 + 完整事件流
    ZHUYE_MODEL=mock "$ZHUYE_BIN" exec "你好" > exec1.jsonl 2>exec1.err
    tcase "exec mock 单轮退出 0" test $? -eq 0
    tcase "exec 发出 session_configured(provider=mock)" \
        jq -e 'select(.msg.type=="session_configured" and .msg.provider=="mock")' exec1.jsonl
    tcase "exec 发出 turn_started" \
        jq -e 'select(.msg.type=="turn_started")' exec1.jsonl
    tcase "exec 发出 agent_message_delta" \
        jq -e 'select(.msg.type=="agent_message_delta")' exec1.jsonl
    tcase "exec 发出 token_count" \
        jq -e 'select(.msg.type=="token_count")' exec1.jsonl
    tcase "exec 以 turn_complete(success)收尾" \
        jq -e 'select(.msg.type=="turn_complete" and .msg.status=="success")' exec1.jsonl

    # 2b. mock 脚本驱动的确定性文本
    make_mock_script script1.jsonl \
        '{"type":"text","text":"e2e-first-reply"}'
    ZHUYE_MODEL=mock ZHUYE_MOCK_SCRIPT="$ISO_CWD/script1.jsonl" \
        "$ZHUYE_BIN" exec "第一轮" > exec2.jsonl 2>/dev/null
    # mock 客户端会把文本拆成多个 delta(约 8 字符/块),拼接后整体比对
    tcase "exec mock 脚本文本逐字回流" \
        sh -c "jq -r 'select(.msg.type==\"agent_message_delta\").msg.delta' exec2.jsonl | tr -d '\n' | grep -qF 'e2e-first-reply'"

    # 2c. mock 脚本发起工具调用(echo 内置工具)
    make_mock_script script2.jsonl \
        '{"type":"tool_call","name":"echo","args":{"text":"工具入参回显"}}' \
        '{"type":"text","text":"tool done"}'
    ZHUYE_MODEL=mock ZHUYE_MOCK_SCRIPT="$ISO_CWD/script2.jsonl" \
        "$ZHUYE_BIN" exec "调工具" > exec3.jsonl 2>/dev/null
    tcase "exec 工具调用:tool_call_begin" \
        jq -e 'select(.msg.type=="tool_call_begin" and .msg.tool_name=="echo")' exec3.jsonl
    tcase "exec 工具调用:tool_call_end 成功且输出回显" \
        jq -e 'select(.msg.type=="tool_call_end" and .msg.is_error==false and (.msg.output.content[0].text=="工具入参回显"))' exec3.jsonl
    tcase "exec 工具调用后 turn_complete" \
        jq -e 'select(.msg.type=="turn_complete")' exec3.jsonl

    # 2d. plan-mode 旗标(mock 下文本回复,不触发写工具)
    #     约定:请求了 Plan mode 但 turn 结束仍**未见 PlanReady** → 计划生成
    #     失败,按 docs/architecture/plan-mode.md 以 122 退出(供调用方判断重试)。
    #     见 crates/runtime/exec/src/lib.rs:PLAN_MODE_EXIT_CODE。
    env ZHUYE_MODEL=mock "$ZHUYE_BIN" exec --plan-mode "计划一下" >/dev/null 2>&1
    tcase "exec --plan-mode 未产出计划退出 122" test $? -eq 122

    # 2e. resume 三选一互斥(clap 层拒绝)
    "$ZHUYE_BIN" exec --resume some-uuid -c "x" >/dev/null 2>&1
    tcase "exec --resume 与 -c 互斥被拒绝" test $? -ne 0
    "$ZHUYE_BIN" exec -c -r 1 "x" >/dev/null 2>&1
    tcase "exec -c 与 -r 互斥被拒绝" test $? -ne 0

    # 2f. 缺 prompt 报错(usage 错误)
    "$ZHUYE_BIN" exec >/dev/null 2>&1
    tcase "exec 缺 prompt 报错" test $? -ne 0

    # 2g. --auto-root / --ephemeral-tasks 旗标路径不 panic
    tcase "exec --auto-root --ephemeral-tasks 退出 0" \
        env ZHUYE_MODEL=mock "$ZHUYE_BIN" exec --auto-root --ephemeral-tasks "hi"

    # 2h. --prompt-profile 在任务启动前应用会话覆盖；未知方案立即报错。
    env ZHUYE_MODEL=mock "$ZHUYE_BIN" exec --prompt-profile default "hi" >/dev/null 2>&1
    tcase "exec --prompt-profile default 退出 0" test $? -eq 0
    env ZHUYE_MODEL=mock "$ZHUYE_BIN" exec --prompt-profile missing-profile "hi" \
        > exec_missing_prompt.txt 2>&1
    tcase "exec --prompt-profile 未知方案被拒绝" test $? -ne 0
    tcase "exec --prompt-profile 未知方案给出字段级错误" \
        grep -q "提示词方案不存在" exec_missing_prompt.txt
}

# ════════════════════════════════════════════════════════════════════════
# 组 3:exec resume + session 全生命周期
# ════════════════════════════════════════════════════════════════════════
cli_core_session() {
    make_isolated_env
    trap cleanup_isolated_env RETURN

    # 3a. 先跑一轮产生 session。show/rename/export/fork/rm 按**文件名**
    # (thread id)寻址;`session ls` 展示的是记录内部 session_id(另一个
    # UUID)—— 两个 id 都取:SID 用于操作,LSID 用于 ls 断言。
    ZHUYE_MODEL=mock "$ZHUYE_BIN" exec "生成会话" >/dev/null 2>&1
    SFILE=$(find "$HOME/.zhuye/sessions" -name "*.jsonl" -type f | head -1)
    SID=$(basename "$SFILE" .jsonl)
    LSID=$(head -1 "$SFILE" | jq -r '.session_id // empty')
    [ -n "$SID" ] && echo "  [info] session=$SID (ls 展示 $LSID)"

    tcase "session ls 列出该会话" sh -c "\"$ZHUYE_BIN\" session ls | grep -q '$LSID'"

    "$ZHUYE_BIN" session show "$SID" > show.txt 2>&1
    tcase "session show 打印元数据" assert_contains x "Session:" show.txt
    tcase "session show 打印模型" assert_contains x "mock/mock-1" show.txt

    "$ZHUYE_BIN" session rename "$SID" "e2e-改名" > ren.txt 2>&1
    tcase "session rename 报告改名成功" grep -q "Renamed session" ren.txt

    "$ZHUYE_BIN" session export "$SID" > export.md 2>&1
    tcase "session export 输出 markdown 头" assert_contains x "# ZhuYe session" export.md
    tcase "session export --out 写文件" \
        sh -c "\"$ZHUYE_BIN\" session export '$SID' --out exp2.md && test -s exp2.md"

    # 3b. fork + 续跑子会话
    FORK_OUT=$("$ZHUYE_BIN" session fork "$SID" 2>&1)
    CHILD=$(echo "$FORK_OUT" | grep -oE '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}' | tail -1)
    tcase "session fork 产生子会话 id" test -n "$CHILD"
    tcase "session fork 子文件落盘" \
        test -n "$(find "$HOME/.zhuye/sessions" -name "$CHILD.jsonl")"
    ZHUYE_MODEL=mock "$ZHUYE_BIN" exec --resume "$CHILD" > resume1.jsonl 2>/dev/null
    tcase "exec --resume 子会话 turn_complete" \
        jq -e 'select(.msg.type=="turn_complete")' resume1.jsonl

    # 3c. -c 续最近 / -r 按序号
    ZHUYE_MODEL=mock "$ZHUYE_BIN" exec -c "继续" > resume2.jsonl 2>/dev/null
    tcase "exec -c 续最近会话 turn_complete" \
        jq -e 'select(.msg.type=="turn_complete")' resume2.jsonl
    ZHUYE_MODEL=mock "$ZHUYE_BIN" exec -r 1 "按序号续" > resume3.jsonl 2>/dev/null
    tcase "exec -r 1 按序号续跑 turn_complete" \
        jq -e 'select(.msg.type=="turn_complete")' resume3.jsonl

    # 3d. rm 删除(--yes 跳确认)
    "$ZHUYE_BIN" session rm "$CHILD" --yes >/dev/null 2>&1
    tcase "session rm --yes 删除子会话文件" \
        test -z "$(find "$HOME/.zhuye/sessions" -name "$CHILD.jsonl")"
}

# ════════════════════════════════════════════════════════════════════════
# 组 4:traces
# ════════════════════════════════════════════════════════════════════════
cli_core_traces() {
    make_isolated_env
    trap cleanup_isolated_env RETURN

    ZHUYE_MODEL=mock "$ZHUYE_BIN" exec "生成 trace" >/dev/null 2>&1
    TFILE=$(ls "$HOME/.zhuye/traces/model-io"/*.jsonl 2>/dev/null | head -1)
    tcase "exec 落盘 model-io trace 文件" test -n "$TFILE"
    TID=$(basename "$TFILE" | sed 's/^model-io-sess_//;s/\.jsonl$//')

    "$ZHUYE_BIN" traces ls > tls.txt 2>&1
    tcase "traces ls 列出 trace 会话" grep -q "$TID" tls.txt
    "$ZHUYE_BIN" traces show "$TID" > tshow.txt 2>&1
    tcase "traces show 打印调用详情" grep -q "main_turn" tshow.txt
    tcase "traces show 含请求/响应体" grep -q "request:" tshow.txt
}

# ════════════════════════════════════════════════════════════════════════
# 组 5:login + config
# ════════════════════════════════════════════════════════════════════════
cli_core_login_config() {
    make_isolated_env
    trap cleanup_isolated_env RETURN

    # 5a. login 写盘
    "$ZHUYE_BIN" login --provider openai --api-key sk-e2e-openai-1234567890 --force >/dev/null 2>&1
    tcase "login 写出 config.toml" test -f "$HOME/.zhuye/config.toml"
    tcase "login api_key 落盘" grep -q "sk-e2e-openai-1234567890" "$HOME/.zhuye/config.toml"

    # 5b. config show 脱敏
    "$ZHUYE_BIN" config show > cshow.txt 2>&1
    tcase "config show 不泄露完整 key" sh -c "! grep -q 'sk-e2e-openai-1234567890' cshow.txt"
    tcase "config show 脱敏展示尾部" grep -q "sk-…890" cshow.txt

    # 5c. config set / ls / unset
    "$ZHUYE_BIN" config set anthropic.model claude-3-haiku >/dev/null 2>&1
    tcase "config set 写入值" grep -q 'claude-3-haiku' "$HOME/.zhuye/config.toml"
    "$ZHUYE_BIN" config ls > cls.txt 2>&1
    tcase "config ls 显示已设值" grep -q "claude-3-haiku" cls.txt
    "$ZHUYE_BIN" config unset anthropic.model >/dev/null 2>&1
    tcase "config unset 清除值" sh -c "! grep -q claude-3-haiku '$HOME/.zhuye/config.toml'"

    # 5d. config edit 用 EDITOR 非交互写入
    printf '#!/bin/sh\necho "[edited]" >> "$1"\n' > fake_editor.sh
    chmod +x fake_editor.sh
    tcase "config edit 调用 $EDITOR" \
        env EDITOR="$ISO_CWD/fake_editor.sh" "$ZHUYE_BIN" config edit
    tcase "config edit 写入生效" grep -q "edited" "$HOME/.zhuye/config.toml"
}

# ════════════════════════════════════════════════════════════════════════
# 组 6:serve(stdio JSONL 协议:握手/远程工具/interrupt/优雅退出)
# ════════════════════════════════════════════════════════════════════════
cli_core_serve() {
    make_isolated_env
    trap cleanup_isolated_env RETURN

    make_mock_script serve_script.jsonl \
        '{"type":"text","text":"serve-reply"}'
    FIFO=serve_in.fifo
    OUT=serve_out.jsonl
    mkfifo "$FIFO"

    ZHUYE_MODEL=mock ZHUYE_MOCK_SCRIPT="$ISO_CWD/serve_script.jsonl" \
        "$ZHUYE_BIN" serve <"$FIFO" >"$OUT" 2>serve.err &
    local spid=$!
    exec 3>"$FIFO"

    # 6a. 握手 + 单轮
    echo '{"id":"t1","op":{"type":"user_input","items":[{"type":"text","text":"hi"}]}}' >&3
    # 等首轮终态后测试空闲 interrupt,避免 shutdown 与在飞回合收尾竞争。
    local deadline=$((SECONDS + 15))
    while [ "$SECONDS" -lt "$deadline" ]; do
        grep -q '"turn_complete"' "$OUT" 2>/dev/null && break
        sleep 0.2
    done
    # 6b. 空闲时 interrupt 应给出回执
    echo '{"id":"i1","op":{"type":"interrupt"}}' >&3
    deadline=$((SECONDS + 15))
    while [ "$SECONDS" -lt "$deadline" ]; do
        grep -q '"turn_aborted"' "$OUT" 2>/dev/null && break
        sleep 0.2
    done
    # 6c. 优雅退出
    echo '{"id":"bye","op":{"type":"shutdown"}}' >&3
    exec 3>&-
    wait "$spid"
    tcase "serve 处理 interrupt+shutdown 后退出 0" test $? -eq 0
    tcase "serve 握手 session_configured" \
        jq -e 'select(.msg.type=="session_configured")' "$OUT"
    tcase "serve 首轮正常完成" \
        jq -e 'select(.id=="t1" and .msg.type=="turn_complete" and .msg.status=="success")' "$OUT"
    tcase "serve interrupt 触发 turn_aborted" \
        jq -e 'select(.id=="i1" and .msg.type=="turn_aborted")' "$OUT"
    tcase "serve shutdown_complete 收尾" \
        jq -e 'select(.msg.type=="shutdown_complete")' "$OUT"

    # 6d. 远程工具全链路:注册 → LLM 调用 → 客户端执行 → 回执 → 完成
    make_mock_script tool_script.jsonl \
        '{"type":"tool_call","name":"e2e_echo","args":{"q":"ping"}}' \
        '{"type":"text","text":"tool-done"}'
    FIFO2=serve_in2.fifo
    OUT2=serve_out2.jsonl
    mkfifo "$FIFO2"
    ZHUYE_MODEL=mock ZHUYE_MOCK_SCRIPT="$ISO_CWD/tool_script.jsonl" \
        "$ZHUYE_BIN" serve <"$FIFO2" >"$OUT2" 2>serve2.err &
    spid=$!
    exec 4>"$FIFO2"
    echo '{"id":"reg","op":{"type":"register_tools","tools":[{"name":"e2e_echo","description":"e2e echo","parameters":{"type":"object"}}]}}' >&4
    echo '{"id":"t1","op":{"type":"user_input","items":[{"type":"text","text":"调工具"}]}}' >&4

    # 轮询等远程工具请求(最长 15s),读到 call_id 后回执
    local call_id=""
    deadline=$((SECONDS + 15))
    while [ $SECONDS -lt $deadline ]; do
        if grep -q '"tool_execution_request"' "$OUT2" 2>/dev/null; then
            call_id=$(jq -r 'select(.msg.type=="tool_execution_request") | .msg.call_id' "$OUT2" | head -1)
            break
        fi
        sleep 0.2
    done
    tcase "serve 下发远程工具请求 tool_execution_request" test -n "$call_id"
    if [ -n "$call_id" ]; then
        printf '{"id":"resp","op":{"type":"tool_execution_response","call_id":"%s","output":{"content":[{"type":"text","text":"echo-back"}],"is_error":false,"metadata":{},"elapsed_ms":1}}}\n' \
            "$call_id" >&4
    fi
    # 等 turn 完成
    deadline=$((SECONDS + 15))
    while [ $SECONDS -lt $deadline ]; do
        grep -q '"turn_complete"' "$OUT2" 2>/dev/null && break
        sleep 0.2
    done
    echo '{"id":"bye","op":{"type":"shutdown"}}' >&4
    exec 4>&-
    wait "$spid" 2>/dev/null
    tcase "serve 远程工具:tool_call_end 成功" \
        jq -e 'select(.msg.type=="tool_call_end" and .msg.is_error==false)' "$OUT2"
    tcase "serve 远程工具:输出含客户端回执文本" \
        jq -e 'select(.msg.type=="tool_call_end" and (.msg.output|tostring|contains("echo-back")))' "$OUT2"
    tcase "serve 远程工具:turn_complete 收尾" \
        jq -e 'select(.msg.type=="turn_complete")' "$OUT2"

    # 6e. serve 旗标路径不 panic
    tcase "serve --ephemeral-tasks --ephemeral-teams 空 stdin 退出 0" \
        sh -c "ZHUYE_MODEL=mock \"$ZHUYE_BIN\" serve --ephemeral-tasks --ephemeral-teams </dev/null"
}

# ── 执行入口 ──────────────────────────────────────────────────────────────
cli_core_info
cli_core_exec
cli_core_session
cli_core_traces
cli_core_login_config
cli_core_serve

tfinish "cli_core.sh" || exit 1
exit 0
