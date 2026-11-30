//! Google AI(Gemini)provider 的 wiremock 集成测试。

use futures::StreamExt;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zhuye_llm::providers::{GoogleClient, GoogleConfig};
use zhuye_llm::{
    ChatEvent, ChatMessage, ChatRequest, ContentBlock, LlmError, ModelClient, SystemBlocks,
    UserContent,
};

fn basic_request() -> ChatRequest {
    ChatRequest {
        model: "gemini-2.5-flash".into(),
        messages: vec![ChatMessage::User(UserContent {
            blocks: vec![ContentBlock::text("say hi")],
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

/// 一个完整 Gemini 流式回复帧(文本 + usage + STOP 收尾)。
/// 用 serde_json 组装,避免手写转义出错。
fn sse_frame(text: &str, finish: &str) -> String {
    let frame = serde_json::json!({
        "candidates": [{
            "content": {"parts": [{"text": text}], "role": "model"},
            "finishReason": finish,
            "index": 0
        }],
        "usageMetadata": {
            "promptTokenCount": 10,
            "candidatesTokenCount": 5,
            "totalTokenCount": 15
        },
        "modelVersion": "gemini-2.5-flash",
        "responseId": "resp-1"
    });
    format!("data: {frame}\n\n")
}

#[tokio::test]
async fn google_happy_path_parses_sse() {
    let server = MockServer::start().await;
    let body = format!("{}{}", sse_frame("Hello", "STOP"), sse_frame("", "STOP"));
    // 自定义 base_url(非官方)→ 认证头是 Bearer(与 Anthropic provider
    // 的网关兼容约定一致);官方裸域才是 x-goog-api-key。
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .and(header("Authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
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
    // 期望事件顺序:`MessageStart` → `ContentDelta` → usage → `MessageStop`
    // (usage 每帧累积,取最后一次;第一帧 finishReason=STOP 已带 stop,
    // 第二帧再来的 stop 不重复 —— 流在首个 stop 后收尾)。
    assert!(
        matches!(&events[0], ChatEvent::MessageStart { id, model } if id == "resp-1" && model == "gemini-2.5-flash")
    );
    assert!(matches!(&events[1], ChatEvent::ContentDelta(s) if s == "Hello"));
    assert!(matches!(
        &events[2],
        ChatEvent::Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_write_tokens: 0,
            ..
        }
    ));
    assert!(matches!(&events[3], ChatEvent::MessageStop));
    // 流在首个终态帧收尾(不产生第二份 stop)。
    assert_eq!(events.len(), 4);
}

/// 工具调用帧:functionCall 合成 id,usage 报回,MAX_TOKENS 走截断。
#[tokio::test]
async fn google_tool_call_and_usage_flow() {
    let server = MockServer::start().await;
    let body = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"bash\",\"args\":{\"cmd\":\"ls\"}}}],\"role\":\"model\"},\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":12,\"candidatesTokenCount\":8,\"cachedContentTokenCount\":6,\"totalTokenCount\":20},\"responseId\":\"resp-2\"}\n\n";
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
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
    let saw_tool_start = events.iter().any(|e| {
        matches!(e, ChatEvent::ToolUseStart { id, name, .. } if name == "bash" && !id.is_empty())
    });
    let saw_tool_delta = events
        .iter()
        .any(|e| matches!(e, ChatEvent::ToolUseDelta(s) if s.contains("cmd")));
    let saw_usage = events.iter().any(|e| {
        matches!(e, ChatEvent::Usage { input_tokens, output_tokens, cached_tokens, .. }
            if *input_tokens == 12 && *output_tokens == 8 && *cached_tokens == 6)
    });
    let saw_stop = events.iter().any(|e| matches!(e, ChatEvent::MessageStop));
    assert!(saw_tool_start, "expected ToolUseStart(bash)");
    assert!(saw_tool_delta, "expected ToolUseDelta with cmd");
    // cached(6) ≤ input(12) —— promptTokenCount 本就含 cached,无需折入。
    assert!(saw_usage, "expected Usage(12,8,6)");
    assert!(saw_stop, "expected MessageStop");
}

/// MAX_TOKENS → `MessageStopTruncated`(引擎据此自动续接截断回合)。
#[tokio::test]
async fn google_max_tokens_maps_to_truncated_stop() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(sse_frame("截断", "MAX_TOKENS"), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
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
        events
            .iter()
            .any(|e| matches!(e, ChatEvent::MessageStopTruncated { stop_reason } if stop_reason == "MAX_TOKENS")),
        "{events:?}"
    );
}

#[tokio::test]
async fn google_401_and_403_map_to_auth_error() {
    for status in [401, 403] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(
                "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            ))
            .respond_with(ResponseTemplate::new(status).set_body_string("API key not valid"))
            .mount(&server)
            .await;

        let client = GoogleClient::new(GoogleConfig {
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
        assert!(matches!(err, LlmError::Auth), "status {status} → Auth");
    }
}

#[tokio::test]
async fn google_429_honors_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "5")
                .set_body_string("resource exhausted"),
        )
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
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
    match err {
        LlmError::RateLimited { retry_after_ms } => assert_eq!(retry_after_ms, 5000),
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

/// 出站请求体形状:contents role、systemInstruction、generationConfig、
/// 模型名在 URL path(不在 body)。
#[tokio::test]
async fn google_request_body_shape_and_auth_header() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse_frame("ok", "STOP"), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let request = ChatRequest {
        system: SystemBlocks(vec![zhuye_llm::SystemBlock {
            text: "核心 prompt".into(),
            cache_control: None,
            ephemeral: false,
        }]),
        temperature: Some(0.4),
        max_tokens: Some(512),
        stop: vec!["END".into()],
        ..basic_request()
    };
    let client = GoogleClient::new(GoogleConfig {
        api_key: "test-key".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(request, CancellationToken::new())
        .await
        .unwrap();
    while let Some(ev) = stream.next().await {
        ev.expect("event");
    }

    let received = server.received_requests().await.unwrap();
    assert!(!received.is_empty());
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert!(
        body.get("model").is_none(),
        "模型名在 URL path,不在 body: {body}"
    );
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "核心 prompt");
    assert_eq!(body["contents"][0]["role"], "user");
    assert_eq!(body["contents"][0]["parts"][0]["text"], "say hi");
    let temp = body["generationConfig"]["temperature"].as_f64().unwrap();
    assert!((temp - 0.4).abs() < 1e-3, "{body}");
    assert_eq!(body["generationConfig"]["maxOutputTokens"], 512);
    assert_eq!(body["generationConfig"]["stopSequences"][0], "END");
    // 自定义 base_url(非官方)→ Bearer;官方裸域才用 x-goog-api-key。
    let auth = received[0]
        .headers
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert_eq!(auth, "Bearer test-key");
}

/// 空 `api_key` 不发认证头(免 Key 的本地网关同口径)。
#[tokio::test]
async fn google_empty_api_key_omits_auth_header() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse_frame("ok", "STOP"), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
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
    while let Some(ev) = stream.next().await {
        ev.expect("event");
    }

    let received = server.received_requests().await.unwrap();
    assert!(!received.is_empty());
    assert!(
        received[0].headers.get("x-goog-api-key").is_none()
            && received[0].headers.get("Authorization").is_none(),
        "空 api_key 时不应带认证头"
    );
}

/// `list_models` 走 `GET {base}/v1beta/models`,`models/` 前缀剥成裸 id。
#[tokio::test]
async fn google_list_models_parses_listing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "models": [
                {
                    "name": "models/gemini-2.5-flash",
                    "displayName": "Gemini 2.5 Flash",
                    "inputTokenLimit": 1048576,
                    "outputTokenLimit": 65536,
                    "supportedGenerationMethods": ["generateContent"]
                },
                {"name": "models/gemini-2.5-pro", "inputTokenLimit": 2097152}
            ]
        })))
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
        api_key: "k".into(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let list = client
        .list_models(CancellationToken::new())
        .await
        .expect("清单拉取不应失败")
        .expect("该 provider 应提供清单");

    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "gemini-2.5-flash");
    assert_eq!(list[0].context_window, Some(1048576));
    assert_eq!(list[0].max_output_tokens, Some(65536));
    assert_eq!(list[1].id, "gemini-2.5-pro");
}

/// 清单端点不存在(404)→ `Ok(None)`(诚实降级,不当故障)。
#[tokio::test]
async fn google_list_models_404_returns_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1beta/models"))
        .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
        api_key: String::new(),
        base_url: Some(server.uri()),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let result = client.list_models(CancellationToken::new()).await;
    assert!(
        matches!(result, Ok(None)),
        "404 应降级为 Ok(None),实际:{result:?}"
    );
}

/// base_url 已带版本段(/v1beta)→ 不重复追加;自定义网关路径保留。
#[tokio::test]
async fn google_base_url_with_version_segment_not_duplicated() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse_frame("ok", "STOP"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let client = GoogleClient::new(GoogleConfig {
        api_key: "test-key".into(),
        base_url: Some(format!("{}/v1beta", server.uri())),
        timeout: Duration::from_secs(5),
        temperature: None,
        max_tokens: None,
    })
    .unwrap();
    let mut stream = client
        .stream(basic_request(), CancellationToken::new())
        .await
        .expect("stream");
    while let Some(ev) = stream.next().await {
        ev.expect("event");
    }
    let received = server.received_requests().await.unwrap();
    let urls: Vec<String> = received
        .iter()
        .map(|r| r.url.as_str().to_string())
        .collect();
    assert!(
        urls.iter().all(|u| u.contains("/v1beta/models/")),
        "全部请求应打到 /v1beta 版本段路径: {urls:?}"
    );
    assert!(
        urls.iter().all(|u| !u.contains("/v1beta/v1beta")),
        "版本段不得重复: {urls:?}"
    );
}

/// 流内错误帧(HTTP 200 + `data: {"error":{...}}`)→ Error 事件;
/// 配额语义映射 RateLimited。
#[tokio::test]
async fn google_in_stream_error_frame_yields_error_event() {
    let server = MockServer::start().await;
    let body = concat!(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]}}],\"responseId\":\"resp-3\"}\n\n",
        "data: {\"error\":{\"code\":429,\"message\":\"Resource has been exhausted (e.g. check quota).\",\"status\":\"RESOURCE_EXHAUSTED\"}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let client = GoogleClient::new(GoogleConfig {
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
    let mut events = Vec::new();
    while let Some(e) = stream.next().await {
        events.push(e.unwrap());
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ChatEvent::Error(LlmError::RateLimited { .. }))),
        "流内配额错误应产出 RateLimited 事件:{events:?}"
    );
    // 错误帧不是内容帧:无正文产出。
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ChatEvent::ContentDelta(_))),
        "错误帧不应产出内容增量"
    );
}
