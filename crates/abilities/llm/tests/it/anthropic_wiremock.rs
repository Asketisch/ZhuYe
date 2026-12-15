//! Anthropic provider 的 wiremock 集成测试。

use futures::StreamExt;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zhuye_llm::providers::{AnthropicClient, AnthropicConfig};
use zhuye_llm::{
    ChatEvent, ChatMessage, ChatRequest, ContentBlock, LlmError, ModelClient, SystemBlocks,
    ToolResult, UserContent,
};

fn basic_request() -> ChatRequest {
    ChatRequest {
        model: "claude-3-5-sonnet-latest".into(),
        messages: vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("hi")],
        })],
        tools: vec![],
        system: SystemBlocks::default(),
        temperature: None,
        max_tokens: Some(256),
        top_p: None,
        thinking: None,
        cache_control: vec![],
        metadata: Default::default(),
        stop: vec![],
        response_format: None,
    }
}

fn make_sse(events: &[&str]) -> String {
    let mut out = String::new();
    for ev in events {
        out.push_str(ev);
        out.push_str("\n\n");
    }
    out
}

#[tokio::test]
async fn anthropic_happy_path_parses_sse() {
    let server = MockServer::start().await;
    let sse = make_sse(&[
        "event: message_start\ndata: {\"message\":{\"id\":\"msg_1\",\"model\":\"claude-3-5-sonnet-latest\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1,\"cache_read_input_tokens\":2}}}",
        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}",
        "event: content_block_stop\ndata: {\"index\":0}",
        "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}",
        "event: message_stop\ndata: {}",
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        // 自定义 base_url 使用 Authorization: Bearer
        .and(header("Authorization", "Bearer test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "test-key".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(basic_request(), CancellationToken::new())
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(e) = stream.next().await {
        events.push(e.unwrap());
    }
    assert!(matches!(&events[0], ChatEvent::MessageStart { id, .. } if id == "msg_1"));
    // 期望事件顺序:MessageStart、(text_block_start → 无事件)、ContentDelta("Hello")、
    // (content_block_stop → 无事件)、Usage、MessageStop
    let saw_delta = events
        .iter()
        .any(|e| matches!(e, ChatEvent::ContentDelta(s) if s == "Hello"));
    assert!(saw_delta, "expected ContentDelta(Hello) in {events:?}");
    let saw_usage = events.iter().any(|e| {
        matches!(e, ChatEvent::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_write_tokens,
        } if *input_tokens == 7 && *output_tokens == 2 && *cached_tokens == 2 && *cache_write_tokens == 0)
    });
    assert!(
        saw_usage,
        "expected Usage(7,2,2,0) — 线缆 input_tokens(5) 不含 cache_read 段,\
         发射前折入为 5+2=7;got {events:?}"
    );
    assert!(matches!(events.last(), Some(ChatEvent::MessageStop)));
}

#[tokio::test]
async fn anthropic_401_maps_to_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let err = match client
        .stream(basic_request(), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("expected error, got Ok"),
        Err(e) => e,
    };
    assert!(matches!(err, LlmError::Auth));
}

#[tokio::test]
async fn anthropic_custom_base_url_uses_bearer_auth() {
    // 自定义 base_url（非 api.anthropic.com）应使用 Authorization: Bearer
    let server = MockServer::start().await;
    let sse = make_sse(&["event: message_stop\ndata: {}"]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("Authorization", "Bearer custom-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "custom-key".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(basic_request(), CancellationToken::new())
        .await
        .unwrap();
    while let Some(e) = stream.next().await {
        e.unwrap();
    }
}

#[tokio::test]
async fn anthropic_529_maps_to_overloaded() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(529).set_body_string("overloaded"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let err = match client
        .stream(basic_request(), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("expected error"),
        Err(e) => e,
    };
    assert!(matches!(err, LlmError::Overloaded { .. }));
}

#[tokio::test]
async fn anthropic_request_body_has_cache_control() {
    use zhuye_llm::request::{SystemBlock, SystemBlocks};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let mut req = basic_request();
    req.system = SystemBlocks(vec![SystemBlock {
        text: "be helpful".into(),
        cache_control: None,
        ephemeral: false,
    }]);

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client.stream(req, CancellationToken::new()).await.unwrap();
    // 排空 stream 以确保请求已发出。
    while stream.next().await.is_some() {}
    let received = server.received_requests().await.unwrap();
    assert!(!received.is_empty());
    let body = String::from_utf8_lossy(&received[0].body);
    assert!(
        body.contains("\"cache_control\""),
        "body missing cache_control: {body}"
    );
    assert!(
        body.contains("\"ttl\":\"5m\""),
        "body missing ttl:5m: {body}"
    );
    let auth = received[0]
        .headers
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert_eq!(auth, "Bearer k");
}

/// v1.x:系统块带 `CacheTtl::OneHour` 时,出站 body 的 `cache_control.ttl`
/// 应为 `"1h"`(对齐 Anthropic 长生命周期 system prompt 缓存)。这条 wire
/// 映射由 `cache_control_json` 实现;上层 `inject_cache_control` 默认 1h
/// 已在 prompt 单测覆盖。
#[tokio::test]
async fn anthropic_system_block_ttl_1h_on_wire() {
    use zhuye_llm::request::{CacheControl, CacheControlKind, CacheTtl, SystemBlock};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let mut req = basic_request();
    req.system = SystemBlocks(vec![SystemBlock {
        text: "be helpful".into(),
        cache_control: Some(CacheControl {
            kind: CacheControlKind::Ephemeral,
            ttl: Some(CacheTtl::OneHour),
        }),
        ephemeral: false,
    }]);

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client.stream(req, CancellationToken::new()).await.unwrap();
    while stream.next().await.is_some() {}
    let received = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&received[0].body);
    assert!(
        body.contains("\"ttl\":\"1h\""),
        "system 块 ttl 应为 1h;got: {body}"
    );
}

#[tokio::test]
async fn anthropic_parses_cache_creation_input_tokens() {
    // M8:从 message_start 事件捕获 `cache_creation_input_tokens`,
    // 并将其作为 `Usage.cache_write_tokens` 上报。
    let server = MockServer::start().await;
    let sse = make_sse(&[
        "event: message_start\ndata: {\"message\":{\"id\":\"msg_2\",\"model\":\"claude-3-5-sonnet-latest\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"cache_read_input_tokens\":3,\"cache_creation_input_tokens\":7}}}",
        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}",
        "event: content_block_stop\ndata: {\"index\":0}",
        "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}",
        "event: message_stop\ndata: {}",
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(basic_request(), CancellationToken::new())
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(e) = stream.next().await {
        events.push(e.unwrap());
    }
    let saw_usage = events.iter().any(|e| {
        matches!(e, ChatEvent::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_write_tokens,
        } if *input_tokens == 22
            && *output_tokens == 2
            && *cached_tokens == 3
            && *cache_write_tokens == 7)
    });
    assert!(
        saw_usage,
        "expected Usage(22,2,3,7) — 线缆 input_tokens(12) 不含两个缓存分段,\
         发射前折入为 12+3+7=22,cache_creation_input_tokens 应作为 cache_write_tokens; got {events:?}"
    );
}

/// v1.x:当 `message_delta.delta.stop_reason == "max_tokens"` 时,输出被
/// provider 的输出上限截断,解析器应发出 `MessageStopTruncated`(而非普通
/// `MessageStop`),让引擎据此 auto-continue 补完被截断的作答。
#[tokio::test]
async fn anthropic_max_tokens_stop_reason_emits_truncated() {
    let server = MockServer::start().await;
    let sse = make_sse(&[
        "event: message_start\ndata: {\"message\":{\"id\":\"msg_3\",\"model\":\"claude-3-5-sonnet-latest\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}",
        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial answer...\"}}",
        "event: content_block_stop\ndata: {\"index\":0}",
        "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":4096}}",
        "event: message_stop\ndata: {}",
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(basic_request(), CancellationToken::new())
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(e) = stream.next().await {
        events.push(e.unwrap());
    }
    // 末尾事件必须是 MessageStopTruncated{max_tokens},而非普通 MessageStop。
    assert!(
        matches!(events.last(), Some(ChatEvent::MessageStopTruncated { stop_reason }) if stop_reason == "max_tokens"),
        "expected MessageStopTruncated{{max_tokens}} at end, got {:?}",
        events.last()
    );
    assert!(
        !events.iter().any(|e| matches!(e, ChatEvent::MessageStop)),
        "must NOT emit a plain MessageStop when stop_reason == max_tokens"
    );
}

/// 反例:`stop_reason == "end_turn"` 仍应发普通 `MessageStop`(回归保护)。
#[tokio::test]
async fn anthropic_end_turn_emits_plain_message_stop() {
    let server = MockServer::start().await;
    let sse = make_sse(&[
        "event: message_start\ndata: {\"message\":{\"id\":\"msg_4\",\"model\":\"claude-3-5-sonnet-latest\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}",
        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done.\"}}",
        "event: content_block_stop\ndata: {\"index\":0}",
        "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}",
        "event: message_stop\ndata: {}",
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(basic_request(), CancellationToken::new())
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(e) = stream.next().await {
        events.push(e.unwrap());
    }
    assert!(
        matches!(events.last(), Some(ChatEvent::MessageStop)),
        "expected plain MessageStop for end_turn, got {:?}",
        events.last()
    );
}

#[tokio::test]
async fn anthropic_request_attaches_cache_control_to_last_tools() {
    // M8:当 `req.metadata["cache_break_tool"] = "true"` 时,出站 body
    // 中最后 N 个工具 def 都应携带 `cache_control: ephemeral`。
    use serde_json::json;
    use zhuye_llm::request::{SystemBlock, SystemBlocks, ToolSpec};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let mut req = basic_request();
    req.system = SystemBlocks(vec![SystemBlock {
        text: "be helpful".into(),
        cache_control: None,
        ephemeral: false,
    }]);
    // 5 个工具 —— 最后 3 个应附加 cache_control。
    for (name, _) in [
        ("read", 0),
        ("write", 1),
        ("edit", 2),
        ("grep", 3),
        ("glob", 4),
    ] {
        req.tools.push(ToolSpec::Function {
            name: name.into(),
            description: "".into(),
            parameters: json!({"type": "object"}),
        });
    }
    req.metadata
        .insert("cache_break_tool".to_string(), "true".to_string());

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client.stream(req, CancellationToken::new()).await.unwrap();
    while stream.next().await.is_some() {}
    let received = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&received[0].body);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let tools = v["tools"].as_array().expect("tools[] present");
    assert_eq!(tools.len(), 5);
    // 前 2 个工具:无 cache_control。
    for (i, t) in tools.iter().enumerate().take(2) {
        assert!(
            t.get("cache_control").is_none(),
            "tool[{i}] should NOT have cache_control, got {t}"
        );
    }
    // 后 3 个工具:cache_control.ephemeral。
    for (i, t) in tools.iter().enumerate().skip(2) {
        let cc = t.get("cache_control").expect("cache_control present");
        assert_eq!(cc["type"], "ephemeral", "tool[{i}] cache_control.type");
        assert_eq!(cc["ttl"], "5m", "tool[{i}] cache_control.ttl");
    }
}

#[tokio::test]
async fn anthropic_request_attaches_cache_control_to_prefix_anchor_message() {
    // M8:当 `req.cache_control` 携带指向消息索引 N 的 `CacheBreak` 项时,
    // 该消息最后一个 content block 上会附加 `cache_control: ephemeral`。
    use zhuye_llm::CacheTtl;
    use zhuye_llm::request::CacheBreak;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let mut req = basic_request();
    req.messages = vec![
        ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("first user turn")],
        }),
        ChatMessage::Assistant(zhuye_llm::AssistantContent {
            text: Some("first assistant".into()),
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        }),
        ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("second user turn — anchor")],
        }),
    ];
    // 把 cache_control breakpoint 锚在最后一条 user 消息上(idx 2)。
    req.cache_control.push(CacheBreak {
        after_message_index: 2,
        ttl: CacheTtl::FiveMinutes,
    });

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client.stream(req, CancellationToken::new()).await.unwrap();
    while stream.next().await.is_some() {}
    let received = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&received[0].body);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let messages = v["messages"].as_array().expect("messages[] present");
    assert_eq!(messages.len(), 3);
    // 前两条消息:任意 block 上都没有 cache_control。
    for (i, m) in messages.iter().enumerate().take(2) {
        let blocks = m["content"].as_array().expect("content[] present");
        for (j, b) in blocks.iter().enumerate() {
            assert!(
                b.get("cache_control").is_none(),
                "messages[{i}].content[{j}] should NOT have cache_control, got {b}"
            );
        }
    }
    // 第三条消息:最后一个 content block 上有 cache_control。
    let anchor_blocks = messages[2]["content"].as_array().unwrap();
    let last = anchor_blocks.last().unwrap();
    let cc = last
        .get("cache_control")
        .expect("anchor block has cache_control");
    assert_eq!(cc["type"], "ephemeral");
    assert_eq!(cc["ttl"], "5m");
}

/// GAIA-fix:工具结果(image_view)里的 `ContentBlock::Image` 必须以 Anthropic
/// 原生的 base64 image 块形式进入 `tool_result.content`,而非被拍平成
/// `[{"type":"image","data":[137,80,...]}]` 字节数组字符串(此前模型看到的不是
/// 图而是数字文本,所有图片题失败)。
#[tokio::test]
async fn anthropic_tool_result_image_emits_base64_block() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;

    // 构造一个 image_view 风格的工具结果:content 含一个 Image 块。
    let png_header: Vec<u8> = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    let mut req = basic_request();
    req.messages.push(ChatMessage::Tool(ToolResult {
        call_id: "call_img1".into(),
        content: vec![ContentBlock::Image {
            data: png_header.clone(),
            mime_type: "image/png".into(),
        }],
        is_error: false,
    }));

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client.stream(req, CancellationToken::new()).await.unwrap();
    while stream.next().await.is_some() {}

    let received = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&received[0].body);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let messages = v["messages"].as_array().expect("messages[] present");
    // 末条应是 role=user 的 tool_result。
    let tool_msg = messages.last().unwrap();
    assert_eq!(tool_msg["role"], "user");
    let tr = &tool_msg["content"][0];
    assert_eq!(tr["type"], "tool_result", "expected tool_result block");
    assert_eq!(tr["tool_use_id"], "call_img1");
    // content 必须是 content-blocks 数组(不是字符串),且含 image base64 块。
    let content = tr["content"]
        .as_array()
        .expect("tool_result.content must be an array");
    assert_eq!(content.len(), 1, "expected exactly one content block");
    let img = &content[0];
    assert_eq!(img["type"], "image", "expected an image block, got {img}");
    assert_eq!(img["source"]["type"], "base64");
    assert_eq!(img["source"]["media_type"], "image/png");
    // base64 数据不应是字节数组文本 `[137,80,...]`。
    let b64 = img["source"]["data"].as_str().expect("base64 data string");
    assert!(
        !b64.contains('[') && !b64.contains('8'),
        "base64 data must not look like a byte-array text, got: {b64}"
    );
    assert!(!b64.is_empty(), "base64 data must be non-empty");
}

/// 反例:纯文本工具结果仍应发 `{"type":"text"}` 块(回归保护,确保图片分支没
/// 破坏文本路径)。
#[tokio::test]
async fn anthropic_tool_result_text_emits_text_block() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let mut req = basic_request();
    req.messages.push(ChatMessage::Tool(ToolResult {
        call_id: "call_t1".into(),
        content: vec![ContentBlock::text("hello world")],
        is_error: false,
    }));

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client.stream(req, CancellationToken::new()).await.unwrap();
    while stream.next().await.is_some() {}

    let received = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&received[0].body);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let messages = v["messages"].as_array().unwrap();
    let tr = &messages.last().unwrap()["content"][0];
    assert_eq!(tr["type"], "tool_result");
    let content = tr["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "hello world");
}

// ── v1.5 review:HTTP 层超时 → 可重试错误分类 ────────────────────

/// review 回归:provider 请求超时(reqwest 总超时)必须以 `LlmError::Http`
/// 浮出 —— model_call 的 `classify_action` 把 `Http` 归为
/// `RetrySame { delay_ms }`(可重试),超时因此进入退避重试 / failover
/// 链路,而不是当作不可恢复错误直接终止回合。
///
/// 此前该行为零覆盖:没有测试验证「慢响应」真的会在配置的 timeout 内
/// 浮出错误(而非无限等待)。
#[tokio::test]
async fn request_timeout_maps_to_retryable_http_error() {
    let server = MockServer::start().await;
    // 服务端 2s 后才响应;客户端 timeout 300ms → 必须在 300ms 附近超时,
    // 而不是等到服务端响应。
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream")
                .set_delay(Duration::from_secs(2)),
        )
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_millis(300),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();

    let started = std::time::Instant::now();
    let result = client
        .stream(basic_request(), CancellationToken::new())
        .await;
    let elapsed = started.elapsed();

    match result {
        Err(LlmError::Http(msg)) => {
            // reqwest 超时的 Display 含 "timed out"(容错不同平台措辞差异,
            // 关键是走了 Http 分支而非 panic / 挂死)。
            assert!(
                msg.contains("timed out") || msg.contains("error sending request"),
                "超时应以 Http 错误浮出,实际: {msg}"
            );
        }
        Err(other) => panic!("期望 Err(LlmError::Http),实际: {other}"),
        Ok(_) => panic!("期望 Err(LlmError::Http),实际: Ok(stream)"),
    }
    // 300ms 超时生效(而非等满服务端 2s 延迟);留裕量防 CI 抖动。
    assert!(
        elapsed < Duration::from_millis(1800),
        "超时应早于服务端响应触发,实际耗时 {elapsed:?}"
    );
}

/// v1.10 功能5:空 `api_key` 时**任何认证头都不发** —— 免 Key 的
/// Anthropic 兼容端点(LM Studio / 第三方路由网关等本地网关)。
/// 此前空串也会拼出 `Authorization: Bearer `,部分网关按「提供了错误
/// 凭据」直接 401。
#[tokio::test]
async fn anthropic_empty_api_key_omits_auth_headers() {
    let server = MockServer::start().await;
    let sse = make_sse(&[
        "event: message_start\ndata: {\"message\":{\"id\":\"msg_k\",\"model\":\"claude-3-5-sonnet-latest\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}",
        "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}",
        "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}",
        "event: message_stop\ndata: {}",
    ]);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: String::new(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(basic_request(), CancellationToken::new())
        .await
        .unwrap();
    let mut ok = false;
    while let Some(e) = stream.next().await {
        if matches!(e, Ok(ChatEvent::ContentDelta(s)) if s == "ok") {
            ok = true;
        }
    }
    assert!(ok, "空 key 请求应正常收到响应");
    // 关键断言(事后检查 received_requests,与 openai 空 key 用例同款):
    // 两种认证头都必须缺席。
    let received = server.received_requests().await.unwrap();
    assert!(!received.is_empty(), "expected a request");
    assert!(
        received[0].headers.get("Authorization").is_none(),
        "空 api_key 不应带 Authorization 头,实际:{:?}",
        received[0].headers.get("Authorization")
    );
    assert!(
        received[0].headers.get("x-api-key").is_none(),
        "空 api_key 不应带 x-api-key 头,实际:{:?}",
        received[0].headers.get("x-api-key")
    );
}

// ── list_models:Anthropic 兼容清单端点 ────────────────────────────

#[tokio::test]
async fn anthropic_list_models_parses_catalog() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        // 自定义 base_url → Bearer(与 chat 端点同规则)
        .and(header("Authorization", "Bearer test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {"type": "model", "id": "claude-sonnet-4-5", "display_name": "Claude Sonnet 4.5"},
                {"type": "model", "id": "claude-opus-4-1", "display_name": "Claude Opus 4.1"}
            ],
            "has_more": false
        })))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "test-key".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let models = client
        .list_models(CancellationToken::new())
        .await
        .unwrap()
        .expect("anthropic 清单端点应返回条目");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "claude-sonnet-4-5");
    // anthropic 端点不报窗口/价格字段 → None 不编造。
    assert_eq!(models[0].context_window, None);
    assert_eq!(models[0].is_free, None);
}

#[tokio::test]
async fn anthropic_list_models_404_degrades_to_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let models = client.list_models(CancellationToken::new()).await.unwrap();
    assert!(models.is_none(), "404 = 端点无清单能力,应诚实降级为 None");
}

/// 审计修复(P1):配置 TTL 必须透传到 wire 的**全部三类断点** ——
/// 修复前消息锚点(`cc` 闭包)/ 尾部工具 / system 兜底三处硬编码
/// `"5m"`,`ZHUYE_CACHE_TTL=1h` 的配置意图不生效。本用例:消息锚点
/// 断点带 1h + 工具尾部标记 + system 块无显式 cc(走兜底注入)→
/// 三处 wire `cache_control.ttl` 均应为 `"1h"`。
#[tokio::test]
async fn anthropic_configured_ttl_reaches_all_breakpoints() {
    use zhuye_llm::request::{CacheBreak, CacheTtl, SystemBlock, ToolSpec};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("event: message_stop\ndata: {}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;

    let mut req = basic_request();
    // system 块不带 cache_control → 走兜底注入(应沿用配置 TTL)。
    req.system = SystemBlocks(vec![SystemBlock {
        text: "be helpful".into(),
        cache_control: None,
        ephemeral: false,
    }]);
    // 消息锚点断点(1h)+ 工具尾部断点标记。
    req.cache_control.push(CacheBreak {
        after_message_index: 0,
        ttl: CacheTtl::OneHour,
    });
    req.tools.push(ToolSpec::Function {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: serde_json::json!({"type": "object"}),
    });
    req.metadata
        .insert("cache_break_tool".to_string(), "true".to_string());

    let client = AnthropicClient::new(AnthropicConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client.stream(req, CancellationToken::new()).await.unwrap();
    // 排空 stream 以确保请求已发出。
    while stream.next().await.is_some() {}
    let received = server.received_requests().await.unwrap();
    assert!(!received.is_empty());
    let body: serde_json::Value =
        serde_json::from_slice(&received[0].body).expect("body 应为 JSON");

    // 1. 消息锚点断点:messages[0] 末块 cache_control.ttl == "1h"。
    let anchor = &body["messages"][0]["content"][0]["cache_control"];
    assert_eq!(anchor["ttl"], "1h", "消息锚点 ttl 未透传: {body}");
    // 2. 尾部工具断点。
    let tool_cc = &body["tools"][0]["cache_control"];
    assert_eq!(tool_cc["ttl"], "1h", "工具断点 ttl 未透传: {body}");
    // 3. system 兜底断点(显式 cc 缺席 → 沿用配置 TTL)。
    let sys_cc = &body["system"][0]["cache_control"];
    assert_eq!(sys_cc["ttl"], "1h", "system 兜底 ttl 未透传: {body}");
}
