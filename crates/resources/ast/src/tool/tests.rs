//! 模块测试。从原文件内联 `#[cfg(test)] mod tests` 迁移而来。

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn tmp_workspace() -> std::path::PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("zhuye_ast_tool_test_{}_{}", std::process::id(), n));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).ok();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_ctx(workspace: &std::path::Path) -> zhuye_tools::ToolContext {
    zhuye_tools::ToolContext::for_workspace(workspace)
}

#[test]
fn tool_name_and_description_static() {
    let tool = AstTool::new();
    assert_eq!(tool.name(), "ast");
    // description 是简短的 1-2 句;action 名应出现;prefix-mode 文档已移到
    // `pattern` param 描述里(避免 description 嵌入教程和 system prompt 抢指令遵循)。
    assert!(tool.description().contains("list_languages"));
    assert!(!tool.description().contains("kind:"));
    let schema = tool.parameters_schema();
    let pattern_desc = schema["properties"]["pattern"]["description"]
        .as_str()
        .expect("pattern param must have a description");
    assert!(
        pattern_desc.contains("kind:")
            && pattern_desc.contains("regex:")
            && pattern_desc.contains("text:"),
        "prefix-mode docs should live in pattern param description, got: {pattern_desc}"
    );
}

#[test]
fn p0_required_permission_is_auto() {
    let tool = AstTool::new();
    assert_eq!(tool.required_permission(), PermissionMode::Auto);
    assert!(!tool.is_concurrency_safe());
}

#[test]
fn parameters_schema_has_action_required() {
    let tool = AstTool::new();
    let schema = tool.parameters_schema();
    let required = schema["required"].as_array().expect("required array");
    let names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
    assert!(
        names.contains(&"action"),
        "schema should require 'action', got {names:?}"
    );
    let enums = schema["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum array");
    let values: Vec<&str> = enums.iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(
        values,
        vec![
            "list_languages",
            "search",
            "replace",
            "rename_symbol",
            "code_graph"
        ]
    );
}

#[tokio::test]
async fn list_languages_returns_default_grammars() {
    let tool = AstTool::new();
    let out = tool
        .execute(
            zhuye_tools::ToolContext::default(),
            json!({"action": "list_languages"}),
        )
        .await
        .expect("execute list_languages");
    assert!(!out.is_error);
    match &out.content[0] {
        zhuye_protocol::ContentBlock::Text { text } => {
            assert!(text.contains("rust"), "missing rust: {text}");
            assert!(text.contains("python"), "missing python: {text}");
            assert!(text.contains("javascript"), "missing javascript: {text}");
        }
        other => panic!("expected Text block, got {other:?}"),
    }
    #[cfg(not(feature = "lang-all"))]
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 6); // rust + ts + tsx + py + go + js
    #[cfg(feature = "lang-all")]
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 24);
}

#[tokio::test]
async fn unknown_action_errors() {
    let tool = AstTool::new();
    let err = tool
        .execute(
            zhuye_tools::ToolContext::default(),
            json!({"action": "frobnicate"}),
        )
        .await
        .expect_err("unknown action should error");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "got: {err:?}");
}

#[tokio::test]
async fn search_kind_finds_function_items() {
    let ws = tmp_workspace();
    let src = "fn alpha() {}\nfn beta() {}\nstruct S;\n";
    std::fs::write(ws.join("a.rs"), src).unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "a.rs",
                "pattern": "kind:function_item",
            }),
        )
        .await
        .expect("execute search kind:");
    assert!(!out.is_error, "got: {out:?}");
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 2);
    match &out.content[0] {
        zhuye_protocol::ContentBlock::Text { text } => {
            assert!(text.contains("alpha"), "missing alpha: {text}");
            assert!(text.contains("beta"), "missing beta: {text}");
            assert!(text.contains("\"file\": \"a.rs\""));
        }
        other => panic!("expected Text block, got {other:?}"),
    }
}

#[tokio::test]
async fn search_kind_unknown_returns_empty() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn main() {}").unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "a.rs",
                "pattern": "kind:nonexistent_kind_xyz",
            }),
        )
        .await
        .expect("execute search kind: unknown");
    assert!(!out.is_error);
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 0);
}

#[tokio::test]
async fn search_kind_rejects_missing_path() {
    let ws = tmp_workspace();
    let tool = AstTool::new();
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({"action": "search", "pattern": "kind:function_item"}),
        )
        .await
        .expect_err("missing path should error");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "got: {err:?}");
}

#[tokio::test]
async fn search_kind_rejects_bad_pattern() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn main() {}").unwrap();
    let tool = AstTool::new();
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({"action": "search", "path": "a.rs", "pattern": "function_item"}),
        )
        .await
        .expect_err("missing prefix should error");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "got: {err:?}");
}

#[tokio::test]
async fn search_kind_rejects_unsupported_extension() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.xyz"), "fn main() {}").unwrap();
    let tool = AstTool::new();
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "a.xyz",
                "pattern": "kind:function_item",
            }),
        )
        .await
        .expect_err("unsupported extension should error");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "got: {err:?}");
}

#[tokio::test]
async fn search_kind_python_function_definition() {
    let ws = tmp_workspace();
    std::fs::write(
        ws.join("a.py"),
        "def alpha():\n    pass\ndef beta():\n    pass\n",
    )
    .unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "a.py",
                "pattern": "kind:function_definition",
            }),
        )
        .await
        .expect("execute search kind: function_definition");
    assert!(!out.is_error);
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 2);
}

#[tokio::test]
async fn search_kind_tsx_finds_jsx_element() {
    let ws = tmp_workspace();
    std::fs::write(
        ws.join("a.tsx"),
        "const x = <div>hi</div>;\nfunction f() { return <span/>; }\n",
    )
    .unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "a.tsx",
                "pattern": "kind:jsx_element",
            }),
        )
        .await
        .expect("execute search kind: jsx_element");
    assert!(!out.is_error);
    assert!(out.metadata["count"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn search_regex_matches_fn_token() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn foo() {}\nfn bar() {}\nstruct S;\n").unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "a.rs",
                "pattern": "regex:^fn",
            }),
        )
        .await
        .expect("execute search regex:");
    assert!(!out.is_error);
    // 至少 2 个 `fn ` token 命中
    assert!(out.metadata["count"].as_u64().unwrap() >= 2);
}

#[tokio::test]
async fn search_text_walks_workspace() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "alpha\nTODO: do thing\nbeta").unwrap();
    std::fs::write(ws.join("b.txt"), "TODO: also here").unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": ".",
                "pattern": "text:TODO",
            }),
        )
        .await
        .expect("execute search text:");
    assert!(!out.is_error);
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 2);
}

#[tokio::test]
async fn search_text_default_root_is_workspace() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "TODO: visible").unwrap();
    let tool = AstTool::new();
    // path 缺省 → 走 workspace 根
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({"action": "search", "pattern": "text:TODO"}),
        )
        .await
        .expect("execute search text: default root");
    assert!(!out.is_error);
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 1);
}

#[tokio::test]
async fn search_text_respects_gitignore() {
    let ws = tmp_workspace();
    std::fs::create_dir_all(ws.join("target")).unwrap();
    std::fs::write(ws.join("target/ignored.rs"), "TODO: hidden").unwrap();
    std::fs::write(ws.join("a.rs"), "TODO: visible").unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({"action": "search", "path": ".", "pattern": "text:TODO"}),
        )
        .await
        .expect("execute search text: gitignore");
    assert!(!out.is_error);
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 1);
    match &out.content[0] {
        zhuye_protocol::ContentBlock::Text { text } => {
            assert!(text.contains("a.rs"), "should include a.rs");
            assert!(
                !text.contains("target/ignored"),
                "should exclude target/: {text}"
            );
        }
        other => panic!("expected Text block, got {other:?}"),
    }
}

#[tokio::test]
async fn search_text_rejects_invalid_regex() {
    // text 模式 needle 不是 regex,不应被 regex 编译;这里仅 sanity check:
    // 包含 "[" 这种 regex 特殊字符也能字面命中。
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "let x = arr[0];\n").unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": ".",
                "pattern": "text:arr[0]",
            }),
        )
        .await
        .expect("text: with brackets");
    assert!(!out.is_error);
    assert_eq!(out.metadata["count"].as_u64().unwrap(), 1);
}

#[tokio::test]
async fn search_regex_compile_error_returns_invalid_args() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn main() {}").unwrap();
    let tool = AstTool::new();
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "a.rs",
                "pattern": "regex:[",
            }),
        )
        .await
        .expect_err("invalid regex should error");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "got: {err:?}");
}

#[tokio::test]
async fn action_permission_routes_mutation_to_prompt() {
    let tool = AstTool::new();
    // read actions: Auto
    for action in ["list_languages", "search"] {
        let p = tool.action_permission(&json!({"action": action}));
        assert_eq!(
            p,
            PermissionMode::Auto,
            "{action} should be Auto, got {p:?}"
        );
    }
    // mutation actions: Prompt
    for action in ["replace", "rename_symbol"] {
        let p = tool.action_permission(&json!({"action": action}));
        assert_eq!(
            p,
            PermissionMode::Prompt,
            "{action} should be Prompt, got {p:?}"
        );
    }
    // missing action 走 default(Auto)
    assert_eq!(tool.action_permission(&json!({})), PermissionMode::Auto);
}

#[tokio::test]
async fn replace_action_writes_unified_diff() {
    let ws = tmp_workspace();
    let src = "fn foo() {}\nfn bar() {}\nstruct S;\n";
    std::fs::write(ws.join("a.rs"), src).unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "replace",
                "path": "a.rs",
                "pattern": "kind:function_item",
                "replacement": "fn REPLACED() {}",
            }),
        )
        .await
        .expect("execute replace");
    assert!(!out.is_error, "got: {out:?}");
    // 文件被改写
    let new_src = std::fs::read_to_string(ws.join("a.rs")).unwrap();
    assert!(!new_src.contains("fn foo"));
    assert!(!new_src.contains("fn bar"));
    assert!(new_src.contains("fn REPLACED"));
    assert!(new_src.contains("struct S"));
    // ContentBlock::Diff 包含 unified diff
    assert!(matches!(
        &out.content[0],
        zhuye_protocol::ContentBlock::Diff { .. }
    ));
    assert_eq!(out.metadata["target_kind"], "function_item");
}

#[tokio::test]
async fn replace_action_no_match_skips_write() {
    let ws = tmp_workspace();
    let src = "fn foo() {}\n";
    std::fs::write(ws.join("a.rs"), src).unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "replace",
                "path": "a.rs",
                "pattern": "kind:nonexistent_kind_xyz",
                "replacement": "X",
            }),
        )
        .await
        .expect("execute replace no match");
    assert!(!out.is_error);
    assert_eq!(out.metadata["replacements"].as_u64().unwrap(), 0);
    // 文件保持原样
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), src);
}

#[tokio::test]
async fn replace_action_rejects_missing_replacement() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn foo() {}").unwrap();
    let tool = AstTool::new();
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "replace",
                "path": "a.rs",
                "pattern": "kind:function_item",
            }),
        )
        .await
        .expect_err("missing replacement should error");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "got: {err:?}");
}

#[tokio::test]
async fn replace_action_rejects_non_kind_pattern() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn foo() {}").unwrap();
    let tool = AstTool::new();
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "replace",
                "path": "a.rs",
                "pattern": "regex:^fn",
                "replacement": "X",
            }),
        )
        .await
        .expect_err("non-kind pattern should error");
    match err {
        ToolError::InvalidArgs { message } => {
            assert!(message.contains("kind:"), "got: {message}");
        }
        other => panic!("expected InvalidArgs, got {other:?}"),
    }
}

#[tokio::test]
async fn rename_symbol_writes_word_boundary_diff() {
    let ws = tmp_workspace();
    let src = "let foo = 1;\nlet foobar = 2;\n";
    std::fs::write(ws.join("a.rs"), src).unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "rename_symbol",
                "path": "a.rs",
                "from": "foo",
                "to": "bar",
            }),
        )
        .await
        .expect("execute rename_symbol");
    assert!(!out.is_error, "got: {out:?}");
    let new_src = std::fs::read_to_string(ws.join("a.rs")).unwrap();
    // word-boundary:foobar 不动
    assert!(new_src.contains("let bar = 1"));
    assert!(new_src.contains("let foobar = 2"));
    assert_eq!(out.metadata["from"], "foo");
    assert_eq!(out.metadata["to"], "bar");
    assert_eq!(out.metadata["replacements"].as_u64().unwrap(), 1);
    // ContentBlock::Diff
    assert!(matches!(
        &out.content[0],
        zhuye_protocol::ContentBlock::Diff { .. }
    ));
}

#[tokio::test]
async fn rename_symbol_no_match_skips_write() {
    let ws = tmp_workspace();
    let src = "let x = 1;\n";
    std::fs::write(ws.join("a.rs"), src).unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "rename_symbol",
                "path": "a.rs",
                "from": "missing_symbol",
                "to": "renamed",
            }),
        )
        .await
        .expect("execute rename no match");
    assert!(!out.is_error);
    assert_eq!(out.metadata["replacements"].as_u64().unwrap(), 0);
    assert_eq!(std::fs::read_to_string(ws.join("a.rs")).unwrap(), src);
}

#[tokio::test]
async fn rename_symbol_rejects_empty_from() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "let x = 1;").unwrap();
    let tool = AstTool::new();
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "rename_symbol",
                "path": "a.rs",
                "from": "",
                "to": "renamed",
            }),
        )
        .await
        .expect_err("empty from should error");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "got: {err:?}");
}

#[tokio::test]
async fn mutation_actions_return_error_when_approval_denied() {
    use std::sync::Arc;
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn foo() {}").unwrap();
    let tool = AstTool::new();
    // 构造一个 ApprovalGate + 一个后台 task 监听 ApprovalRequest 立刻 Deny。
    let (tx, mut rx) = tokio::sync::mpsc::channel::<zhuye_protocol::Event>(4);
    let gate = Arc::new(zhuye_tools::ApprovalGate::new(tx, "sub-test"));
    // 共享 gate 给 task —— 用 `with_session_allow` 把同一个 waiters 暴露出来。
    // 但更简单:clone gate 后 spawn,主路径用同一个 gate。
    let gate_for_task = gate.clone();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let zhuye_protocol::EventMsg::ApprovalRequest(req) = ev.msg {
                let _ = gate_for_task.complete(
                    &req.request_id,
                    zhuye_protocol::ReviewDecision::Deny {
                        reason: "user said no".into(),
                    },
                );
                break;
            }
        }
    });

    let mut ctx = make_ctx(&ws);
    ctx.approval = Some(gate);
    let out = tool
        .execute(
            ctx,
            json!({
                "action": "replace",
                "path": "a.rs",
                "pattern": "kind:function_item",
                "replacement": "fn REPLACED() {}",
            }),
        )
        .await
        .expect("execute replace with denied approval");
    assert!(out.is_error, "should error on deny, got: {out:?}");
    match &out.content[0] {
        zhuye_protocol::ContentBlock::Text { text } => {
            assert!(text.contains("approval denied"), "got: {text}");
        }
        other => panic!("expected Text, got {other:?}"),
    }
    assert_eq!(out.metadata["approval"], "denied");
    // 文件未被改写
    let after = std::fs::read_to_string(ws.join("a.rs")).unwrap();
    assert!(after.contains("fn foo"));
    assert!(!after.contains("fn REPLACED"));
}

/// 回归测试(L138):replace 非法定义节点(如 call_expression)时 `replacements`
/// 不按 `"fn "` 猜测次数,必须按实际匹配替换次数上报。
#[tokio::test]
async fn replace_metadata_counts_actual_non_fn_matches() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn main() { ping(); ping(); ping(); }\n").unwrap();
    let tool = AstTool::new();
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "replace",
                "path": "a.rs",
                "pattern": "kind:call_expression",
                "replacement": "pong()",
            }),
        )
        .await
        .expect("execute replace");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.metadata["replacements"].as_u64(), Some(3));
    let after = std::fs::read_to_string(ws.join("a.rs")).unwrap();
    assert_eq!(after.matches("pong()").count(), 3);
}

#[tokio::test]
async fn replace_and_rename_validate_args_and_sandbox_before_approval() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("a.rs"), "fn foo() {}\n").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<zhuye_protocol::Event>(4);
    let gate = Arc::new(zhuye_tools::ApprovalGate::new(tx, "sub-ast-precheck"));
    let mut ctx = make_ctx(&ws);
    ctx.approval = Some(gate);
    let tool = AstTool::new();

    // replace 沙箱越界路径应先被拒绝，不弹出审批框。
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tool.execute(
            ctx.clone(),
            json!({
                "action": "replace",
                "path": "/etc/zhuye-forbidden/escape.rs",
                "pattern": "kind:function_item",
                "replacement": "fn bar() {}",
            }),
        ),
    )
    .await
    .expect("case1 must not wait on approval")
    .expect_err("越界路径应报错");
    assert!(matches!(err, ToolError::PathEscape { .. }), "got {err:?}");
    assert!(rx.try_recv().is_err(), "沙箱越界不得触发审批弹窗");

    // replace 不支持的扩展名应在审批前拒绝。
    std::fs::write(ws.join("note.txt"), "hello\n").unwrap();
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tool.execute(
            ctx.clone(),
            json!({
                "action": "replace",
                "path": "note.txt",
                "pattern": "kind:identifier",
                "replacement": "x",
            }),
        ),
    )
    .await
    .expect("case2 must not wait on approval")
    .expect_err("不支持扩展名应报错");
    assert!(matches!(err, ToolError::InvalidArgs { .. }));
    assert!(rx.try_recv().is_err(), "扩展名非法不得触发审批弹窗");

    // rename_symbol 空 from 应在审批前拒绝。
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tool.execute(
            ctx,
            json!({
                "action": "rename_symbol",
                "path": "a.rs",
                "from": "   ",
                "to": "bar",
            }),
        ),
    )
    .await
    .expect("case3 must not wait on approval")
    .expect_err("空 from 应报错");
    assert!(matches!(err, ToolError::InvalidArgs { .. }));
    assert!(rx.try_recv().is_err(), "空 from 不得触发审批弹窗");
}

#[tokio::test]
async fn search_query_and_multifile_directory_work() {
    let ws = tmp_workspace();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
    std::fs::write(ws.join("src/b.rs"), "fn beta() { alpha(); }\n").unwrap();
    std::fs::write(ws.join("src/readme.txt"), "fn not_rust() {}\n").unwrap();
    let tool = AstTool::new();

    // 1. query:<sexpr> 跨目录匹配 Rust 函数名
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "pattern": "query:(function_item name: (identifier) @fn)",
            }),
        )
        .await
        .expect("query search");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.metadata["count"].as_u64(), Some(2), "{out:?}");
    assert_eq!(out.metadata["mode"], "query");

    // 2. kind:<node> 传入目录时跨多文件检索
    let out_dir = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "search",
                "path": "src",
                "pattern": "kind:function_item",
            }),
        )
        .await
        .expect("dir kind search");
    assert_eq!(out_dir.metadata["count"].as_u64(), Some(2));
}

#[tokio::test]
async fn rename_symbol_skips_comments_and_strings_and_aborts_on_syntax_error() {
    let ws = tmp_workspace();
    std::fs::write(
        ws.join("a.rs"),
        "// foo in comment\nfn foo() -> &'static str {\n    \"foo in string\"\n}\nfn caller() { foo(); }\n",
    )
    .unwrap();
    let tool = AstTool::new();

    // 1. 重命名非法标识符会因语法预校验失败而在写盘前中止
    let err = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "rename_symbol",
                "path": "a.rs",
                "from": "foo",
                "to": "123invalid",
            }),
        )
        .await
        .expect_err("invalid identifier rename must abort before write");
    assert!(matches!(err, ToolError::InvalidArgs { .. }), "{err:?}");
    let untouched = std::fs::read_to_string(ws.join("a.rs")).unwrap();
    assert!(untouched.contains("fn foo()"));

    // 2. 合法 AST 重命名：跳过注释与字符串字面量，仅改代码标识符
    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "rename_symbol",
                "path": "a.rs",
                "from": "foo",
                "to": "bar",
            }),
        )
        .await
        .expect("ast rename");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.metadata["replacements"].as_u64(), Some(2));
    let updated = std::fs::read_to_string(ws.join("a.rs")).unwrap();
    assert!(
        updated.contains("// foo in comment"),
        "注释不应被改: {updated}"
    );
    assert!(
        updated.contains("\"foo in string\""),
        "字符串不应被改: {updated}"
    );
    assert!(updated.contains("fn bar()"));
    assert!(updated.contains("bar();"));
}

#[tokio::test]
async fn code_graph_returns_definitions_callers_and_impact() {
    let ws = tmp_workspace();
    std::fs::write(ws.join("def.rs"), "pub fn target_fn() -> i32 { 1 }\n").unwrap();
    std::fs::write(ws.join("caller.rs"), "fn main() { let _ = target_fn(); }\n").unwrap();
    let tool = AstTool::new();

    let out = tool
        .execute(
            make_ctx(&ws),
            json!({
                "action": "code_graph",
                "graph_op": "impact",
                "symbol": "target_fn",
            }),
        )
        .await
        .expect("code_graph impact");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.metadata["action"], "code_graph");
    assert_eq!(out.metadata["files_indexed"].as_u64(), Some(2));
    let body = match &out.content[0] {
        zhuye_protocol::ContentBlock::Text { text } => text,
        other => panic!("unexpected content: {other:?}"),
    };
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(parsed["impact"]["definitions"].as_array().unwrap().len(), 1);
    assert_eq!(
        parsed["impact"]["affected_files"].as_array().unwrap().len(),
        1
    );
}
