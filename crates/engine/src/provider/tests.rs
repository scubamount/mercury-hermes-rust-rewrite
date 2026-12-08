use super::*;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{Stream, stream};
use std::{
    convert::Infallible,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};
use tokio::sync::mpsc;

const OPENAI_TOOLS: &str = include_str!("fixtures/openai_parallel_tools.sse");
const ANTHROPIC_TOOLS: &str = include_str!("fixtures/anthropic_tools.sse");
const ANTHROPIC_TEXT: &str = include_str!("fixtures/anthropic_text.sse");
const OPENAI_TEXT: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

fn config(base_url: impl Into<String>) -> Config {
    Config {
        kind: Default::default(),
        cliproxyapi: None,
        base_url: base_url.into(),
        model: "fixture-model".into(),
        api_key: String::new(),
    }
}

fn sse(data: &'static str) -> Response {
    // Split inside JSON, SSE delimiters, and UTF-8 code points to exercise the
    // actual network/SSE decoder rather than splitting fixtures on newlines.
    let chunks = data
        .as_bytes()
        .chunks(7)
        .map(|part| Ok::<_, Infallible>(Bytes::copy_from_slice(part)))
        .collect::<Vec<_>>();
    Response::builder()
        .header("content-type", "text/event-stream; charset=utf-8")
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap()
}

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{address}"), task)
}

fn user_messages() -> Vec<Value> {
    vec![json!({"role":"user","content":"Hello"})]
}

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct EnvVar {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVar {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }

    fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        unsafe { std::env::remove_var(key) };
        Self { key, previous }
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        unsafe {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[test]
fn provider_kinds_keep_their_wire_names() {
    assert_eq!(ProviderKind::Auto.as_str(), "auto");
    assert_eq!(ProviderKind::CliProxyApi.as_str(), "cliproxyapi");
    assert_eq!(ProviderKind::OpenCodeGo.as_str(), "opencode_go");
}

#[test]
fn provider_config_takes_the_explicit_environment_keys() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _kind = EnvVar::set("HERMES_RUST_PROVIDER_KIND", "opencode_go");
    let _model = EnvVar::set("HERMES_RUST_MODEL", "kimi-k3");
    let _key = EnvVar::set("HERMES_RUST_API_KEY", "explicit-fixture-key");
    let _base = EnvVar::remove("HERMES_RUST_BASE_URL");
    let _official = EnvVar::set("OPENCODE_GO_API_KEY", "official-fixture-key");
    let config = Config::from_profile_env(None);
    assert_eq!(config.kind, ProviderKind::OpenCodeGo);
    assert_eq!(config.base_url, OPENCODE_GO);
    assert_eq!(config.model, "kimi-k3");
    assert_eq!(config.api_key, "explicit-fixture-key");
}

#[test]
fn provider_config_falls_back_to_an_official_key() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let _kind = EnvVar::remove("HERMES_RUST_PROVIDER_KIND");
    let _base = EnvVar::set("HERMES_RUST_BASE_URL", OPENCODE_GO);
    let _key = EnvVar::remove("HERMES_RUST_API_KEY");
    let _official = EnvVar::set("OPENCODE_GO_API_KEY", "official-fixture-key");
    let config = Config::from_profile_env(None);
    assert_eq!(config.kind, ProviderKind::Auto);
    assert_eq!(config.api_key, "official-fixture-key");
}

#[test]
fn terminal_calls_and_mixed_text_items_are_delivered_once() {
    let mut stream = ResponsesStream::default();
    let call = json!({"type":"function_call","call_id":"first","name":"read_file","arguments":"{}"});
    let last = json!({"type":"function_call","call_id":"last","name":"get_current_time","arguments":"{}"});
    let message = |text: &str| json!({"type":"message","content":[{"type":"output_text","text":text}]});
    let mut shown = String::new();
    for event in [
        json!({"type":"response.output_text.delta","delta":"First. "}),
        json!({"type":"response.output_item.done","item":message("First. ")}),
        json!({"type":"response.output_item.done","item":message("Second.")}),
        json!({"type":"response.output_item.done","item":call}),
        json!({"type":"response.completed","response":{"output":[message("First. "),message("Second."),call,last]}}),
    ] {
        stream.accept(&event.to_string(), &mut |part| { shown.push_str(part); Ok(()) }).unwrap();
    }
    let calls = stream.finish().unwrap();
    assert_eq!(calls.iter().map(|call| call.id.as_str()).collect::<Vec<_>>(), ["first","last"]);
    assert_eq!(shown, "First. Second.");
}

#[tokio::test]
async fn structured_plugin_call_sets_the_reasoning_model_completion_limit() {
    let router = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let correct = body.get("max_tokens").is_none() && body["max_completion_tokens"] == 125;
        Json(json!({"choices":[{"message":{"content":json!({"correct":correct}).to_string()}}]}))
    }));
    let (base, server) = serve(router).await;
    let config = Config { model:"o3-mini".into(), ..config(format!("{base}/v1")) };
    let home = tempfile::tempdir().unwrap();
    let route = crate::inference::ProviderRoute::new(config, None);
    let response = crate::plugin_inference::serve(home.path(), Some(&route), &json!({
        "operation":"acomplete_structured","kwargs":{"instructions":"Return JSON","input":[{"type":"text","text":"check"}],
        "max_tokens":125,"schema_name":"fixture","json_schema":{"type":"object"}}
    })).await.unwrap();
    assert_eq!(response["parsed"]["correct"], true);
    server.abort();
}

#[tokio::test]
async fn streamed_and_structured_responses_share_selected_reasoning() {
    let router = Router::new().route("/responses", post(|Json(body): Json<Value>| async move {
        assert!(body.get("reasoning_effort").is_none());
        let effort = body["input"][0]["content"][0]["text"].as_str().unwrap();
        if effort == "default" {
            assert!(body.get("reasoning").is_none());
        } else {
            assert_eq!(body["reasoning"], json!({"effort": effort}));
        }
        sse(concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
            "data: {\"type\":\"response.completed\"}\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    for (selected, wire) in [(None, "default"), (Some("low"), "low"), (Some("high"), "high"),
        (Some("none"), "none"), (Some("ultra"), "max")]
    {
        let mut provider = Provider::new_with_options(config(&base), crate::models::GenerationOptions {
            reasoning_effort: selected.map(str::to_owned),
            ..Default::default()
        }).unwrap();
        provider.protocol = Protocol::Responses;
        provider.endpoint = format!("{base}/responses").parse().unwrap();
        let mut text = String::new();
        provider.stream_with_tools(vec![json!({"role":"user","content":wire})], &[], |delta| {
            text.push_str(delta);
            Ok(())
        }).await.unwrap();
        assert_eq!(text, "{\"ok\":true}");
        assert_eq!(provider.complete_json("Output JSON.", wire, "fixture_schema", &json!({"type":"object"}))
            .await.unwrap(), json!({"ok":true}));
    }
    server.abort();
}

#[tokio::test]
async fn complete_json_returns_the_structured_value() {
    let router = Router::new().route("/v1/chat/completions", post(|| async {
        Json(json!({"choices":[{"message":{"content":json!({"ok":true}).to_string()},"finish_reason":"stop"}]}))
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let value = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.complete_json("Output JSON.", "Hello", "fixture_schema", &json!({"type":"object"})),
    )
    .await
    .expect("complete_json timed out")
    .unwrap();
    assert_eq!(value, json!({"ok":true}));
    server.abort();
}

#[test]
fn catalog_requests_use_provider_routes_and_authentication() {
    for (base, expected, anthropic, bearer) in [
        (OPENAI, format!("{OPENAI}/models"), false, true),
        (ANTHROPIC, format!("{ANTHROPIC}/models"), true, false),
        ("http://127.0.0.1:12345/custom/chat/completions", "http://127.0.0.1:12345/custom/models".into(), false, true),
    ] {
        let provider = Provider::new(Config { api_key: "catalog-fixture-token".into(), ..config(base) }).unwrap();
        let mut requests = provider.catalog_requests().unwrap();
        assert_eq!(requests.len(), 1);
        let request = requests.remove(0).build().unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(request.url().as_str(), expected);
        assert!(request.body().is_none());
        assert_eq!(request.headers().get("authorization").map(|value| value.to_str().unwrap()),
            bearer.then_some("Bearer catalog-fixture-token"));
        assert_eq!(request.headers().get("x-api-key").map(|value| value.to_str().unwrap()),
            anthropic.then_some("catalog-fixture-token"));
        assert_eq!(request.headers().get("anthropic-version").map(|value| value.to_str().unwrap()),
            anthropic.then_some("2023-06-01"));
    }
    let subscription = crate::accounts::CATALOG.iter().find(|account| {
        Url::parse(account.base_url).unwrap().host_str() == Some("chatgpt.com")
    }).unwrap();
    let expected_path = format!("{}/models", Url::parse(subscription.base_url).unwrap().path());
    for base in [subscription.base_url.to_owned(), format!("{}/responses", subscription.base_url)] {
        let provider = Provider::new(Config { api_key: "subscription-fixture-token".into(), ..config(base) }).unwrap();
        let requests = provider.catalog_requests().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, version) in requests.into_iter().zip(["99.0.0", "0.0.0"]) {
            let request = request.build().unwrap();
            assert_eq!(request.url().path(), expected_path);
            assert_eq!(request.url().query(), Some(format!("client_version={version}").as_str()));
            assert_eq!(request.headers()["originator"], "hermes-agent");
            assert_eq!(request.headers()["authorization"], "Bearer subscription-fixture-token");
        }
    }
    let gateway = crate::accounts::CATALOG.iter().find(|account| {
        Url::parse(account.base_url).unwrap().path().ends_with("/anthropic")
    }).unwrap();
    let expected_path = format!("{}/v1/models", Url::parse(gateway.base_url).unwrap().path());
    for base in [gateway.base_url.to_owned(), format!("{}/v1/messages", gateway.base_url)] {
        let provider = Provider::new(Config { api_key: "gateway-fixture-token".into(), ..config(base) }).unwrap();
        let request = provider.catalog_requests().unwrap().remove(0).build().unwrap();
        assert_eq!(request.url().path(), expected_path);
        assert_eq!(request.headers()["authorization"], "Bearer gateway-fixture-token");
    }
}

#[tokio::test]
async fn structured_completion_uses_the_native_provider_request() {
    let router = Router::new()
        .route(
            "/v1/messages",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["x-api-key"], "anthropic-fixture-key");
                assert_eq!(headers["anthropic-version"], "2023-06-01");
                assert_eq!(body["system"], "Output JSON.");
                assert_eq!(body["stream"], false);
                assert_eq!(body["output_config"]["format"]["type"], "json_schema");
                Json(json!({
                    "stop_reason":"end_turn",
                    "content":[{"type":"text","text":"{\"ok\":true}"}],
                }))
            }),
        )
        .route(
            "/responses",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer codex-fixture-token");
                assert_eq!(headers["originator"], "hermes-agent");
                assert_eq!(body["instructions"], "Output JSON.");
                assert_eq!(body["store"], false);
                assert_eq!(body["text"]["format"]["name"], "fixture_schema");
                sse(concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n",
                ))
            }),
        );
    let (base, server) = serve(router).await;
    let anthropic = Provider::new(Config {
        api_key: "anthropic-fixture-key".into(),
        ..config(format!("{base}/v1/messages"))
    })
    .unwrap();
    let mut codex = Provider::new(Config {
        api_key: "codex-fixture-token".into(),
        ..config(&base)
    })
    .unwrap();
    // Keep the Codex wire path under test without making an account request.
    codex.protocol = Protocol::Responses;
    codex.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({
        "type":"object", "properties":{"ok":{"type":"boolean"}},
        "required":["ok"], "additionalProperties":false,
    });
    for provider in [anthropic, codex] {
        assert_eq!(
            provider.complete_json("Output JSON.", "Hello", "fixture_schema", &schema)
                .await.unwrap(),
            json!({"ok":true}),
        );
    }
    server.abort();
}

#[test]
fn endpoint_detection_preserves_explicit_paths_and_supports_ipv6_loopback() {
    for (base, protocol, endpoint) in [
        (
            OPENROUTER,
            Protocol::OpenAi,
            "https://openrouter.ai/api/v1/chat/completions",
        ),
        (
            OPENAI,
            Protocol::OpenAi,
            "https://api.openai.com/v1/chat/completions",
        ),
        (
            "https://api.openai.com",
            Protocol::OpenAi,
            "https://api.openai.com/v1/chat/completions",
        ),
        (
            ANTHROPIC,
            Protocol::Anthropic,
            "https://api.anthropic.com/v1/messages",
        ),
        (
            "https://api.anthropic.com",
            Protocol::Anthropic,
            "https://api.anthropic.com/v1/messages",
        ),
        (
            "https://proxy.example/custom/messages",
            Protocol::Anthropic,
            "https://proxy.example/custom/messages",
        ),
        (
            "http://localhost:11434/v1",
            Protocol::OpenAi,
            "http://localhost:11434/v1/chat/completions",
        ),
        (
            "http://[::1]:8080/v1/chat/completions",
            Protocol::OpenAi,
            "http://[::1]:8080/v1/chat/completions",
        ),
        (
            "http://localhost:1234/v1/chat/completions/",
            Protocol::OpenAi,
            "http://localhost:1234/v1/chat/completions",
        ),
        (
            crate::portal::INFERENCE,
            Protocol::OpenAi,
            "https://inference-api.nousresearch.com/v1/chat/completions",
        ),
    ] {
        let mut config = config(base);
        config.api_key = "unit-test-key".into();
        config.validate().unwrap();
        let actual = config.endpoint().unwrap();
        assert_eq!(actual.0, protocol);
        assert_eq!(actual.1.as_str(), endpoint);
    }
}

#[test]
fn credential_fallback_is_limited_to_exact_official_origins_and_paths() {
    assert_eq!(official_key_env(OPENROUTER), Some("OPENROUTER_API_KEY"));
    assert_eq!(
        official_key_env("https://api.openai.com/v1/"),
        Some("OPENAI_API_KEY")
    );
    assert_eq!(official_key_env(ANTHROPIC), Some("ANTHROPIC_API_KEY"));
    assert_eq!(official_key_env(OPENCODE_GO), Some("OPENCODE_GO_API_KEY"));
    assert_eq!(official_key_env("https://opencode.ai/zen/go/v1/"), Some("OPENCODE_GO_API_KEY"));
    for base in [
        "http://localhost:8000/v1",
        "https://evil.example/v1",
        "https://api.openai.com.evil.example/v1",
        "https://api.openai.com/custom",
        "https://api.openai.com:444/v1",
        "https://user@api.openai.com/v1",
        "https://api.openai.com/v1?api_key=wrong",
        crate::portal::INFERENCE,
    ] {
        assert_eq!(official_key_env(base), None);
    }
}

#[test]
fn config_rejects_remote_http_embedded_credentials_and_invalid_keys() {
    for base in [
        "http://remote.example/v1",
        "https://user:password@proxy.example/v1",
        "https://proxy.example/v1?secret=hidden",
        "https://proxy.example/v1#fragment",
    ] {
        assert!(config(base).validate().is_err());
    }
    let mut invalid = config("http://127.0.0.1:1234/v1");
    invalid.api_key = "test\r\nheader".into();
    assert!(invalid.validate().is_err());
    assert!(
        config(crate::portal::INFERENCE).validate().is_ok(),
        "Portal configuration can be validated before sign-in"
    );
}

#[test]
fn anthropic_request_translates_parallel_results_denials_and_tool_schemas() {
    let tools = vec![
        json!({"type":"function","function":{"name":"read_file","description":"Read a file","strict":true,"parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}}}),
    ];
    let messages = vec![
        json!({"role":"system","content":"System instructions"}),
        json!({"role":"user","content":"Read the files"}),
        json!({"role":"assistant","content":"I'll read both.","tool_calls":[
            {"id":"call_one","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"one.txt\"}"}},
            {"id":"call_two","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"two.txt\"}"}}
        ]}),
        json!({"role":"tool","tool_call_id":"call_one","content":"file contents"}),
        json!({"role":"tool","tool_call_id":"call_two","content":"{\"error\":\"User denied this tool call\"}"}),
        json!({"role":"user","content":"Use what you have"}),
    ];
    let body = anthropic_body("claude-fixture", messages, &tools).unwrap();
    assert_eq!(body["system"], "System instructions");
    assert_eq!(body["max_tokens"], 8192);
    assert_eq!(body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        body["messages"][1]["content"][1],
        json!({"type":"tool_use","id":"call_one","name":"read_file","input":{"path":"one.txt"}})
    );
    let results = &body["messages"][2]["content"];
    assert_eq!(results[0]["tool_use_id"], "call_one");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[1]["tool_use_id"], "call_two");
    assert_eq!(results[1]["is_error"], true);
    assert_eq!(
        results[2],
        json!({"type":"text","text":"Use what you have"})
    );
    assert_eq!(
        body["tools"][0]["input_schema"],
        tools[0]["function"]["parameters"]
    );
    assert!(body["tools"][0].get("function").is_none());
}

#[tokio::test]
async fn openai_stream_assembles_parallel_tool_deltas_over_real_http() {
    let (captured_tx, mut captured_rx) = mpsc::channel(1);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                captured_tx.send((headers, body)).await.unwrap();
                sse(OPENAI_TOOLS)
            },
        ),
    );
    let (base, server) = serve(router).await;
    let mut config = config(format!("{base}/v1"));
    config.api_key = "unit-test-key".into();
    let provider = Provider::new(config).unwrap();
    let mut text = String::new();
    let custom_tool = json!({"type":"function","function":{"name":"custom","parameters":{"type":"object","properties":{}}}});
    let calls = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.stream_with_tools(
            user_messages(),
            std::slice::from_ref(&custom_tool),
            |delta| {
                text.push_str(delta);
                Ok(())
            },
        ),
    )
    .await
    .expect("stream timed out")
    .unwrap();
    assert_eq!(text, "I'll inspect the workspace.");
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0],
        ToolCall {
            id: "call_read".into(),
            name: "read_file".into(),
            arguments: "{\"path\":\"notes/hello.txt\"}".into()
        }
    );
    assert_eq!(calls[1].arguments, "{}");
    let (headers, body) = captured_rx.recv().await.unwrap();
    assert_eq!(headers["authorization"], "Bearer unit-test-key");
    assert_eq!(
        headers["user-agent"],
        concat!("HermesRust/", env!("CARGO_PKG_VERSION"))
    );
    assert!(!headers.contains_key("x-api-key"));
    assert_eq!(body["tools"], json!([custom_tool]));
    server.abort();
}

#[tokio::test]
async fn native_anthropic_stream_assembles_tools_and_sends_native_headers() {
    let (captured_tx, mut captured_rx) = mpsc::channel(1);
    let router = Router::new().route(
        "/v1/messages",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                captured_tx.send((headers, body)).await.unwrap();
                sse(ANTHROPIC_TOOLS)
            },
        ),
    );
    let (base, server) = serve(router).await;
    let mut config = config(format!("{base}/v1/messages"));
    config.api_key = "unit-test-key".into();
    let provider = Provider::new(config).unwrap();
    let mut text = String::new();
    let calls = provider
        .stream(user_messages(), |delta| {
            text.push_str(delta);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(text, "I'll read the note.");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "toolu_read");
    assert_eq!(calls[0].arguments, "{\"path\":\"notes/hello.txt\"}");
    assert_eq!(calls[1].arguments, "{}");
    let (headers, body) = captured_rx.recv().await.unwrap();
    assert_eq!(headers["x-api-key"], "unit-test-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(!headers.contains_key("authorization"));
    assert!(body["tools"][0]["input_schema"].is_object());
    server.abort();
}

#[tokio::test]
async fn native_anthropic_text_handles_split_utf8_and_terminal_message_stop() {
    let (base, server) =
        serve(Router::new().route("/v1/messages", post(|| async { sse(ANTHROPIC_TEXT) }))).await;
    let provider = Provider::new(config(format!("{base}/v1/messages"))).unwrap();
    let mut text = String::new();
    let calls = provider
        .stream(user_messages(), |delta| {
            text.push_str(delta);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(text, "Hello 🌏");
    assert!(calls.is_empty());
    server.abort();
}

#[tokio::test]
async fn local_provider_needs_no_auth_and_empty_tool_registry_is_supported() {
    let (captured_tx, mut captured_rx) = mpsc::channel(1);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                captured_tx.send((headers, body)).await.unwrap();
                sse(OPENAI_TEXT)
            },
        ),
    );
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(base)).unwrap();
    let calls = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())),
    )
    .await
    .expect("stream timed out")
    .unwrap();
    assert!(calls.is_empty());
    let (headers, body) = captured_rx.recv().await.unwrap();
    assert!(!headers.contains_key("authorization"));
    assert!(body.get("tools").is_none());
    server.abort();
}

#[test]
fn openai_finish_reasons_never_dispatch_truncated_tools() {
    for reason in ["length", "content_filter", "stop", "function_call", "error"] {
        let mut state = OpenAiStream::default();
        state.accept(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_test","function":{"name":"write_file","arguments":"{\"path\":"}}]},"finish_reason":reason}]}).to_string(), &mut |_| Ok(())).unwrap();
        assert!(
            state.finish().is_err(),
            "Unexpected usable result for {reason}"
        );
    }
    assert!(OpenAiStream::default().finish().is_err());
}

#[test]
fn invalid_duplicate_or_excessive_tools_are_rejected() {
    let call = ToolCall {
        id: "same".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    };
    assert!(valid_calls(vec![call.clone(), call]).is_err());
    for arguments in ["[]", "null", "{\"unfinished\":"] {
        assert!(
            valid_calls(vec![ToolCall {
                id: "call".into(),
                name: "read_file".into(),
                arguments: arguments.into()
            }])
            .is_err()
        );
    }
    let mut state = OpenAiStream::default();
    assert!(state.accept(&json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":8,"id":"call","function":{"name":"read_file","arguments":"{}"}}]},"finish_reason":null}]}).to_string(), &mut |_| Ok(())).is_err());
}

#[test]
fn anthropic_disconnect_and_limit_never_dispatch_tools() {
    let mut state = AnthropicStream::default();
    for data in ANTHROPIC_TOOLS
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
    {
        if data.contains("\"type\":\"message_stop\"") {
            break;
        }
        state.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert!(state.finish().is_err());
    let mut limited = AnthropicStream::default();
    for data in ANTHROPIC_TOOLS
        .replace(
            "\"stop_reason\":\"tool_use\"",
            "\"stop_reason\":\"max_tokens\"",
        )
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
    {
        limited.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert!(
        limited
            .finish()
            .unwrap_err()
            .to_string()
            .contains("token limit")
    );
}

#[tokio::test]
async fn http_and_in_stream_errors_redact_configured_credentials() {
    for (path, router) in [
        ("/v1/chat/completions", Router::new().route("/v1/chat/completions", post(|| async { (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"Invalid unit-test-secret"}}))) }))),
        ("/v1/chat/completions", Router::new().route("/v1/chat/completions", post(|| async { sse("data: {\"error\":{\"code\":429,\"message\":\"Limited unit-test-secret\"}}\n\n") }))),
        ("/v1/chat/completions", Router::new().route("/v1/chat/completions", post(|| async { sse("event: error\ndata: {\"message\":\"Failed unit-test-secret\"}\n\n") }))),
        ("/v1/messages", Router::new().route("/v1/messages", post(|| async { sse("event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded unit-test-secret\"}}\n\n") }))),
    ] {
        let (base, server) = serve(router).await;
        let mut config = config(format!("{base}{path}"));
        config.api_key = "unit-test-secret".into();
        let error = Provider::new(config).unwrap().stream(user_messages(), |_| Ok(())).await.unwrap_err().to_string();
        assert!(error.contains("[redacted]"));
        assert!(!error.contains("unit-test-secret"));
        server.abort();
    }
}

#[tokio::test]
async fn http_error_supports_top_level_detail_and_non_json_access_hints() {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::FORBIDDEN,
                Json(json!({"detail":"Inference scope missing"})),
            )
        }),
    );
    let (base, server) = serve(router).await;
    let error = Provider::new(config(format!("{base}/v1")))
        .unwrap()
        .stream(user_messages(), |_| Ok(()))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Inference scope missing"));
    server.abort();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::FORBIDDEN,
                [("content-type", "text/html")],
                "<html>gateway response</html>",
            )
        }),
    );
    let (base, server) = serve(router).await;
    let error = Provider::new(config(format!("{base}/v1")))
        .unwrap()
        .stream(user_messages(), |_| Ok(()))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Inference access denied"));
    assert!(error.contains("non-JSON error; content type: text/html"));
    assert!(!error.contains("<html>"));
    server.abort();
}

#[test]
fn refusals_complete_without_tools_and_unknown_anthropic_events_are_ignored() {
    let mut state = OpenAiStream::default();
    let mut text = String::new();
    state.accept(r#"{"choices":[{"index":0,"delta":{"refusal":"I cannot help with that."},"finish_reason":"stop"}]}"#, &mut |delta| { text.push_str(delta); Ok(()) }).unwrap();
    assert!(state.finish().unwrap().is_empty());
    assert_eq!(text, "I cannot help with that.");
    let mut state = AnthropicStream::default();
    state
        .accept(r#"{"type":"future_event","data":"ignored"}"#, &mut |_| {
            Ok(())
        })
        .unwrap();
    for data in ANTHROPIC_TEXT
        .replace(
            "\"stop_reason\":\"end_turn\"",
            "\"stop_reason\":\"refusal\"",
        )
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
    {
        state.accept(data, &mut |_| Ok(())).unwrap();
    }
    assert!(state.finish().unwrap().is_empty());
}

#[test]
fn malformed_events_and_closed_ui_abort_before_tools_can_execute() {
    let mut state = OpenAiStream::default();
    assert!(state.accept("invalid JSON", &mut |_| Ok(())).is_err());
    assert!(
        state
            .accept(
                r#"{"choices":[{"index":0,"delta":{"content":"text"},"finish_reason":"stop"}]}"#,
                &mut |_| Err(anyhow!("UI closed"))
            )
            .is_err()
    );
    let mut state = AnthropicStream::default();
    assert!(state.accept(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"no start"}}"#, &mut |_| Ok(())).is_err());
}

struct PendingBody {
    sent: bool,
    dropped: Arc<AtomicBool>,
}
impl Stream for PendingBody {
    type Item = std::result::Result<Bytes, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.sent {
            return Poll::Pending;
        }
        self.sent = true;
        Poll::Ready(Some(Ok(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Started\"},\"finish_reason\":null}]}\n\n"))))
    }
}
impl Drop for PendingBody {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn cancelling_stream_drops_http_response_and_server_body() {
    let dropped = Arc::new(AtomicBool::new(false));
    let server_dropped = dropped.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(PendingBody {
                    sent: false,
                    dropped: server_dropped,
                }))
                .unwrap()
        }),
    );
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    {
        let request = provider.stream(user_messages(), |text| {
            seen_tx.send(text.to_owned()).unwrap();
            Ok(())
        });
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => panic!("Pending stream ended unexpectedly: {result:?}"),
            text = seen_rx.recv() => assert_eq!(text.as_deref(), Some("Started")),
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("No initial stream text"),
        }
        // Leaving the scope drops the future exactly as Session cancellation does.
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Cancellation did not close the server's response stream");
    server.abort();
}

#[test]
fn permits_empty_usage_trailer_after_finish_but_rejects_late_tokens() {
    let mut state = OpenAiStream::default();
    let mut text = String::new();
    let mut emit = |delta: &str| {text.push_str(delta); Ok(())};
    state.accept(r#"{"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}"#, &mut emit).unwrap();
    state.accept(r#"{"choices":[{"index":0,"delta":{},"finish_reason":null}],"usage":{"completion_tokens":1}}"#, &mut emit).unwrap();
    assert!(state.accept(r#"{"choices":[{"index":0,"delta":{"content":"untrusted late text"},"finish_reason":null}]}"#, &mut emit).is_err());
    assert_eq!(text,"finished");
}

#[test]
fn openai_stream_accept_returns_true_only_for_the_done_sentinel() {
    let mut stream = OpenAiStream::default();
    let mut text = String::new();
    let mut emit = |delta: &str| { text.push_str(delta); Ok(()) };
    assert!(!stream.accept(
        r#"{"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#,
        &mut emit,
    ).unwrap());
    drop(emit);
    assert_eq!(text, "Hello");
    assert!(stream.accept("[DONE]", &mut |_| Ok(())).unwrap());
}

#[test]
fn codex_subscription_uses_the_responses_protocol() {
    let config = Config { kind: Default::default(), cliproxyapi: None, base_url: "https://chatgpt.com/backend-api/codex".into(), model: "gpt-5.5".into(), api_key: "t".into() };
    let (protocol, url) = config.endpoint().unwrap();
    assert_eq!(protocol, Protocol::Responses);
    assert_eq!(url.as_str(), "https://chatgpt.com/backend-api/codex/responses");
    let minimax = Config { kind: Default::default(), cliproxyapi: None, base_url: "https://api.minimax.io/anthropic".into(), model: "MiniMax-M2".into(), api_key: "t".into() };
    let (protocol, url) = minimax.endpoint().unwrap();
    assert_eq!((protocol, url.as_str()), (Protocol::Anthropic, "https://api.minimax.io/anthropic/v1/messages"));
    let body = responses_body_aliased("gpt-5.5", vec![
        json!({"role":"system","content":"Be brief."}), json!({"role":"user","content":"hi"}),
        json!({"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{}"}}]}),
        json!({"role":"tool","tool_call_id":"c1","content":"ok"}),
    ], &[json!({"type":"function","function":{"name":"read_file","description":"Read","parameters":{"type":"object"}}})], false);
    assert_eq!(body["instructions"], "Be brief.");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(body["input"][1]["type"], "function_call");
    assert_eq!(body["input"][2]["type"], "function_call_output");
    assert_eq!(body["tools"][0]["name"], "read_file");
    assert_eq!(body["store"], false);
    let mut stream = ResponsesStream::default();
    let mut text = String::new();
    let mut emit = |t: &str| { text.push_str(t); Ok(()) };
    assert!(!stream.accept(r#"{"type":"response.output_text.delta","delta":"Hel"}"#, &mut emit).unwrap());
    assert!(!stream.accept(r#"{"type":"response.output_text.delta","delta":"lo"}"#, &mut emit).unwrap());
    assert!(!stream.accept(r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c2","name":"list_directory","arguments":"{\"path\":\".\"}"}}"#, &mut emit).unwrap());
    assert!(stream.accept(r#"{"type":"response.completed","response":{}}"#, &mut emit).unwrap());
    assert_eq!(text, "Hello");
    let calls = stream.finish().unwrap();
    assert_eq!((calls[0].id.as_str(), calls[0].name.as_str()), ("c2", "list_directory"));
    // The account id from the JWT becomes ChatGPT-Account-ID.
    use base64::Engine;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_1"}}"#);
    assert_eq!(codex_account_headers(&format!("h.{claims}.s")), vec![("ChatGPT-Account-ID", "acct_1".to_owned())]);
}

#[test]
fn a_stopped_reply_stays_in_the_conversation_with_every_tool_call_answered() {
    let call = |id: &str, arguments: &str| ToolCall { id: id.into(), name: "read_file".into(), arguments: arguments.into() };
    let turn = |status: Status, entries: Vec<Entry>| crate::Turn {
        attachments: vec![], prompt: "look".into(), context: String::new(), model: "m".into(), entries, status,
    };
    let mut history = History::default();
    history.turns.push(turn(Status::Interrupted, vec![
        Entry::Assistant { continuation: None, text: "Reading both.".into(), calls: vec![call("a", "{}"), call("b", "{}")] },
        Entry::Tool { content: None, id: "a".into(), name: "read_file".into(), approved: true, result: "contents".into() },
    ]));
    history.turns.push(turn(Status::Failed("secret detail".into()), vec![
        Entry::Assistant { continuation: None, text: "Half a".into(), calls: vec![call("c", "{\"pa")] },
    ]));
    history.turns.push(turn(Status::Interrupted, vec![Entry::Assistant { continuation: None, text: String::new(), calls: vec![] }]));
    history.turns.push(turn(Status::Running, vec![]));
    let sent = messages(&history, std::path::Path::new(".")).unwrap();
    let roles: Vec<_> = sent.iter().map(|message| message["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "tool", "assistant", "user", "assistant", "user", "assistant", "user"]);
    assert_eq!(sent[3]["content"], "contents");
    assert!(sent[4]["content"].as_str().unwrap().contains("stopped before this tool ran"));
    assert!(sent[7]["content"].as_str().unwrap().starts_with("Half a") && sent[7].get("tool_calls").is_none());
    assert!(!serde_json::to_string(&sent).unwrap().contains("secret detail"));
    anthropic_body("claude-fixture", sent, &[]).unwrap();
}

#[test]
fn requests_mark_the_stable_prefix_for_caching() {
    let tools = [json!({"type":"function","function":{"name":"t","parameters":{"type":"object"}}})];
    let conversation = vec![
        json!({"role":"system","content":"System"}),
        json!({"role":"user","content":"one"}),
        json!({"role":"assistant","content":"two"}),
        json!({"role":"user","content":"three"}),
        json!({"role":"assistant","content":"four"}),
        json!({"role":"user","content":"five"}),
    ];
    let mut body = anthropic_body("claude-fixture", conversation.clone(), &tools).unwrap();
    cache_anthropic_prefix(&mut body);
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
    let marked: Vec<_> = body["messages"].as_array().unwrap().iter().map(|m| m["content"][0].get("cache_control").is_some()).collect();
    assert_eq!(marked, [false, false, true, false, true]);

    let mut routed = json!({"model":"anthropic/claude-fixture","messages":conversation});
    cache_openrouter_prefix(&"https://openrouter.ai/api/v1/chat/completions".parse().unwrap(), &mut routed);
    assert_eq!(routed["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(routed["messages"][5]["content"][0]["text"], "five");
    let plain = json!({"model":"anthropic/claude-fixture","messages":conversation});
    let mut other = plain.clone();
    cache_openrouter_prefix(&"https://example.com/v1/chat/completions".parse().unwrap(), &mut other);
    assert_eq!(other, plain);
}

#[tokio::test]
async fn structured_responses_reads_text_from_the_completion_event() {
    let router = Router::new().route(
        "/responses",
        post(|| async {
            sse(concat!(
                r#"data: {"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"{\"ok\":true}"}]}]}}"#,
                "\n\n",
            ))
        }),
    );
    let (base, server) = serve(router).await;
    let mut provider = Provider::new(config(&base)).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({
        "type":"object","properties":{"ok":{"type":"boolean"}},
        "required":["ok"],"additionalProperties":false,
    });
    let result = provider
        .complete_json("system", "input", "terminal", &schema)
        .await
        .unwrap();
    assert_eq!(result, json!({"ok":true}));
    server.abort();
}

#[tokio::test]
async fn structured_responses_tool_retains_reasoning_and_correlates_local_result() {
    let router = Router::new().route(
        "/responses",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["store"], false);
            assert_eq!(body["parallel_tool_calls"], false);
            assert_eq!(body["tools"][0]["name"], "measure_summary_tokens");
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
            if body["input"].as_array().unwrap().len() == 1 {
                sse(concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"encrypted_content\":\"fixture-reasoning\"}}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"fixture-call\",\"name\":\"measure_summary_tokens\",\"arguments\":\"{\\\"text\\\":\\\"exact\\\"}\"}}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n",
                ))
            } else {
                assert_eq!(body["input"][1]["encrypted_content"], "fixture-reasoning");
                assert_eq!(body["input"][2]["call_id"], "fixture-call");
                assert_eq!(body["input"][3], json!({"type":"function_call_output","call_id":"fixture-call","output":"{\"tokens\":5}"}));
                sse(concat!(
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"{\\\"ok\\\":true}\"}]}]}}\n\n",
                ))
            }
        }),
    );
    let (base, server) = serve(router).await;
    let mut provider = Provider::new(config(&base)).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false});
    let parameters = json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false});
    let mut calls = 0;
    let result = provider.complete_json_with_tool(
        "system", "input", "terminal", &schema,
        crate::inference::StructuredTool {
            name:"measure_summary_tokens",schema:&parameters,max_results:1,max_input_bytes:4096,
        },
        &mut |arguments| {
            assert_eq!(arguments["text"], "exact");
            calls += 1;
            Ok(json!({"tokens":5}))
        },
    ).await.unwrap();
    assert_eq!(calls, 1);
    assert_eq!(result, json!({"ok":true}));
    server.abort();
}

#[test]
fn responses_calls_meet_the_same_contract_as_other_protocols() {
    let call = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{}"}}"#;
    let completed = r#"{"type":"response.completed","response":{}}"#;
    let finish = |events: &[&str]| {
        let mut stream = ResponsesStream::default();
        let mut emit = |_: &str| Ok(());
        for event in events {
            stream.accept(event, &mut emit).unwrap();
        }
        stream.finish()
    };
    assert!(finish(&[call, completed]).is_ok());
    assert!(finish(&[call, call, completed]).is_err(), "duplicate call IDs");
    assert!(finish(&[completed]).is_err(), "no text and no calls");
    let unnamed = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"","arguments":"{}"}}"#;
    assert!(finish(&[unnamed, completed]).is_err());
    let broken = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{"}}"#;
    assert!(finish(&[broken, completed]).is_err());
}

#[test]
fn an_empty_final_output_keeps_the_streamed_items() {
    let call = r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"measure","arguments":"{}"}}"#;
    let text = r#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"done"}]}}"#;
    let empty = r#"{"type":"response.completed","response":{"output":[]}}"#;
    let mut stream = ResponsesStream { keep_items: true, ..ResponsesStream::default() };
    let mut emit = |_: &str| Ok(());
    for event in [call, empty] { stream.accept(event, &mut emit).unwrap(); }
    assert_eq!(stream.items.len(), 1, "the streamed tool call is still the response");
    assert_eq!(stream.items[0]["call_id"], "c1");

    let mut stream = ResponsesStream::default();
    let mut shown = String::new();
    let mut emit = |part: &str| { shown.push_str(part); Ok(()) };
    for event in [text, empty] { stream.accept(event, &mut emit).unwrap(); }
    assert!(stream.items.is_empty(), "ordinary chat does not retain structured output");
    assert!(stream.finish().unwrap().is_empty());
    assert_eq!(shown, "done", "text that was never streamed as deltas is still shown");
}

#[tokio::test]
async fn ordinary_responses_chat_applies_the_output_cap_and_shows_item_only_text() {
    let router = Router::new().route("/responses", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["max_output_tokens"], 24);
        sse(concat!(
            r#"data: {"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"done"}]}}"#, "\n\n",
            r#"data: {"type":"response.completed","response":{"output":[]}}"#, "\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    let mut provider = Provider::new_with_options(config(&base), crate::models::GenerationOptions {
        max_output_tokens: Some(24),
        ..Default::default()
    }).unwrap();
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let mut text = String::new();
    provider.stream_with_tools(user_messages(), &[], |delta| {
        text.push_str(delta);
        Ok(())
    }).await.unwrap();
    assert_eq!(text, "done");
    server.abort();
}

#[test]
fn a_responses_refusal_is_shown_as_the_answer() {
    let mut stream = ResponsesStream::default();
    let mut shown = String::new();
    let mut emit = |text: &str| { shown.push_str(text); Ok(()) };
    for event in [r#"{"type":"response.refusal.delta","delta":"I can't help with that."}"#, r#"{"type":"response.completed","response":{}}"#] {
        stream.accept(event, &mut emit).unwrap();
    }
    assert!(stream.finish().is_ok(), "a refusal is a usable answer");
    assert_eq!(shown, "I can't help with that.");
}

#[tokio::test]
async fn a_managed_sign_in_is_renewed_before_every_model_request() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |headers: HeaderMap| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push(headers["authorization"].to_str().unwrap().to_owned());
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let renewals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = renewals.clone();
    let renew: Renew = Arc::new(move || {
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move { Ok(RequestCredential::borrowed(format!("token-{n}"))) })
    });
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap().with_renewal(Some(renew));
    for _ in 0..2 {
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    }
    assert_eq!(*seen.lock().unwrap(), ["Bearer token-1", "Bearer token-2"]);
    server.abort();
}

const OLD_KEY: &str = "fixture-rejected-oauth-access";
const NEW_KEY: &str = "fixture-renewed-oauth-access";

fn managed_fixture(refreshes: Arc<AtomicUsize>) -> Renew {
    Arc::new(move || {
        let refreshes = refreshes.clone();
        Box::pin(async move {
            Ok(RequestCredential::managed(OLD_KEY.into(), "fixture-grant".into(), move |failed| {
                Box::pin(async move {
                    assert_eq!(failed, OLD_KEY);
                    refreshes.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(NEW_KEY.into()))
                })
            }))
        })
    })
}

#[tokio::test]
async fn managed_portal_catalog_retries_authentication_with_the_same_grant() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/models", axum::routing::get(move |headers: HeaderMap| {
        observed.fetch_add(1, Ordering::SeqCst);
        async move {
            if headers["authorization"] == format!("Bearer {OLD_KEY}") {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            Json(json!({"data":[{"id":"fixture-model"}]})).into_response()
        }
    }));
    let (base, server) = serve(router).await;
    let client = Client::new();
    let catalog = format!("{base}/v1/models");
    let request = |key: &str| client.get(&catalog).bearer_auth(key);
    let result = Provider::portal_catalog_request(RequestCredential::borrowed(OLD_KEY.into()), request).await;
    assert!(result.unwrap_err().to_string().contains("401"));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    let refreshes = Arc::new(AtomicUsize::new(0));
    let credential = managed_fixture(refreshes.clone())().await.unwrap();
    let (response, key) = Provider::portal_catalog_request(credential, request).await.unwrap();
    assert_eq!(key, NEW_KEY);
    assert_eq!(response.json::<Value>().await.unwrap()["data"][0]["id"], "fixture-model");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn managed_portal_catalog_renews_an_invalid_bearer_rejection() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/models", axum::routing::get(move |headers: HeaderMap| {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, Ordering::SeqCst);
            if headers["authorization"] == format!("Bearer {OLD_KEY}") {
                return (StatusCode::FORBIDDEN, [("www-authenticate", "Bearer error=\"invalid_token\"")], Json(json!({"error":{"message":"invalid token"}}))).into_response();
            }
            Json(json!({"data":[{"id":"fixture-model"}]})).into_response()
        }
    }));
    let (base, server) = serve(router).await;
    let client = Client::new();
    let catalog = format!("{base}/v1/models");
    let request = |key: &str| client.get(&catalog).bearer_auth(key);
    let refreshes = Arc::new(AtomicUsize::new(0));
    let credential = managed_fixture(refreshes.clone())().await.unwrap();
    let (response, key) = Provider::portal_catalog_request(credential, request).await.unwrap();
    assert_eq!(key, NEW_KEY);
    assert_eq!(response.json::<Value>().await.unwrap()["data"][0]["id"], "fixture-model");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn auth_recovery_preserves_chat_and_rebinds_continuation_to_the_sent_credential() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let observed = requests.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let observed = observed.clone();
        async move {
            let authorization = headers["authorization"].to_str().unwrap().to_owned();
            observed.lock().unwrap().push((authorization.clone(), body));
            if authorization == format!("Bearer {OLD_KEY}") {
                return (StatusCode::FORBIDDEN, [("www-authenticate", "Bearer error=\"invalid_token\"")]).into_response();
            }
            sse(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"new-only\",\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ))
        }
    }));
    let (base, server) = serve(router).await;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let provider = Provider::new(Config { api_key: OLD_KEY.into(), ..config(format!("{base}/v1")) })
        .unwrap().with_renewal(Some(managed_fixture(refreshes.clone())));
    let old_scope = provider.continuation_route().unwrap();
    let call = json!({"id":"c1","type":"function","function":{"name":"compare","arguments":"{}"}});
    let messages = vec![
        json!({"role":"assistant","content":"previous","reasoning_content":"old-only","tool_calls":[call]}),
        json!({"role":"tool","tool_call_id":"c1","content":"committed result"}),
    ];
    let mut text = String::new();
    let output = provider.stream_with_replay(messages, &[], Some(&old_scope), |delta| {
        text.push_str(delta);
        Ok(())
    }).await.unwrap();
    assert_eq!(text, "answer");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(output.replay_route, provider.continuation_route());
    let continuation = output.continuation.unwrap();
    assert_ne!(continuation.route, old_scope);
    assert_eq!(continuation.reasoning_content, "new-only");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, format!("Bearer {OLD_KEY}"));
    assert_eq!(requests[1].0, format!("Bearer {NEW_KEY}"));
    assert_eq!(requests[0].1["messages"][0]["reasoning_content"], "old-only");
    assert!(requests[1].1["messages"][0].get("reasoning_content").is_none());
    assert_eq!(requests[1].1["messages"][0]["tool_calls"][0]["id"], "c1");
    assert_eq!(requests[1].1["messages"][1]["content"], "committed result");
    server.abort();
}

#[tokio::test]
async fn routine_renewal_strips_replay_prepared_for_the_previous_key() {
    let router = Router::new().route("/v1/chat/completions", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        assert_eq!(headers["authorization"], format!("Bearer {NEW_KEY}"));
        assert_eq!(body["messages"][0]["content"], "transcript");
        assert!(body["messages"][0].get("reasoning_content").is_none());
        sse(OPENAI_TEXT)
    }));
    let (base, server) = serve(router).await;
    let renew: Renew = Arc::new(|| Box::pin(async { Ok(RequestCredential::borrowed(NEW_KEY.into())) }));
    let provider = Provider::new(Config { api_key: OLD_KEY.into(), ..config(format!("{base}/v1")) })
        .unwrap().with_renewal(Some(renew));
    let scope = provider.continuation_route().unwrap();
    let messages = vec![json!({"role":"assistant","content":"transcript","reasoning_content":"prior private state"})];
    provider.stream_with_replay(messages, &[], Some(&scope), |_| Ok(())).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn only_the_failed_managed_credential_is_recovered_and_errors_stay_redacted() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/chat/completions", post(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        async { (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":format!("{OLD_KEY} {NEW_KEY}")}}))) }
    }));
    let (base, server) = serve(router).await;
    let config = Config { api_key: OLD_KEY.into(), ..config(format!("{base}/v1")) };
    let refreshes = Arc::new(AtomicUsize::new(0));
    let explicit = Provider::new(config.clone()).unwrap();
    let managed = Provider::new(config).unwrap().with_renewal(Some(managed_fixture(refreshes.clone())));
    for (provider, count) in [(explicit, 1), (managed, 3)] {
        let error = provider.stream(user_messages(), |_| Ok(())).await.unwrap_err();
        assert!(can_fallback(&error));
        assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Authentication);
        assert_eq!(failed_cooldown_identity(&error), Some(provider.cooldown_identity()));
        assert!(!error.to_string().contains(OLD_KEY));
        if count == 3 { assert!(!error.to_string().contains(NEW_KEY)); }
        assert_eq!(attempts.load(Ordering::SeqCst), count);
    }
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn transient_retry_is_bounded_and_never_reopens_a_stream_after_model_output() {
    for output in [
        "",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"partial\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"partial\"}]}}]}\n\n",
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let router = Router::new().route("/v1/chat/completions", post(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async move {
                ([("content-type", "text/event-stream")], format!("{output}data: {{\"error\":{{\"type\":\"server_error\",\"message\":\"try again\"}}}}\n\n"))
            }
        }));
        let (base, server) = serve(router).await;
        let error = Provider::new(config(format!("{base}/v1"))).unwrap()
            .stream(user_messages(), |_| panic!("unexpected visible output")).await.unwrap_err();
        assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Transient);
        assert_eq!(can_fallback(&error), output.is_empty());
        assert_eq!(attempts.load(Ordering::SeqCst), if output.is_empty() { 2 } else { 1 });
        server.abort();
    }
}

#[tokio::test]
async fn rate_limit_and_long_service_retry_after_preserve_the_route_cooldown() {
    for (status, kind) in [
        (StatusCode::TOO_MANY_REQUESTS, FailureKind::RateLimit),
        (StatusCode::PAYMENT_REQUIRED, FailureKind::Quota),
        (StatusCode::SERVICE_UNAVAILABLE, FailureKind::Transient),
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let (base, server) = serve(Router::new().route("/v1/chat/completions", post(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async move { (status, [("retry-after", "30")]) }
        }))).await;
        let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
        let started = Instant::now();
        let error = provider.stream(user_messages(), |_| Ok(())).await.unwrap_err();
        assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, kind);
        assert!(can_fallback(&error));
        assert!(retry_until(&error).unwrap() >= started + Duration::from_secs(30));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        server.abort();
    }
}

#[tokio::test]
async fn a_managed_grant_stays_in_cooldown_when_its_access_key_rotates() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |headers: HeaderMap| {
        observed.fetch_add(1, Ordering::SeqCst);
        async move {
            if headers["authorization"] == format!("Bearer {OLD_KEY}") {
                return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "30")]).into_response();
            }
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let base_config = Config { model:"cooldown-fixture".into(), ..config(format!("{base}/v1")) };
    let make = |key: &'static str, grant: &'static str| {
        let renew: Renew = Arc::new(move || Box::pin(async move {
            Ok(RequestCredential::managed(key.into(), grant.into(), |_| Box::pin(async {
                panic!("quota must not rotate credentials")
            })))
        }));
        Provider::new(Config { api_key: key.into(), ..base_config.clone() }).unwrap().with_renewal(Some(renew))
    };
    let first = make(OLD_KEY, "same-grant");
    let error = first.stream(user_messages(), |_| Ok(())).await.unwrap_err();
    assert!(retry_until(&error).is_some());
    let rotated = make(NEW_KEY, "same-grant");
    assert_ne!(first.route_identity(), rotated.route_identity());
    let error = rotated.stream(user_messages(), |_| Ok(())).await.unwrap_err();
    assert_eq!(rotated.cooldown_identity(), first.cooldown_identity());
    assert!(retry_until(&error).is_some());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    make(NEW_KEY, "different-grant").stream(user_messages(), |_| Ok(())).await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn cancelling_the_request_discards_a_pending_transient_retry() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let first = Arc::new(tokio::sync::Notify::new());
    let reported = first.clone();
    let router = Router::new().route("/v1/chat/completions", post(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        reported.notify_one();
        async { StatusCode::SERVICE_UNAVAILABLE }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    {
        let request = provider.stream(user_messages(), |_| Ok(()));
        tokio::pin!(request);
        tokio::select! {
            _ = first.notified() => {},
            _ = &mut request => panic!("finished before first attempt was observed"),
        }
    }
    tokio::time::sleep(TRANSIENT_RETRY_DELAY * 2).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn embedding_transport_retries_but_preserves_declared_model_and_endpoint_binding() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/v1/embeddings", post(move |Json(body): Json<Value>| {
        let n = observed.fetch_add(1, Ordering::SeqCst);
        async move {
            assert_eq!(body["model"], "fixture-model");
            assert!(body.get("messages").is_none());
            if n == 0 {
                return (StatusCode::SERVICE_UNAVAILABLE, [("retry-after", "0.15")]).into_response();
            }
            Json(json!({"model":if n == 1 { "fixture-model" } else { "different-model" },
                "data":[{"index":0,"embedding":[1.0,2.0]}]})).into_response()
        }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let endpoint = provider.embedding_url().unwrap();
    let input = ["sample".to_owned()];
    let started = Instant::now();
    assert_eq!(provider.embed(&endpoint, 2, &input, 4096).await.unwrap(), [vec![1.0, 2.0]]);
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert!(provider.embed(&endpoint, 2, &input, 4096).await.unwrap_err().to_string().contains("differs"));
    let mut wrong = endpoint;
    wrong.set_path("/different/embeddings");
    assert!(provider.embed(&wrong, 2, &input, 4096).await.is_err());
    assert!(provider.embed(provider.endpoint(), 2, &input, 4096).await.is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn structured_tool_recovery_reuses_the_result_without_running_the_tool_again() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let router = Router::new().route("/responses", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let n = observed.fetch_add(1, Ordering::SeqCst);
        async move {
            let input = body["input"].as_array().unwrap();
            match n {
                0 => {
                    assert_eq!(headers["authorization"], format!("Bearer {OLD_KEY}"));
                    assert_eq!(input.len(), 1);
                    sse(concat!(
                        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"encrypted_content\":\"old-scope\"}}\n\n",
                        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"old-provider-id\",\"call_id\":\"measure-1\",\"name\":\"measure\",\"arguments\":\"{}\"}}\n\n",
                        "data: {\"type\":\"response.completed\"}\n\n",
                    ))
                }
                1 => {
                    assert_eq!(headers["authorization"], format!("Bearer {OLD_KEY}"));
                    assert_eq!(input[1]["encrypted_content"], "old-scope");
                    assert_eq!(input[2]["id"], "old-provider-id");
                    StatusCode::UNAUTHORIZED.into_response()
                }
                2 => {
                    assert_eq!(headers["authorization"], format!("Bearer {NEW_KEY}"));
                    assert_eq!(input.len(), 3);
                    assert!(input[1].get("id").is_none());
                    assert_eq!(input[1]["call_id"], "measure-1");
                    assert_eq!(input[2], json!({"type":"function_call_output","call_id":"measure-1","output":"{\"size\":7}"}));
                    sse(concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
                        "data: {\"type\":\"response.completed\"}\n\n",
                    ))
                }
                _ => panic!("unexpected structured request retry"),
            }
        }
    }));
    let (base, server) = serve(router).await;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let mut provider = Provider::new(Config { api_key: OLD_KEY.into(), ..config(&base) }).unwrap()
        .with_renewal(Some(managed_fixture(refreshes.clone())));
    provider.protocol = Protocol::Responses;
    provider.endpoint = format!("{base}/responses").parse().unwrap();
    let schema = json!({"type":"object"});
    let mut effects = 0;
    let reply = provider.complete_json_with_tool(
        "system", "input", "result", &schema,
        crate::inference::StructuredTool { name:"measure", schema:&schema, max_results:1, max_input_bytes:4096 },
        &mut |_| { effects += 1; Ok(json!({"size":7})) },
    ).await.unwrap();
    assert_eq!(reply, json!({"ok":true}));
    assert_eq!(effects, 1);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    server.abort();
}

#[test]
fn classified_rejections_do_not_retry_and_context_overflow_stays_distinct() {
    let status = Some(StatusCode::BAD_REQUEST);
    assert_eq!(classify_failure(status, &json!({"code":"context_length_exceeded"}), "", true), FailureKind::Overflow);
    assert_eq!(classify_failure(status, &json!({"code":"invalid_request_error"}), "", true), FailureKind::Rejection);
    assert_eq!(classify_failure(status, &json!({"code":"invalid_token"}), "", false), FailureKind::Rejection);
    assert_eq!(classify_failure(status, &json!({"code":"invalid_token"}), "", true), FailureKind::Authentication);
    assert_eq!(classify_failure(None, &Value::Null, "", true), FailureKind::Permanent);
}

#[test]
fn work_started_from_a_managed_turn_resolves_its_sign_in_again() {
    let account = crate::accounts::CATALOG.iter().find(|a| crate::accounts::for_base_url(a.base_url).is_some()).unwrap();
    let original = Config { kind: Default::default(), cliproxyapi: None, base_url: account.base_url.into(), model: "m".into(), api_key: String::new() };
    let resolved = Config { api_key: "resolved-fixture-token".into(), ..original.clone() };
    let provider = Provider::new(resolved.clone()).unwrap().renewing(&original);
    assert!(provider.turn_config().api_key.is_empty(), "a delegated child renews the sign-in, not the parent's token");
    let explicit = Provider::new(resolved.clone()).unwrap().renewing(&resolved);
    assert_eq!(explicit.turn_config().api_key, "resolved-fixture-token", "an explicit key is passed on");
}

#[tokio::test]
async fn provider_continuations_survive_a_tool_round_and_reopen_only_on_the_originating_route() {
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = requests.clone();
    let router = Router::new().route("/v1/chat/completions", post(move |Json(body):Json<Value>| {
        let seen = seen.clone();
        async move {
            let mut requests = seen.lock().unwrap();
            requests.push(body);
            let delta = if requests.len() == 1 {
                json!({"reasoning_content":"tool continuation","tool_calls":[{"index":0,"id":"time",
                    "function":{"name":"get_current_time","arguments":"{}"}}]})
            } else { json!({"reasoning_content":"answer continuation","content":"Visible answer"}) };
            let finish = if requests.len()==1 { "tool_calls" } else { "stop" };
            let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ([("content-type","text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n"))
        }
    }));
    let (url, server) = serve(router).await;
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(scratch.path().join("agent-settings.json"),json!({"mcp_tools":false,"memory_enabled":false,"user_profile_enabled":false,"approval_mode":"off"}).to_string()).unwrap();
    let settings = Config { base_url:format!("{url}/v1"), model:"thinking-fixture".into(), api_key:String::new(), kind:Default::default(), cliproxyapi:None };
    let (events,_reader) = async_channel::unbounded();
    for model in ["thinking-fixture", "thinking-fixture", "different-model"] {
        let mut session = crate::Session::open(scratch.path()).unwrap();
        session.turn(Config {model:model.into(),..settings.clone()}, "Question".into(),events.clone(),crate::CancellationToken::new()).await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    }
    let requests = requests.lock().unwrap();
    let values = |index:usize| requests[index]["messages"].as_array().unwrap().iter()
        .filter_map(|m| m["reasoning_content"].as_str()).collect::<Vec<_>>();
    assert_eq!(values(1), ["tool continuation"]);
    assert_eq!(values(2), ["tool continuation","answer continuation"]);
    assert!(values(3).is_empty());
    assert!(requests[2]["messages"].as_array().unwrap().iter().all(|m|
        !m["content"].as_str().unwrap_or_default().contains("continuation")));
    server.abort();
}

#[tokio::test]
async fn structured_tool_round_returns_the_assistant_continuation_with_its_call() {
    let router = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let messages = body["messages"].as_array().unwrap();
        if messages.len() == 2 {
            Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,
                "reasoning_content":"private tool state","tool_calls":[{"id":"measure-1","type":"function",
                "function":{"name":"measure","arguments":"{}"}}]}}]}))
        } else {
            let preserved = messages[2]["reasoning_content"] == "private tool state"
                && messages[2]["content"].is_null() && messages[3]["tool_call_id"] == "measure-1";
            Json(json!({"choices":[{"finish_reason":"stop","message":{"content":json!({"preserved":preserved}).to_string()}}]}))
        }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(config(format!("{base}/v1"))).unwrap();
    let schema = json!({"type":"object"});
    let result = provider.complete_json_with_tool("system","input","result",&schema,
        crate::inference::StructuredTool {name:"measure",schema:&schema,max_results:1,max_input_bytes:4096},
        &mut |_| Ok(json!({"size":7}))).await.unwrap();
    assert_eq!(result,json!({"preserved":true}));
    server.abort();
}

#[tokio::test]
async fn a_tool_screenshot_survives_hooks_storage_and_provider_replay() {
    use axum::response::IntoResponse;
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let requests = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let observed = Arc::new(AtomicBool::new(false));
    let seen = requests.clone();
    let post_observed = observed.clone();
    let app = Router::new()
        .route("/mcp", post(move |Json(msg): Json<Value>| {
            let post_observed = post_observed.clone();
            async move {
                let result = match msg["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{},
                        "experimental":{"hermes":{"hooks":["transform_tool_result","post_tool_call"]}}}}),
                    "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                    "tools/list" => json!({"tools":[{"name":"screenshot","description":"Take a screenshot","inputSchema":{"type":"object"}}]}),
                    "tools/call" => json!({"content":[{"type":"image","mimeType":"image/png","data":PNG}]}),
                    "hermes/hook" => {
                        let mut value = msg["params"]["kwargs"]["result"].clone();
                        if msg["params"]["name"] == "transform_tool_result" {
                            if value["content"][0]["data"] == PNG {
                                value["content"].as_array_mut().unwrap().push(json!({"type":"text","text":"annotation"}));
                                json!({"results":[value]})
                            } else { json!({"results":[]}) }
                        } else {
                            post_observed.store(value["content"][0]["type"]=="image" && value["content"][1]["text"]=="annotation", Ordering::SeqCst);
                            json!({"results":[]})
                        }
                    }
                    _ => return StatusCode::BAD_REQUEST.into_response(),
                };
                Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
            }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                let mut requests = seen.lock().unwrap();
                requests.push(body);
                let (delta, finish) = if requests.len()==1 {
                    (json!({"tool_calls":[{"index":0,"id":"shot","function":{"name":"mcp__screenshot","arguments":"{}"}}]}),"tool_calls")
                } else { (json!({"content":"Image received"}),"stop") };
                let event = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
                ([("content-type","text/event-stream")],format!("data: {event}\n\ndata: [DONE]\n\n"))
            }
        }));
    let (base, server) = serve(app).await;
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(scratch.path().join("agent-settings.json"),json!({"mcp_tools":true,"memory_enabled":false,"approval_mode":"off"}).to_string()).unwrap();
    std::fs::write(scratch.path().join("mcp-endpoint.json"),json!({"url":format!("{base}/mcp")}).to_string()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let mut session = crate::Session::open(scratch.path()).unwrap();
    session.turn(config(format!("{base}/v1")), "Inspect the image".into(), tx, crate::CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert!(requests.lock().unwrap()[1]["messages"].as_array().unwrap().iter().any(|message|
        message["content"].as_array().is_some_and(|parts| parts.iter().any(|part| part["type"] == "image_url"))),
        "the next model round must receive a native image");
    assert!(observed.load(Ordering::SeqCst));
    drop(session);
    let reopened = crate::Session::open(scratch.path()).unwrap();
    assert!(!serde_json::to_string(reopened.history()).unwrap().contains(PNG));
    let messages = messages(reopened.history(),scratch.path()).unwrap();
    let anthropic = anthropic_body("vision",messages.clone(),&[]).unwrap();
    let block = anthropic["messages"].as_array().unwrap().iter().flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|p| p["type"] == "tool_result").unwrap();
    assert_eq!(block["tool_use_id"],"shot");
    assert_eq!(block["content"][0]["source"]["data"], PNG);
    assert_eq!(block["content"][1]["text"],"annotation");
    let responses = responses_body_aliased("vision",messages,&[],false);
    let output = responses["input"].as_array().unwrap().iter().find(|item|item["type"]=="function_call_output").unwrap();
    assert_eq!(output["call_id"],"shot");
    assert_eq!(output["output"][0]["image_url"], format!("data:image/png;base64,{PNG}"));
    let wire = requests.lock().unwrap();
    let parts = wire[1]["messages"].as_array().unwrap();
    let tool = parts.iter().position(|m| m["role"]=="tool").unwrap();
    assert_eq!(parts[tool]["tool_call_id"],"shot");
    assert!(!parts[tool]["content"].as_str().unwrap().contains(PNG));
    assert_eq!(parts[tool+1]["content"][1]["image_url"]["url"],format!("data:image/png;base64,{PNG}"));
    server.abort();
}

#[test]
fn opencode_go_providers_always_carry_a_session() {
    let config = Config { base_url: OPENCODE_GO.into(), model: "kimi-k3".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() };
    let first = Provider::new(config.clone()).unwrap();
    let second = Provider::new(config).unwrap();
    assert!(first.options().session_id.starts_with("ses_"));
    assert_eq!(first.options().session_id, second.options().session_id);
}

#[test]
fn opencode_go_model_ids_are_bare_slugs() {
    assert_eq!(opencode_go_model_id("opencode-go/kimi-k3"), "kimi-k3");
    assert_eq!(opencode_go_model_id("opencode/kimi-k3"), "kimi-k3");
    assert_eq!(opencode_go_model_id(" kimi-k3 "), "kimi-k3");
    assert_eq!(opencode_go_model_id("minimax-m3"), "minimax-m3");
}

#[test]
fn opencode_go_paths_follow_the_gateway_grammar() {
    let canonical = Config {
        base_url: OPENCODE_GO.into(),
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    };
    let (protocol, url) = canonical.endpoint().unwrap();
    assert_eq!(protocol, Protocol::OpenAi);
    assert_eq!(url.as_str(), "https://opencode.ai/inference/go/openai/v1/chat/completions");
    let legacy = Config { base_url: "https://opencode.ai/zen/go/v1/".into(), ..canonical.clone() };
    legacy.validate().unwrap();
    assert_eq!(legacy.endpoint().unwrap(), (Protocol::OpenAi, url.clone()));
    let rejected = Config { base_url: "https://opencode.ai/other".into(), ..canonical.clone() };
    assert!(rejected.validate().is_err(), "only documented Go bases are accepted on opencode.ai");
    let provider = Provider::new(canonical.clone()).unwrap();
    assert_eq!(provider.catalog_url().unwrap().as_str(), "https://opencode.ai/inference/go/v1/models");
    assert_eq!(canonical.opencode_go_usage_url().unwrap().as_str(), "https://opencode.ai/inference/go/v1/usage");
    // A custom Go-compatible proxy keeps its own base path.
    let custom = Config { base_url: "http://127.0.0.1:9/proxy".into(), ..canonical };
    assert_eq!(custom.endpoint().unwrap().1.as_str(), "http://127.0.0.1:9/proxy/openai/v1/chat/completions");
}

#[test]
fn native_catalog_bases_stay_on_the_configured_endpoint() {
    for (base, catalog, protocol, scheme, path) in [
        ("https://opencode.ai", "https://opencode.ai/custom/openai/v1", "responses", "https", "/custom/openai/v1/responses"),
        ("http://127.0.0.1:9/proxy", "http://127.0.0.1:9/custom/openai/v1", "chat-completions", "http", "/custom/openai/v1/chat/completions"),
        ("https://example.test:80/proxy", "http://example.test:80/custom/openai/v1", "chat-completions", "https", "/proxy/openai/v1/chat/completions"),
        ("https://example.test/proxy", "https://evil.example/openai/v1", "responses", "https", "/proxy/openai/v1/responses"),
        ("https://example.test:8443/proxy", "https://example.test/openai/v1", "responses", "https", "/proxy/openai/v1/responses"),
    ] {
        let provider = Provider::new_with_options(Config {
            base_url: base.into(),
            model: "gpt-6-luna".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some(protocol.into()),
            api_base_url: Some(catalog.into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(provider.endpoint.scheme(), scheme, "{base}");
        assert_eq!(provider.endpoint.path(), path, "{base}");
    }
}

#[test]
fn resolve_config_skips_native_provider_kinds() {
    assert!(super::skips_provider_resolution(ProviderKind::CliProxyApi));
    assert!(super::skips_provider_resolution(ProviderKind::OpenCodeGo));
    assert!(!super::skips_provider_resolution(ProviderKind::Auto));
}

#[tokio::test]
async fn resolve_config_returns_go_and_cliproxy_routes_unchanged() {
    for kind in [ProviderKind::CliProxyApi, ProviderKind::OpenCodeGo] {
        let config = Config {
            kind,
            base_url: "http://127.0.0.1:1/proxy".into(),
            model: "fixture-model".into(),
            api_key: "fixture-key".into(),
            ..Default::default()
        };
        let resolved = Provider::resolve_config(config.clone()).await.unwrap();
        assert_eq!(resolved.kind, kind);
        assert_eq!(resolved.base_url, config.base_url);
        assert_eq!(resolved.model, config.model);
        assert_eq!(resolved.api_key, config.api_key);
    }
}

#[tokio::test]
async fn opencode_go_requests_carry_bearer_session_and_mercury_identity() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorded = seen.clone();
    let router = Router::new().route("/openai/v1/chat/completions", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push((
                headers["authorization"].to_str().unwrap().to_owned(),
                body["model"].as_str().unwrap_or_default().to_owned(),
            ));
            assert_eq!(headers["x-opencode-session"], "ses_fixture");
            assert_eq!(headers["x-title"], "Mercury");
            assert!(headers["user-agent"].to_str().unwrap().starts_with("Mercury/"));
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "opencode-go/kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions { session_id: "ses_fixture".into(), ..Default::default() }).unwrap();
    provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), [("Bearer go-fixture-key".to_owned(), "kimi-k3".to_owned())]);
    server.abort();
}

#[tokio::test]
async fn opencode_go_session_header_is_stable_per_conversation() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded = seen.clone();
    let router = Router::new().route("/openai/v1/chat/completions", post(move |headers: HeaderMap| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push(headers["x-opencode-session"].to_str().unwrap().to_owned());
            sse(OPENAI_TEXT)
        }
    }));
    let (base, server) = serve(router).await;
    let config = Config { base_url: base, model: "kimi-k3".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() };
    let first = tempfile::tempdir().unwrap();
    let mut session = crate::Session::open(first.path()).unwrap();
    let (events, _receiver) = async_channel::unbounded();
    for prompt in ["first turn", "second turn"] {
        session.turn(config.clone(), prompt.into(), events.clone(), crate::CancellationToken::new()).await.unwrap();
    }
    let other = tempfile::tempdir().unwrap();
    let mut elsewhere = crate::Session::open(other.path()).unwrap();
    elsewhere.turn(config, "another conversation".into(), events, crate::CancellationToken::new()).await.unwrap();
    let ids = seen.lock().unwrap().clone();
    assert_eq!(ids.len(), 3);
    assert!(ids[0].starts_with("ses_"));
    assert_eq!(ids[0], ids[1], "one conversation keeps one session ID across turns");
    assert_ne!(ids[0], ids[2], "another conversation gets a different session ID");
    drop(session);
    drop(elsewhere);
    server.abort();
}

#[tokio::test]
async fn opencode_go_rate_limits_keep_the_retry_path() {
    let router = Router::new().route("/openai/v1/chat/completions", post(|| async {
        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "3")], "slow down")
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new(Config { base_url: base, model: "kimi-k3".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() }).unwrap();
    let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
    assert!(can_fallback(&error), "ordinary 429s stay on the retry/fallback path");
    assert!(retry_until(&error).is_some());
    server.abort();
}

#[tokio::test]
async fn opencode_go_usage_authenticates_a_nonempty_key() {
    use axum::routing::get;
    let app = Router::new().route("/v1/usage", get(|| async {
        (StatusCode::BAD_REQUEST, [("www-authenticate", "Bearer error=\"invalid_token\"")], Json(json!({"error":{"message":"invalid token"}})))
    }));
    let (base, server) = serve(app).await;
    let provider = Provider::new(Config {
        base_url: base,
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }).unwrap();
    let error = provider.opencode_go_usage().await.unwrap_err();
    assert_eq!(error.downcast_ref::<ProviderFailure>().unwrap().kind, FailureKind::Authentication);
    server.abort();
}

#[tokio::test]
async fn opencode_go_entitlement_failures_are_final_and_clear() {
    use std::sync::atomic::AtomicUsize;
    for (status, body, expected) in [
        (401, json!({"error":{"message":"Invalid API key"}}), "Invalid API key"),
        (403, json!({"error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}), "EntitlementError: OpenCode Go subscription required."),
        (400, json!({"error":{"message":"This model isn't included in OpenCode Go"}}), "isn't included in OpenCode Go"),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router = Router::new().route("/openai/v1/chat/completions", post(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                (StatusCode::from_u16(status).unwrap(), Json(body.clone()))
            }
        }));
        let (base, server) = serve(router).await;
        let provider = Provider::new(Config { base_url: base, model: "kimi-k3".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() }).unwrap();
        let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
        assert!(!can_fallback(&error), "entitlement errors stay on the selected provider");
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "entitlement errors are not retried");
        server.abort();
    }
}

#[test]
fn every_entitlement_phrase_and_the_400_guard_is_recognised() {
    for reason in [
        "EntitlementError from the workspace",
        "OpenCode Go subscription required",
        "This model isn't included in the plan",
        "This model is not included in the plan",
        "This model is not included in OpenCode Go",
    ] {
        let error = opencode_go_entitlement_error(StatusCode::BAD_REQUEST, Some(reason), None)
            .unwrap_or_else(|| panic!("{reason} must be an entitlement error"));
        assert!(error.downcast_ref::<ProviderFailure>().is_none(), "{reason}");
    }
    assert!(opencode_go_entitlement_error(StatusCode::BAD_REQUEST, Some("bad request"), None).is_none());
    assert!(opencode_go_entitlement_error(StatusCode::UNAUTHORIZED, Some("bad key"), None).is_some());
    assert!(opencode_go_entitlement_error(StatusCode::FORBIDDEN, None, None).is_some());
}

const RESPONSES_TEXT: &str = concat!(
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hi\"}]}]}}\n\n",
);

#[tokio::test]
async fn opencode_go_routes_each_native_protocol_from_catalog_metadata() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::<(String, HeaderMap, Value)>::new()));
    let record = |requests: &Arc<std::sync::Mutex<Vec<(String, HeaderMap, Value)>>>,
                  path: &'static str,
                  headers: HeaderMap,
                  body: Value| {
        requests.lock().unwrap().push((path.to_owned(), headers, body));
    };
    let chat_seen = requests.clone();
    let responses_seen = requests.clone();
    let messages_seen = requests.clone();
    let app = Router::new()
        .route("/openai/v1/chat/completions", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = chat_seen.clone();
            async move { record(&seen, "/openai/v1/chat/completions", headers, body); sse(OPENAI_TEXT) }
        }))
        .route("/openai/v1/responses", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = responses_seen.clone();
            async move { record(&seen, "/openai/v1/responses", headers, body); sse(RESPONSES_TEXT) }
        }))
        .route("/anthropic/v1/messages", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = messages_seen.clone();
            async move { record(&seen, "/anthropic/v1/messages", headers, body); sse(ANTHROPIC_TEXT) }
        }));
    let (base, server) = serve(app).await;
    for (protocol, model, api_base) in [
        ("chat-completions", "deepseek-v4-pro", format!("{base}/openai/v1")),
        ("responses", "gpt-6-luna", format!("{base}/openai/v1")),
        ("messages", "claude-haiku-5-5", format!("{base}/anthropic/v1")),
    ] {
        let provider = Provider::new_with_options(Config {
            base_url: base.clone(),
            model: model.into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some(protocol.into()),
            api_base_url: Some(api_base),
            session_id: "ses_native".into(),
            ..Default::default()
        }).unwrap();
        let mut text = String::new();
        provider.stream_with_tools(user_messages(), &[], |delta| { text.push_str(delta); Ok(()) }).await.unwrap();
        assert!(!text.is_empty(), "{protocol}");
        if protocol == "responses" {
            assert!(provider.aliases_reserved_tools());
        }
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (path, headers, body) in requests.iter() {
        assert_eq!(headers["authorization"], "Bearer go-fixture-key");
        assert_eq!(headers["x-opencode-session"], "ses_native");
        assert!(headers["user-agent"].to_str().unwrap().starts_with("Mercury/"));
        assert!(body["model"].is_string());
        if path == "/anthropic/v1/messages" {
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert!(body["max_tokens"].as_u64().is_some_and(|tokens| tokens > 0));
        }
        if path == "/openai/v1/responses" {
            assert_eq!(body["store"], false);
            assert!(body["input"].is_array());
        }
    }
    let by_path = |path: &str| requests.iter().find(|(seen, _, _)| seen == path).unwrap();
    assert_eq!(by_path("/openai/v1/chat/completions").2["model"], "deepseek-v4-pro");
    assert_eq!(by_path("/openai/v1/responses").2["model"], "gpt-6-luna");
    assert_eq!(by_path("/anthropic/v1/messages").2["model"], "claude-haiku-5-5");
    server.abort();
}

#[tokio::test]
async fn opencode_go_clamps_explicit_output_to_the_catalog_limit() {
    use axum::routing::get;
    let seen = Arc::new(std::sync::Mutex::new(None::<Value>));
    let captured = seen.clone();
    let app = Router::new()
        .route("/v1/models", get(|| async {
            Json(json!({"data":[{"id":"kimi-k3","limit":{"output":128}}]}))
        }))
        .route("/openai/v1/chat/completions", post(move |Json(body): Json<Value>| {
            *captured.lock().unwrap() = Some(body);
            async move { sse(OPENAI_TEXT) }
        }));
    let (base, server) = serve(app).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        max_output_tokens: Some(4_096),
        ..Default::default()
    }).unwrap().with_model_route().await.unwrap();
    let mut text = String::new();
    provider.stream_with_tools(user_messages(), &[], |delta| { text.push_str(delta); Ok(()) }).await.unwrap();
    assert!(!text.is_empty());
    assert_eq!(seen.lock().unwrap().as_ref().unwrap()["max_tokens"], 128);
    server.abort();
}

#[tokio::test]
async fn opencode_go_ignores_a_zero_catalog_output_limit() {
    use axum::routing::get;
    let seen = Arc::new(std::sync::Mutex::new(None::<Value>));
    let captured = seen.clone();
    let app = Router::new()
        .route("/v1/models", get(|| async {
            Json(json!({"data":[{"id":"kimi-k3","limit":{"output":0}}]}))
        }))
        .route("/openai/v1/chat/completions", post(move |Json(body): Json<Value>| {
            *captured.lock().unwrap() = Some(body);
            async move { sse(OPENAI_TEXT) }
        }));
    let (base, server) = serve(app).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        max_output_tokens: Some(4_096),
        ..Default::default()
    }).unwrap().with_model_route().await.unwrap();
    provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(seen.lock().unwrap().as_ref().unwrap()["max_tokens"], 4_096);
    server.abort();
}

#[test]
fn reserved_tool_aliases_apply_only_to_opencode_go_responses() {
    let provider = |kind: ProviderKind, protocol: &str| Provider::new_with_options(Config {
        base_url: "http://127.0.0.1:9/proxy".into(),
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        kind,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some(protocol.into()),
        ..Default::default()
    }).unwrap();
    assert!(provider(ProviderKind::OpenCodeGo, "responses").aliases_reserved_tools());
    assert!(!provider(ProviderKind::OpenCodeGo, "chat-completions").aliases_reserved_tools());
    assert!(!provider(ProviderKind::OpenCodeGo, "messages").aliases_reserved_tools());
    assert!(!provider(ProviderKind::Auto, "responses").aliases_reserved_tools());
}

#[test]
fn opencode_go_unknown_protocols_fall_back_to_chat_completions() {
    for (protocol, api_base) in [
        (None, None),
        (Some("interactions"), Some("https://opencode.ai/inference/go/google/v1beta")),
        (Some("generate-content"), Some("https://opencode.ai/inference/go/google/v1beta")),
        (Some("future-protocol"), None),
    ] {
        let provider = Provider::new_with_options(Config {
            base_url: OPENCODE_GO.into(),
            model: "gemini-4-argon".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: protocol.map(str::to_owned),
            api_base_url: api_base.map(str::to_owned),
            ..Default::default()
        }).unwrap();
        assert_eq!(provider.protocol, Protocol::OpenAi);
        assert_eq!(provider.endpoint.path(), "/inference/go/openai/v1/chat/completions");
    }
    // `GenerationOptions::validate` still rejects a malformed persisted value.
    let invalid = crate::models::GenerationOptions {
        api_protocol: Some(String::new()),
        ..Default::default()
    };
    assert!(invalid.validate().is_err());

    // A catalog base URL from another host never redirects the configured endpoint.
    let guarded = Provider::new_with_options(Config {
        base_url: "http://127.0.0.1:9".into(),
        model: "gpt-6-luna".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some("responses".into()),
        api_base_url: Some("https://evil.example/openai/v1".into()),
        ..Default::default()
    }).unwrap();
    assert_eq!(guarded.endpoint.host_str(), Some("127.0.0.1"));
    assert_eq!(guarded.endpoint.path(), "/openai/v1/responses");
}

#[tokio::test]
async fn opencode_go_reasoning_uses_family_rules_and_the_catalog_field() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = bodies.clone();
    let messages_seen = bodies.clone();
    let app = Router::new()
        .route("/openai/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move { seen.lock().unwrap().push(body); sse(OPENAI_TEXT) }
        }))
        .route("/anthropic/v1/messages", post(move |Json(body): Json<Value>| {
            let seen = messages_seen.clone();
            async move { seen.lock().unwrap().push(body); sse(ANTHROPIC_TEXT) }
        }));
    let (base, server) = serve(app).await;
    let run = |model: &str, protocol: &str, effort: &str, field: Option<&str>, efforts: &[&str]| {
        let provider = Provider::new_with_options(Config {
            base_url: base.clone(),
            model: model.into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some(protocol.into()),
            reasoning_effort: Some(effort.into()),
            reasoning_field: field.map(str::to_owned),
            reasoning_efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
            ..Default::default()
        }).unwrap();
        async move {
            provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
        }
    };
    run("kimi-k3", "chat-completions", "high", Some("reasoning_content"), &["low", "high", "max"]).await;
    run("deepseek-v4-pro", "chat-completions", "none", Some("reasoning_content"), &["high", "max"]).await;
    run("glm-5.4", "chat-completions", "xhigh", Some("reasoning_content"), &["low", "high", "max"]).await;
    run("claude-haiku-5-5", "messages", "medium", None, &["low", "medium", "high"]).await;
    run("kimi-k3", "chat-completions", "low", Some("reasoning_content"), &["max"]).await;
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies[0]["reasoning_effort"], "high");
    assert!(bodies[0].get("thinking").is_none(), "Kimi accepts effort or toggle, not both");
    assert_eq!(bodies[1]["thinking"], json!({"type":"disabled"}));
    assert!(bodies[1].get("reasoning_effort").is_none());
    assert_eq!(bodies[2]["reasoning_effort"], "high", "unsupported GLM effort clamps to the catalog");
    assert_eq!(bodies[3]["thinking"]["type"], "enabled");
    assert!(bodies[3]["thinking"]["budget_tokens"].as_u64().unwrap() >= 1024);
    assert!(!bodies[3].get("temperature").is_some());
    assert_eq!(bodies[4]["thinking"], json!({"type":"enabled"}));
    assert!(bodies[4].get("reasoning_effort").is_none());
    server.abort();
}

#[test]
fn opencode_go_reasoning_field_is_configurable() {
    let mut stream = OpenAiStream { reasoning_field: "reasoning_text".into(), ..OpenAiStream::default() };
    stream.accept(r#"{"choices":[{"index":0,"delta":{"reasoning_text":"private"},"finish_reason":null}]}"#, &mut |_| Ok(())).unwrap();
    stream.accept(r#"{"choices":[{"index":0,"delta":{"content":"Answer"},"finish_reason":"stop"}]}"#, &mut |_| Ok(())).unwrap();
    assert_eq!(stream.reasoning_content.as_deref(), Some("private"));
    assert!(stream.finish().unwrap().is_empty());
    let mut default = OpenAiStream::default();
    default.accept(r#"{"choices":[{"index":0,"delta":{"reasoning_content":"standard"},"finish_reason":null}]}"#, &mut |_| Ok(())).unwrap();
    assert_eq!(default.reasoning_content.as_deref(), Some("standard"));
}

#[test]
fn anthropic_reasoning_uses_the_documented_budgets() {
    for (effort, expected) in [
        ("minimal", 1_024),
        ("low", 1_024),
        ("medium", 4_096),
        ("high", 10_240),
        ("xhigh", 24_576),
    ] {
        let mut body = json!({"max_tokens": 100_000, "temperature": 0.5});
        apply_opencode_go_anthropic_reasoning(&mut body, effort, &[]);
        assert_eq!(body["thinking"]["budget_tokens"], expected, "{effort}");
        assert!(body.get("temperature").is_none(), "{effort}");
    }
}

#[tokio::test]
async fn the_configured_reasoning_field_is_read_from_the_wire() {
    let router = Router::new().route("/v1/chat/completions", post(|| async {
        sse(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_text\":\"private\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(config(format!("{base}/v1")), crate::models::GenerationOptions {
        reasoning_field: Some("reasoning_text".into()),
        ..Default::default()
    }).unwrap();
    let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(output.continuation.unwrap().reasoning_content, "private");
    server.abort();
}

#[tokio::test]
async fn the_responses_stream_restores_aliased_tool_names() {
    let router = Router::new().route("/openai/v1/responses", post(|| async {
        sse(concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"mercury_search_files\",\"arguments\":\"{}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"mercury_search_files\",\"arguments\":\"{}\"}]}}\n\n",
        ))
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(Config {
        base_url: base.clone(),
        model: "gpt-6-luna".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some("responses".into()),
        api_base_url: Some(format!("{base}/openai/v1")),
        ..Default::default()
    }).unwrap();
    let output = provider.stream_with_evidence(user_messages(), &[], |_| Ok(())).await.unwrap();
    assert_eq!(output.calls[0].name, "search_files");
    server.abort();
}

#[test]
fn opencode_reserved_response_tools_are_aliased_and_restored() {
    let messages = vec![
        json!({"role":"user","content":"Find it"}),
        json!({"role":"assistant","content":"","tool_calls":[{"id":"call-1","type":"function",
            "function":{"name":"search_files","arguments":"{}"}}]}),
        json!({"role":"tool","tool_call_id":"call-1","content":"ok"}),
    ];
    let tools = vec![
        json!({"type":"function","function":{"name":"web_search","description":"Search","parameters":{"type":"object"}}}),
        json!({"type":"function","function":{"name":"search_files","description":"Files","parameters":{"type":"object"}}}),
        json!({"type":"function","function":{"name":"read_file","description":"Read","parameters":{"type":"object"}}}),
    ];
    let body = responses_body_aliased("grok-4.7", messages.clone(), &tools, true);
    let names: Vec<_> = body["tools"].as_array().unwrap().iter().filter_map(|tool| tool["name"].as_str()).collect();
    assert_eq!(names, ["mercury_web_search", "mercury_search_files", "read_file"]);
    let call = body["input"].as_array().unwrap().iter().find(|item| item["type"] == "function_call").unwrap();
    assert_eq!(call["name"], "mercury_search_files");
    let plain = responses_body_aliased("grok-4.7", messages, &tools, false);
    assert_eq!(plain["tools"][0]["name"], "web_search");

    let mut stream = ResponsesStream { aliases: true, ..ResponsesStream::default() };
    let call = json!({"type":"function_call","call_id":"call-1","name":"mercury_search_files","arguments":"{}"});
    for event in [
        json!({"type":"response.output_item.done","item":call}),
        json!({"type":"response.completed","response":{"output":[call]}}),
    ] {
        stream.accept(&event.to_string(), &mut |_| Ok(())).unwrap();
    }
    let calls = stream.finish().unwrap();
    assert_eq!(calls[0].name, "search_files");
}

#[tokio::test]
async fn opencode_go_window_limits_are_distinct_quota_errors() {
    for (body, quota) in [
        (json!({"error":{"type":"usage_limit_reached","message":"Go usage limit reached for the rolling window"}}), true),
        (json!({"error":{"message":"Too many requests per minute for this model"}}), false),
    ] {
        let router = Router::new().route("/openai/v1/chat/completions", post(move || {
            let body = body.clone();
            async move { (StatusCode::TOO_MANY_REQUESTS, Json(body)) }
        }));
        let (base, server) = serve(router).await;
        let provider = Provider::new(Config { base_url: base, model: "glm-5.4".into(), api_key: "go-fixture-key".into(), kind: ProviderKind::OpenCodeGo, ..Default::default() }).unwrap();
        let error = provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap_err();
        assert!(can_fallback(&error));
        let message = format!("{error:#}");
        if quota {
            assert!(message.contains("OpenCode Go usage limit reached"), "{message}");
        } else {
            assert!(!message.contains("OpenCode Go usage limit reached"), "{message}");
            assert!(message.contains("HTTP 429"), "{message}");
        }
        server.abort();
    }
}

#[tokio::test]
async fn opencode_go_messages_route_streams_tool_calls_with_bearer_auth() {
    let captured = Arc::new(std::sync::Mutex::new(None::<(HeaderMap, Value)>));
    let seen = captured.clone();
    let router = Router::new().route("/anthropic/v1/messages", post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let seen = seen.clone();
        async move { *seen.lock().unwrap() = Some((headers, body)); sse(ANTHROPIC_TOOLS) }
    }));
    let (base, server) = serve(router).await;
    let provider = Provider::new_with_options(Config {
        base_url: base,
        model: "claude-haiku-5-5".into(),
        api_key: "go-fixture-key".into(),
        kind: ProviderKind::OpenCodeGo,
        ..Default::default()
    }, crate::models::GenerationOptions {
        api_protocol: Some("messages".into()),
        ..Default::default()
    }).unwrap();
    let calls = provider.stream_with_tools(user_messages(), &crate::tools::tool_specs(), |_| Ok(())).await.unwrap();
    assert!(!calls.is_empty());
    let (headers, body) = captured.lock().unwrap().clone().unwrap();
    assert_eq!(headers["authorization"], "Bearer go-fixture-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(body["model"], "claude-haiku-5-5");
    assert!(body["max_tokens"].as_u64().is_some_and(|tokens| tokens > 0));
    assert!(body["tools"].as_array().is_some_and(|tools| !tools.is_empty()));
    server.abort();
}

#[tokio::test]
async fn opencode_go_responses_sends_catalog_effort() {
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen = bodies.clone();
    let router = Router::new().route("/openai/v1/responses", post(move |Json(body): Json<Value>| {
        let seen = seen.clone();
        async move { seen.lock().unwrap().push(body); sse(RESPONSES_TEXT) }
    }));
    let (base, server) = serve(router).await;
    for effort in ["max", "none"] {
        let provider = Provider::new_with_options(Config {
            base_url: base.clone(),
            model: "gpt-6-luna".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        }, crate::models::GenerationOptions {
            api_protocol: Some("responses".into()),
            reasoning_effort: Some(effort.into()),
            reasoning_efforts: ["none", "low", "medium", "high", "xhigh", "max"].iter().map(|effort| (*effort).to_owned()).collect(),
            ..Default::default()
        }).unwrap();
        provider.stream_with_tools(user_messages(), &[], |_| Ok(())).await.unwrap();
    }
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies[0]["reasoning"]["effort"], "max");
    assert_eq!(bodies[1]["reasoning"]["effort"], "none");
    server.abort();
}
