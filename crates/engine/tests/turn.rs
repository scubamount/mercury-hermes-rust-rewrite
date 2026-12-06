use axum::{Json, Router, extract::State, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response, Sse, sse::Event as SseEvent}, routing::post};
use futures_util::stream;
use hermes_engine::{CancellationToken, Config, Entry, Event, Session, Status};
use serde_json::{Value, json};
use std::{convert::Infallible, sync::{Arc, Mutex}, time::Duration};
use tempfile::tempdir;
use tokio::sync::{Notify, oneshot};

type Requests = Arc<Mutex<Vec<Value>>>;

#[tokio::test]
async fn external_connector_revocation_keeps_the_advertised_prefix_until_refresh() {
    use hermes_engine::{connector, settings::ProfileSettings};

    async fn mcp(State(requests): State<Requests>, Json(request): Json<Value>) -> Json<Value> {
        requests.lock().unwrap().push(request.clone());
        let result = match request["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion":request["params"]["protocolVersion"], "capabilities":{"tools":{}}
            }),
            "notifications/initialized" => return Json(Value::Null),
            "tools/list" => json!({"tools":[{
                "name":"lookup", "description":"Find a memory", "inputSchema":{"type":"object"}
            }]}),
            "tools/call" => {
                assert_eq!(request["params"]["name"], "lookup");
                json!({"content":[{"type":"text","text":"external answer"}]})
            }
            method => panic!("unexpected memory connector method: {method}"),
        };
        Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":result}))
    }

    async fn model(State(model_requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        model_requests.lock().unwrap().push(body.clone());
        let tools = body["tools"].as_array().unwrap();
        let offers = |name: &str| tools.iter().any(|s| s["function"]["name"] == name);
        assert!(!offers("memory_query"));
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let (delta, finish) = if last["role"] == "tool" {
            let expected = if body["messages"].as_array().unwrap().iter().any(|message| {
                matches!(message["content"].as_str(), Some("rotated" | "off"))
            }) {
                "Tool is unavailable for this turn"
            } else {
                "external answer"
            };
            assert!(last["content"].as_str().unwrap().contains(expected));
            (json!({"content":"found"}), "stop")
        } else if matches!(last["content"].as_str(), Some("external" | "rotated" | "off")) {
            assert!(offers("mcp__lookup"));
            assert!(!offers("memory"));
            (json!({"tool_calls":[{"index":0,"id":"lookup-1","type":"function","function":{
                "name":"mcp__lookup","arguments":"{}"
            }}]}), "tool_calls")
        } else {
            assert!(!offers("mcp__lookup"));
            assert_eq!(offers("memory"), last["content"] == "notes");
            (json!({"content":"ok"}), "stop")
        };
        let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        Sse::new(stream::iter([Ok(SseEvent::default().data(data.to_string())), Ok(SseEvent::default().data("[DONE]"))]))
    }

    let seen = Requests::default();
    let model_requests = Requests::default();
    let server = Router::new().route("/mcp", post(mcp)).with_state(seen.clone())
        .route("/v1/chat/completions", post(model)).with_state(model_requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap(); });
    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let config = Config { kind: Default::default(), cliproxyapi: None, base_url: format!("{url}/v1"), model:"fixture".into(), api_key:String::new() };
    connector::save(profile.path(), &format!("{url}/mcp"), "fixture-principal-one", false).unwrap();
    std::fs::write(profile.path().join("SOUL.md"), "Initial fixture persona").unwrap();
    let (events, _receiver) = async_channel::unbounded();
    let mut external_count = 0;
    for (prompt, selection) in [("external", "external"), ("rotated", "external"), ("off", "off"), ("notes", "notes")] {
        let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
        if prompt == "rotated" {
            std::fs::write(profile.path().join("SOUL.md"), "New fixture persona").unwrap();
            connector::save(profile.path(), &format!("{url}/mcp"), "fixture-principal-two", false).unwrap();
        }
        if selection == "notes" {
            assert!(session.writer().clear_prompt_snapshots().unwrap());
        }
        let patch = json!({"external_memory_connector":true, "memory_provider":selection, "approval_mode":"off"});
        ProfileSettings::update(profile.path(), patch.as_object().unwrap()).unwrap();
        session.turn(config.clone(), prompt.into(), events.clone(), CancellationToken::new()).await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
        let requests = seen.lock().unwrap();
        if selection == "external" {
            assert_eq!(requests.iter().filter(|r| r["method"] == "tools/call").count(), 1);
            external_count = requests.len();
        } else {
            assert_eq!(requests.len(), external_count, "deselected memory server was contacted");
        }
    }
    let requests = model_requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    for body in &requests[..6] {
        assert_eq!(body["messages"][0], requests[0]["messages"][0]);
        assert_eq!(body["tools"], requests[0]["tools"]);
    }
    assert!(requests[6]["messages"][0]["content"].as_str().unwrap().contains("New fixture persona"));
    assert_ne!(requests[6]["tools"], requests[0]["tools"]);
    server.abort();
}

#[tokio::test]
async fn a_chat_turn_continues_when_its_mcp_server_is_unavailable() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>)
        -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        requests.lock().unwrap().push(body);
        let reply = json!({"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":"stop"}]});
        Sse::new(stream::iter([Ok(SseEvent::default().data(reply.to_string()))]))
    }

    let requests = Requests::default();
    let server = Router::new()
        .route("/v1/chat/completions", post(model))
        .route("/mcp", post(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap(); });
    let profile = tempdir().unwrap();
    let dir = tempdir().unwrap();
    hermes_engine::connector::save(profile.path(), &format!("{origin}/mcp"), "", false).unwrap();
    let mut session = Session::open_for_profile(dir.path(), None, profile.path()).unwrap();
    let config = Config { kind: Default::default(), cliproxyapi: None, base_url: format!("{origin}/v1"), model: "fixture".into(), api_key: String::new() };
    let (events, received) = async_channel::unbounded();
    session.turn(config, "Hello".into(), events, CancellationToken::new()).await.unwrap();

    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_eq!(requests.lock().unwrap().len(), 1);
    let warnings: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).filter_map(|event| match event {
        Event::Warning(message) => Some(message),
        _ => None,
    }).collect();
    assert_eq!(warnings, ["The profile MCP server is unavailable for this turn."]);
    server.abort();
}

#[derive(Clone, Copy)]
enum McpTurnModel { Complete, Fail, ToolRounds, Hold }

#[derive(Clone)]
struct McpTurnState {
    mode: McpTurnModel,
    model_seen: Arc<Notify>,
    hold_model: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    delete_seen: Arc<Notify>,
    hold_delete: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    deletes: Arc<std::sync::atomic::AtomicUsize>,
}

async fn lifecycle_model(State(state): State<McpTurnState>, Json(body): Json<Value>) -> Response {
    state.model_seen.notify_one();
    match state.mode {
        McpTurnModel::Fail => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":{"message":"turn-fixture-provider-failure-marker"}})),
        ).into_response(),
        McpTurnModel::Hold => {
            if let Some(release) = state.hold_model.lock().await.take() { let _ = release.await; }
            model_reply(json!({"content":"finished"}), "stop")
        }
        McpTurnModel::Complete => model_reply(json!({"content":"finished"}), "stop"),
        McpTurnModel::ToolRounds => {
            let call_index = body["messages"].as_array().unwrap().iter()
                .filter(|message| message["role"] == "tool").count() + 1;
            model_reply(json!({"tool_calls":[{"index":0,"id":format!("mcp-{call_index}"),"type":"function",
                "function":{"name":"mcp__echo","arguments":"{}"}}]}), "tool_calls")
        }
    }
}

fn model_reply(delta: Value, finish: &str) -> Response {
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    Sse::new(stream::iter([
        Ok::<_, Infallible>(SseEvent::default().data(data.to_string())),
        Ok(SseEvent::default().data("[DONE]")),
    ])).into_response()
}

async fn lifecycle_mcp(State(_state): State<McpTurnState>, _headers: HeaderMap, Json(request): Json<Value>) -> Response {
    match request["method"].as_str().unwrap() {
        "initialize" => ([ ("Mcp-Session-Id", "turn-fixture-session") ], Json(json!({
            "jsonrpc":"2.0", "id":request["id"], "result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}
        }))).into_response(),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":{"tools":[{
            "name":"echo", "inputSchema":{"type":"object"}
        }]}})).into_response(),
        "tools/call" => Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":{"content":[{"type":"text","text":"fixture"}]}})).into_response(),
        method => panic!("unexpected MCP method {method}"),
    }
}

async fn lifecycle_delete(State(state): State<McpTurnState>, headers: HeaderMap) -> Response {
    assert_eq!(headers.get("mcp-session-id").and_then(|value| value.to_str().ok()), Some("turn-fixture-session"));
    state.deletes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state.delete_seen.notify_one();
    if let Some(release) = state.hold_delete.lock().await.take() { let _ = release.await; }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_turn_fixture(
    mode: McpTurnModel, hold_model: Option<oneshot::Receiver<()>>,
    hold_delete: Option<oneshot::Receiver<()>>, max_turns: usize,
) -> (Config, tempfile::TempDir, McpTurnState, tokio::task::JoinHandle<()>) {
    let state = McpTurnState {
        mode, model_seen: Arc::new(Notify::new()),
        hold_model: Arc::new(tokio::sync::Mutex::new(hold_model)),
        delete_seen: Arc::new(Notify::new()),
        hold_delete: Arc::new(tokio::sync::Mutex::new(hold_delete)),
        deletes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route("/mcp", post(lifecycle_mcp).delete(lifecycle_delete))
        .route("/v1/chat/completions", post(lifecycle_model))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
    let profile = tempdir().unwrap();
    hermes_engine::connector::save(profile.path(), &format!("{origin}/mcp"), "", false).unwrap();
    let changes = json!({"approval_mode":"off", "max_turns":max_turns});
    hermes_engine::settings::ProfileSettings::update(profile.path(), changes.as_object().unwrap()).unwrap();
    (Config { kind: Default::default(), cliproxyapi: None, base_url: format!("{origin}/v1"), model:"mcp-turn-fixture".into(), api_key:String::new() }, profile, state, server)
}

async fn assert_one_delete(state: &McpTurnState) {
    tokio::time::timeout(Duration::from_secs(2), state.delete_seen.notified()).await.unwrap();
    assert_eq!(state.deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn http_mcp_session_is_closed_after_a_complete_turn() {
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::Complete, None, None, 10).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, _received) = async_channel::unbounded();
    tokio::time::timeout(Duration::from_secs(5), session.turn(config, "Complete".into(), events, CancellationToken::new())).await.unwrap().unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_one_delete(&state).await;
    server.abort();
}

#[tokio::test]
async fn http_mcp_session_is_closed_after_a_provider_failure() {
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::Fail, None, None, 10).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, _received) = async_channel::unbounded();
    tokio::time::timeout(Duration::from_secs(5), session.turn(config, "Fail".into(), events, CancellationToken::new())).await.unwrap().unwrap();
    assert!(matches!(
        &session.history().turns.last().unwrap().status,
        Status::Failed(reason) if reason.contains("503") && reason.contains("turn-fixture-provider-failure-marker")
    ));
    assert_one_delete(&state).await;
    server.abort();
}

#[tokio::test]
async fn http_mcp_session_is_closed_after_tool_round_limit() {
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::ToolRounds, None, None, 1).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, _received) = async_channel::unbounded();
    tokio::time::timeout(Duration::from_secs(5), session.turn(config, "Reach the limit".into(), events, CancellationToken::new())).await.unwrap().unwrap();
    assert!(matches!(
        &session.history().turns.last().unwrap().status,
        Status::Failed(reason) if reason.contains("Stopped after 1 rounds of tool calls")
    ));
    assert_one_delete(&state).await;
    server.abort();
}

#[tokio::test]
async fn cancellation_settles_while_http_mcp_delete_is_pending() {
    let (release_model, wait_model) = oneshot::channel();
    let (release_delete, wait_delete) = oneshot::channel();
    let (config, profile, state, server) = mcp_turn_fixture(McpTurnModel::Hold, Some(wait_model), Some(wait_delete), 10).await;
    let chat = tempdir().unwrap();
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let (events, _received) = async_channel::unbounded();
    let task = tokio::spawn(async move { session.turn(config, "Cancel after allocation".into(), events, cancel).await.unwrap(); session });
    tokio::time::timeout(Duration::from_secs(5), state.model_seen.notified()).await.unwrap();
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(2), state.delete_seen.notified()).await.unwrap();
    assert_eq!(state.deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
    // The DELETE handler is still waiting on release_delete here. Finishing within 500 ms
    // proves cancellation does not wait for the transport's fixed two-second DELETE timeout.
    let session = tokio::time::timeout(Duration::from_millis(500), task).await.unwrap().unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Interrupted);
    let _ = release_model.send(());
    let _ = release_delete.send(());
    server.abort();
}

async fn fake_model(State(requests): State<Requests>, Json(body): Json<Value>)
    -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let mut requests = requests.lock().unwrap();
    let prior = body["messages"].as_array().unwrap().last().unwrap();
    let mut chunks = Vec::new();
    if prior["role"] == "tool" {
        assert_eq!(prior["tool_call_id"], "clock-1");
        let payload: Value = serde_json::from_str(prior["content"].as_str().unwrap()).unwrap();
        let output = payload.get("utc").or(payload.get("error")).unwrap().as_str().unwrap();
        for text in ["Clock result: ", output] {
            chunks.push(json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}));
        }
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    } else {
        let tools = body["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["function"]["name"] == "get_current_time"));
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"clock-1","type":"function","function":{"name":"get_current_","arguments":"{"}}]},"finish_reason":null}]}));
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"time","arguments":"}"}}]},"finish_reason":"tool_calls"}]}));
    }
    requests.push(body);
    let events = chunks.into_iter().map(|data| Ok(SseEvent::default().data(data.to_string())))
        .chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))));
    Sse::new(stream::iter(events))
}

async fn setup() -> (Config, Requests) {
    let seen = Requests::default();
    let server = Router::new().route("/v1/chat/completions", post(fake_model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap(); });
    (Config { kind: Default::default(), cliproxyapi: None, base_url, api_key: String::new(), model:"turn-test".into() }, seen)
}

#[tokio::test]
async fn approval_streams_real_clock_returns_result_and_reopens() {
    let (config, seen) = setup().await;
    let dir = tempdir().unwrap();
    manual(dir.path());
    let mut session = Session::open(dir.path()).unwrap();
    assert!(Session::open(dir.path()).is_err());
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Read the UTC clock.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut streamed = String::new();
    let mut pieces = 0;
    while let Ok(event) = rx.recv().await {
        match event {
            Event::Approval { call, answer } => {
                assert_eq!(call.name, "get_current_time");
                assert_eq!(seen.lock().unwrap().len(), 1);
                answer.send(true).await.unwrap();
            }
            Event::Text(chunk) => { pieces += 1; streamed.push_str(&chunk); }
            _ => {}
        }
    }
    let session = task.await.unwrap();
    let saved = session.history().clone();
    let turn = &saved.turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(pieces, 2);
    let Entry::Tool { approved:true, result, .. } = &turn.entries[1] else { panic!("expected approved tool result") };
    let payload: Value = serde_json::from_str(result).unwrap();
    let utc = payload["utc"].as_str().unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(utc).is_ok());
    assert_eq!(streamed, format!("Clock result: {utc}"));
    drop(session);
    let restored = Session::open(dir.path()).unwrap();
    assert_eq!(restored.history(), &saved);
}

#[tokio::test]
async fn denied_tool_sends_denial_and_never_returns_time() {
    let (config, _) = setup().await;
    let dir = tempdir().unwrap();
    manual(dir.path());
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Time?".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event { answer.send(false).await.unwrap(); }
    }
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert!(matches!(&turn.entries[1], Entry::Tool { approved:false, result, .. } if result.contains("denied") && !result.contains("\"utc\"")));
}

#[tokio::test]
async fn a_clock_revoked_while_approval_is_pending_stays_advertised_but_never_runs() {
    let (config, seen) = setup().await;
    let dir = tempdir().unwrap();
    manual(dir.path());
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Time?".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event {
            hermes_engine::settings::ProfileSettings::update(
                dir.path(), json!({"clock_tools":false}).as_object().unwrap(),
            ).unwrap();
            answer.send(true).await.unwrap();
        }
    }
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert!(matches!(&turn.entries[1], Entry::Tool { approved:false, result, .. }
        if result.contains("unavailable") && !result.contains("\"utc\"")));
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
}

#[tokio::test]
async fn cancelling_at_approval_never_executes_or_resends_tool() {
    let (config, seen) = setup().await;
    let dir = tempdir().unwrap();
    manual(dir.path());
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let task = tokio::spawn(async move {
        session.turn(config, "Time?".into(), tx, cancel).await.unwrap();
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event {
            stop.cancel();
            answer.close();
        }
    }
    task.await.unwrap();
    let restored = Session::open(dir.path()).unwrap();
    let turn = &restored.history().turns[0];
    assert_eq!(turn.status, Status::Interrupted);
    assert!(!turn.entries.iter().any(|e| matches!(e,Entry::Tool{..})));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn profile_memory_write_is_reviewed_and_context_is_frozen_until_reopen() {
    async fn memory_model(State(seen): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item=Result<SseEvent,Infallible>>> {
        let mut requests=seen.lock().unwrap();
        let i=requests.len();
        assert!(body["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="memory"));
        requests.push(body);
        let delta=if i==0 {
            json!({"tool_calls":[{"index":0,"id":"mem-1","type":"function","function":{"name":"memory","arguments":r#"{"target":"user","action":"add","content":"Synthetic fixture prefers blue."}"#}}]})
        } else { json!({"content":"ok"}) };
        let chunks = [json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}),json!({"choices":[{"index":0,"delta":{},"finish_reason":if i==0 {"tool_calls"} else {"stop"}}]})];
        Sse::new(stream::iter(chunks.into_iter().map(|j|Ok(SseEvent::default().data(j.to_string()))).chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))))))
    }
    let requests=Requests::default();
    let router=Router::new().route("/v1/chat/completions",post(memory_model)).with_state(requests.clone());
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config=Config{kind: Default::default(), cliproxyapi: None, base_url:format!("http://{}/v1",listener.local_addr().unwrap()), model:"fixture".into(),api_key:String::new()};
    tokio::spawn(async move { axum::serve(listener,router).await.unwrap(); });
    let profile=tempdir().unwrap(); let first=tempdir().unwrap(); let second=tempdir().unwrap();
    let mut session=Session::open_for_profile(first.path(),None,profile.path()).unwrap();
    let (tx,rx)=async_channel::unbounded(); let model=config.clone();
    let task=tokio::spawn(async move{session.turn(model,"Save my preference".into(),tx,CancellationToken::new()).await.unwrap(); session});
    let mut approved=false;
    while let Ok(event)=rx.recv().await {
        if let Event::Approval {call,answer}=event {
            assert_eq!(call.name,"memory");
            let review:Value=serde_json::from_str(&call.arguments).unwrap();
            assert_eq!(review["target"],"user");
            assert!(review["operations"].to_string().contains("Synthetic fixture prefers blue."));
            assert!(!profile.path().join("memories/USER.md").exists());
            approved=true; answer.send(true).await.unwrap();
        }
    }
    assert!(approved);
    let session=task.await.unwrap();
    assert_eq!(session.history().turns[0].status,Status::Complete);
    let mut changes = serde_json::Map::new();
    changes.insert("skill_tools".into(), serde_json::json!(false));
    hermes_engine::settings::ProfileSettings::update(profile.path(), &changes).unwrap();
    let mut reopened=Session::open_for_profile(second.path(),None,profile.path()).unwrap();
    let (tx,_rx)=async_channel::unbounded();
    reopened.turn(config,"Recall my preference".into(),tx,CancellationToken::new()).await.unwrap();
    let req=requests.lock().unwrap();
    assert_eq!(req.len(),3);
    assert!(!req[1]["messages"][0]["content"].as_str().unwrap().contains("Synthetic fixture prefers blue."));
    assert!(!req[2]["messages"][0]["content"].as_str().unwrap().contains("Synthetic fixture prefers blue."));
    assert!(req[2]["messages"][1]["content"].as_str().unwrap().contains("Synthetic fixture prefers blue."));
    for (request, skills_enabled) in [(&req[0], true), (&req[1], true), (&req[2], false)] {
        let tools = request["tools"].as_array().unwrap();
        let description = tools.iter()
            .find(|tool| tool["function"]["name"] == "memory")
            .expect("memory remains available")["function"]["description"]
            .as_str().expect("memory has a description");

        // Managed skills (#125) offer skill_manage on attended native turns; the memory guidance
        // names it exactly when it is offered.
        let manages_skills = tools.iter().any(|tool| tool["function"]["name"] == "skill_manage");
        assert_eq!(description.matches("skill_manage").count(), usize::from(manages_skills));
        assert!(!description.contains("session_search"));
        let expected_hint_count = if skills_enabled { 1 } else { 0 };
        for hint in ["skills_list", "skill_view"] {
            let tool_is_available = tools.iter().any(|tool| tool["function"]["name"] == hint);
            assert_eq!(tool_is_available, skills_enabled, "unexpected availability for {hint}");
            assert_eq!(description.matches(hint).count(), expected_hint_count,
                "memory guidance should mention {hint} exactly when the tool is available");
        }
    }
}

/// These tests exercise the approval prompt, so they pin the Manual mode.
fn manual(dir: &std::path::Path) {
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), serde_json::json!("manual"));
    hermes_engine::settings::ProfileSettings::update(dir, &changes).unwrap();
}

/// A group round as the desktop runs it: one transcript, each member's turn in
/// its own profile. The second bot sees the first's reply and its own persona.
#[tokio::test]
async fn group_round_runs_each_member_in_its_profile_over_one_transcript() {
    async fn echo(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let system = body["messages"][0]["content"].as_str().unwrap().to_owned();
        let who = if system.contains("You are Ada") { "Ada" } else if system.contains("You are Grace") { "Grace" } else { "nobody" };
        requests.lock().unwrap().push(body);
        let chunks = [json!({"choices":[{"index":0,"delta":{"content":format!("{who} here")},"finish_reason":null}]}), json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})];
        Sse::new(stream::iter(chunks.into_iter().map(|d| Ok(SseEvent::default().data(d.to_string()))).chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))))))
    }
    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/chat/completions", post(echo)).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let config = Config { kind: Default::default(), cliproxyapi: None, base_url, api_key: String::new(), model: "group".into() };
    let root = tempdir().unwrap();
    let chat = root.path().join("chat");
    std::fs::create_dir_all(&chat).unwrap();
    for (bot, soul) in [("ada", "You are Ada, terse."), ("grace", "You are Grace, kind.")] {
        let profile = root.path().join("profiles").join(bot);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("SOUL.md"), soul).unwrap();
    }
    for (bot, prompt) in [("ada", "Review this plan"), ("grace", "@Grace — your turn")] {
        let mut session = Session::open_for_profile(&chat, None, &root.path().join("profiles").join(bot)).unwrap();
        let (tx, rx) = async_channel::unbounded();
        let config = config.clone();
        let run = tokio::spawn(async move { session.turn(config, prompt.into(), tx, CancellationToken::new()).await.unwrap(); session });
        while rx.recv().await.is_ok() {}
        let session = run.await.unwrap();
        assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
        drop(session);
    }
    let history = Session::open(&chat).unwrap().history().clone();
    let replies: Vec<_> = history.turns.iter().map(|t| match &t.entries[0] { Entry::Assistant { text, .. } => text.clone(), _ => String::new() }).collect();
    assert_eq!(replies, ["Ada here", "Grace here"], "each member answered in its own persona");
    let second = &seen.lock().unwrap()[1];
    assert!(second["messages"].as_array().unwrap().iter().any(|m| m["content"] == "Ada here"), "Grace sees Ada's reply");
}

/// delegate_task: the parent fans out two children that run in their own saved
/// sessions without the delegation tool; their answers come back as the result.
#[tokio::test]
async fn delegation_runs_children_and_returns_their_answers() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let messages = body["messages"].as_array().unwrap().clone();
        let names: Vec<String> = body["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_owned()).collect();
        let first_user = messages.iter().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap_or_default().to_owned();
        let last = messages.last().unwrap().clone();
        requests.lock().unwrap().push(json!({"child": first_user.starts_with("You are a subagent"), "tools": names}));
        let chunks = if first_user.starts_with("You are a subagent") {
            let goal = first_user.split("Goal: ").nth(1).unwrap().lines().next().unwrap().to_owned();
            vec![json!({"choices":[{"index":0,"delta":{"content":format!("answer for {goal}")},"finish_reason":"stop"}]})]
        } else if last["role"] == "tool" {
            let result: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
            let summaries: Vec<String> = result["results"].as_array().unwrap().iter().map(|r| r["summary"].as_str().unwrap().to_owned()).collect();
            vec![json!({"choices":[{"index":0,"delta":{"content":summaries.join(" | ")},"finish_reason":"stop"}]})]
        } else {
            let args = json!({"tasks":[{"goal":"alpha"},{"goal":"beta","context":"use beta notes"}]}).to_string();
            vec![json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"d1","type":"function","function":{"name":"delegate_task","arguments":args}}]},"finish_reason":"tool_calls"}]})]
        };
        Sse::new(stream::iter(chunks.into_iter().map(|d| Ok(SseEvent::default().data(d.to_string()))).chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))))))
    }
    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let config = Config { kind: Default::default(), cliproxyapi: None, base_url, api_key: String::new(), model: "m".into() };
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let run = tokio::spawn(async move { session.turn(config, "Split this work".into(), tx, CancellationToken::new()).await.unwrap(); session });
    let mut finished = std::collections::BTreeMap::new();
    while let Ok(event) = rx.recv().await {
        if let Event::Subagent(p) = event { if p.status == "completed" { finished.insert(p.goal.clone(), p.summary.clone().unwrap()); } }
    }
    let session = run.await.unwrap();
    assert_eq!(finished.get("alpha").map(String::as_str), Some("answer for alpha"));
    assert_eq!(finished.get("beta").map(String::as_str), Some("answer for beta"));
    let turn = session.history().turns.last().unwrap();
    assert_eq!(turn.status, Status::Complete);
    let Entry::Assistant { text, .. } = turn.entries.last().unwrap() else { panic!() };
    assert_eq!(text, "answer for alpha | answer for beta");
    let requests = seen.lock().unwrap();
    assert!(requests.iter().filter(|r| r["child"] == true).all(|r| !r["tools"].as_array().unwrap().iter().any(|t| t == "delegate_task")), "children cannot delegate");
    assert!(requests.iter().filter(|r| r["child"] == true).all(|r| !r["tools"].as_array().unwrap().iter().any(|t| t == "skill_manage")), "children cannot stage managed skills");
    assert!(requests.iter().any(|r| r["child"] == false && r["tools"].as_array().unwrap().iter().any(|t| t == "delegate_task")));
    assert_eq!(std::fs::read_dir(dir.path().join("subagents")).unwrap().count(), 2, "each child keeps its own session");
    // Issue #99 (R-05): those child transcripts are not catalogued, so a client that reconnects after
    // the turn, or after a restart, cannot enumerate them or read a child's status. This pins the
    // present behaviour so the durability design changes it deliberately rather than by accident.
    // The engine writes no catalog of its own (the library owns that), so from here the check is
    // structural: the children exist as directories and nothing records them as catalog sessions.
    assert!(!dir.path().join("library.json").exists(), "the engine writes no catalog record for a child");
    for entry in std::fs::read_dir(dir.path().join("subagents")).unwrap() {
        let child = entry.unwrap().path();
        assert!(child.is_dir(), "a child is a session directory, not a catalog entry: {child:?}");
        let turns = hermes_engine::conversation_turns(&child).unwrap_or(0);
        assert!(turns > 0, "the child's transcript is saved on disk: {child:?}");
    }
}

/// The endpoint reports no window and refuses long requests, as local model servers do.
#[tokio::test]
async fn a_chat_that_outgrows_the_model_is_compressed_and_goes_on() {
    use axum::response::IntoResponse;
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> axum::response::Response {
        let size = body["messages"].to_string().len();
        requests.lock().unwrap().push(body.clone());
        if size > 60_000 {
            return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"This model's maximum context length is 15000 tokens"}}))).into_response();
        }
        let summary = body["messages"][0]["content"].as_str().unwrap().starts_with("You compress");
        let reply = if summary { "The code word is heron." } else { "ok" };
        let events = [json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}]}).to_string(), "[DONE]".into()];
        Sse::new(futures_util::stream::iter(events.map(|data| Ok::<_, Infallible>(SseEvent::default().data(data))))).into_response()
    }
    let seen = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config { kind: Default::default(), cliproxyapi: None, base_url: format!("http://{}/v1", listener.local_addr().unwrap()), model: "small-local-model".into(), api_key: String::new() };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    for n in 0..8 {
        if n == 1 {
            std::fs::write(dir.path().join("SOUL.md"), "Edited during ongoing conversation").unwrap();
        }
        let (tx, rx) = async_channel::unbounded();
        let prompt = format!("message {n} the code word is heron {}", "x".repeat(12_000));
        session.turn(config.clone(), prompt, tx, CancellationToken::new()).await.unwrap();
        drop(rx);
        let turn = session.history().turns.last().unwrap();
        assert_eq!(turn.status, Status::Complete, "message {n}");
    }
    assert_eq!(session.history().turns.len(), 8, "the transcript is kept");
    let seen = seen.lock().unwrap();
    let last = seen.last().unwrap()["messages"].to_string();
    assert!(last.contains("The code word is heron.") && !last.contains("message 0"));
    assert_eq!(seen[0]["messages"][0], seen.last().unwrap()["messages"][0]);
    assert_eq!(seen[0]["tools"], seen.last().unwrap()["tools"]);
    drop(seen);
    drop(session);
    // The summary is part of the saved conversation.
    let reopened = Session::open(dir.path()).unwrap();
    assert!(reopened.history().active_summary().is_some());
}

#[tokio::test]
async fn provider_fallback_uses_the_same_prompt_and_ordered_tools() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
        let primary = body["model"] == "primary";
        requests.lock().unwrap().push(body);
        if primary {
            return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response();
        }
        model_reply(json!({"content":"Finished on fallback"}), "stop")
    }
    let dir = tempdir().unwrap();
    hermes_engine::settings::ProfileSettings::update(dir.path(), json!({
        "fallback_providers":[{"provider":"chat","model":"secondary"}],
    }).as_object().unwrap()).unwrap();
    let seen = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        kind: Default::default(), cliproxyapi: None, model: "primary".into(), api_key: String::new(),
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let (tx, _rx) = async_channel::unbounded();
    let mut session = Session::open(dir.path()).unwrap();
    session.turn(config, "Keep the prompt on fallback".into(), tx, CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert_eq!(session.history().turns[0].model, "secondary");
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["model"], "primary");
    assert_eq!(requests[1], requests[0]);
    assert_eq!(requests[2]["model"], "secondary");
    assert_eq!(requests[0]["messages"], requests[2]["messages"]);
    assert_eq!(requests[0]["tools"], requests[2]["tools"]);
    server.abort();
}

#[tokio::test]
async fn fallback_preflights_the_smaller_reported_context_window() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
        let summary = body["messages"][0]["content"].as_str().unwrap().starts_with("You compress");
        let current = body["messages"].as_array().unwrap().iter().any(|m| m["content"] == "current turn marker");
        requests.lock().unwrap().push(body.clone());
        if body["model"] == "primary" && current {
            return (StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response();
        }
        model_reply(json!({"content": if summary { "Earlier turns mention heron." } else { "ok" }}), "stop")
    }
    let dir = tempdir().unwrap();
    hermes_engine::settings::ProfileSettings::update(dir.path(), json!({
        "fallback_providers":[{"provider":"chat","model":"secondary"}],
    }).as_object().unwrap()).unwrap();
    let seen = Requests::default();
    let app = Router::new()
        .route("/v1/models", axum::routing::get(|| async { Json(json!({"data":[
            {"id":"primary","context_length":128000}, {"id":"secondary","context_length":12000}
        ]})) }))
        .route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config { kind: Default::default(), cliproxyapi: None, model:"primary".into(),
        api_key:String::new(), base_url:format!("http://{}/v1", listener.local_addr().unwrap()) };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    for n in 0..4 {
        session.turn(config.clone(), format!("old turn {n} heron {}", "x".repeat(12_000)), tx.clone(), CancellationToken::new()).await.unwrap();
    }
    session.turn(config, "current turn marker".into(), tx, CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
    assert_eq!(session.effective_route().unwrap().model, "secondary");
    let requests = seen.lock().unwrap();
    let fallback_start = requests.iter().position(|r| r["model"] == "secondary").unwrap();
    let primary = &requests[fallback_start - 1];
    assert_eq!(primary["model"], "primary");
    assert!(primary["messages"].to_string().contains("current turn marker"));
    assert!(requests[..fallback_start].iter().all(|r| r["model"] == "primary"));
    let fallback = &requests[fallback_start..];
    assert!(fallback.len() >= 2, "summary must precede the fallback conversational send");
    assert!(fallback.iter().all(|r| r["model"] == "secondary"));
    assert!(fallback[..fallback.len() - 1].iter().all(|r| r["messages"][0]["content"].as_str().unwrap().starts_with("You compress")));
    let conversation = fallback.last().unwrap();
    assert!(!conversation["messages"][0]["content"].as_str().unwrap().starts_with("You compress"));
    let messages = conversation["messages"].to_string();
    assert!(messages.contains("Earlier turns mention heron."));
    assert!(!messages.contains("old turn 0"));
    assert!(messages.contains("current turn marker"));
    assert_eq!(primary["messages"][0], conversation["messages"][0]);
    assert_eq!(primary["tools"], conversation["tools"]);
    server.abort();
}

/// A model that delegates one task, recording which tools each request offered.
async fn delegating_model(State(requests): State<Requests>, Json(body): Json<Value>) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let messages = body["messages"].as_array().unwrap().clone();
    let names: Vec<String> = body["tools"].as_array().map(|tools| tools.iter().map(|t| t["function"]["name"].as_str().unwrap().to_owned()).collect()).unwrap_or_default();
    let child = messages.iter().any(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.starts_with("You are a subagent")));
    requests.lock().unwrap().push(json!({
        "child": child, "tools": names, "system": messages[0]["content"],
        "input": messages[1]["content"],
    }));
    let chunk = if child || messages.last().unwrap()["role"] == "tool" || !names.iter().any(|n| n == "delegate_task") {
        json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]})
    } else {
        let args = if messages.iter().any(|m| m["role"] == "user" && m["content"] == "Reject malformed delegation") {
            json!({"tasks":[{"goal":"benign first task"},{"goal":17},{"goal":"benign last task"}]})
        } else {
            json!({"tasks":[{"goal":"build it"}]})
        }.to_string();
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"d1","type":"function","function":{"name":"delegate_task","arguments":args}}]},"finish_reason":"tool_calls"}]})
    };
    Sse::new(stream::iter([Ok(SseEvent::default().data(chunk.to_string())), Ok(SseEvent::default().data("[DONE]"))]))
}

async fn delegating_server() -> (Config, Requests) {
    let seen = Requests::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new().route("/v1/chat/completions", post(delegating_model)).with_state(seen.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    (Config { kind: Default::default(), cliproxyapi: None, base_url, api_key: String::new(), model: "m".into() }, seen)
}

#[tokio::test]
async fn delegation_rejects_malformed_batch_before_dispatch() {
    let (config, seen) = delegating_server().await;
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.turn(config, "Reject malformed delegation".into(), tx, CancellationToken::new()),
    ).await.expect("parent turn should finish within five seconds").unwrap();
    let mut subagent_events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let Event::Subagent(progress) = event { subagent_events.push(progress); }
    }

    assert!(subagent_events.is_empty(), "invalid batches must not publish child progress");
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2, "only the parent's tool request and follow-up inference should run");
    assert!(requests.iter().all(|request| request["child"] == false), "no child inference should run: {requests:?}");
    drop(requests);

    let turn = session.history().turns.last().unwrap();
    assert_eq!(turn.status, Status::Complete);
    let tool_result = turn.entries.iter().find_map(|entry| match entry {
        Entry::Tool { name, result, .. } if name == "delegate_task" => Some(result),
        _ => None,
    }).expect("parent turn should contain the delegate_task result");
    let payload: Value = serde_json::from_str(tool_result).unwrap();
    assert!(payload["error"].is_string(), "the parent should receive an error: {payload}");
    assert_eq!(payload["task_index"], 1, "the malformed goal is at zero-based index 1");
    match std::fs::read_dir(dir.path().join("subagents")) {
        Ok(mut children) => assert!(children.next().is_none(), "an invalid batch must not save child sessions"),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
    }
}

#[tokio::test]
async fn a_delegated_child_can_run_commands_when_its_parent_can() {
    let (config, seen) = delegating_server().await;
    let dir = tempdir().unwrap();
    let mut session = Session::open(dir.path()).unwrap();
    session.enable_local_processes("conversation").unwrap();
    let (tx, rx) = async_channel::unbounded();
    let run = tokio::spawn(async move { session.turn(config, "Build and test".into(), tx, CancellationToken::new()).await.unwrap() });
    while rx.recv().await.is_ok() {}
    run.await.unwrap();
    let requests = seen.lock().unwrap();
    let child: Vec<_> = requests.iter().filter(|r| r["child"] == true).collect();
    assert!(!child.is_empty(), "the task was delegated");
    assert!(child.iter().all(|r| r["tools"].as_array().unwrap().iter().any(|t| t == "terminal")), "{child:?}");
}

#[tokio::test]
async fn a_channel_turn_does_not_delegate_past_its_limits() {
    let (config, seen) = delegating_server().await;
    let dir = tempdir().unwrap();
    let mut session = Session::open_channel(&dir.path().join("chat"), dir.path()).unwrap();
    let controls = hermes_engine::TurnControls {
        channel_tools: true,
        channel_policy: hermes_engine::ChannelTurnPolicy {
            prompt: Some("Authorized room instructions".into()), ..Default::default()
        },
        ..Default::default()
    };
    let (tx, _rx) = async_channel::unbounded();
    session.run_controlled_turn(config.clone(), Default::default(), "Split this work".into(), vec![], tx.clone(), CancellationToken::new(), controls).await.unwrap();
    session.run_controlled_turn(config, Default::default(), "Restricted channel message".into(), vec![], tx, CancellationToken::new(), Default::default()).await.unwrap();
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r["child"] == false && !r["tools"].as_array().unwrap().iter().any(|t| t == "delegate_task")), "{requests:?}");
    assert!(requests[0]["system"].as_str().unwrap().contains("Authorized room instructions"));
    assert_eq!(requests[0]["input"], "Split this work");
    assert!(!requests[1]["system"].as_str().unwrap().contains("Authorized room instructions"));
    assert!(requests[1]["tools"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn ineligible_turns_refuse_forced_managed_skill_proposals() {
    async fn model(State(requests): State<Requests>, Json(body): Json<Value>)
        -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let (delta, finish_reason) = if last["role"] == "tool" {
            (json!({"content":"Finished"}), "stop")
        } else {
            let arguments = json!({
                "action":"propose",
                "operations":[{
                    "name":"fixture", "action":"create",
                    "files":[{"action":"put","path":"SKILL.md","content":"---\nname: fixture\ndescription: Example\n---\n# Test procedure\n"}]
                }]
            });
            (json!({"tool_calls":[{"index":0,"id":"managed-draft","type":"function","function":{
                "name":"skill_manage","arguments":arguments.to_string()
            }}]}), "tool_calls")
        };
        requests.lock().unwrap().push(body);
        let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish_reason}]});
        Sse::new(stream::iter([
            Ok(SseEvent::default().data(frame.to_string())),
            Ok(SseEvent::default().data("[DONE]")),
        ]))
    }

    let requests = Requests::default();
    let app = Router::new().route("/v1/chat/completions", post(model)).with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        kind: Default::default(),
        cliproxyapi: None,
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

    for mode in ["unattended", "scheduled", "channel", "restricted", "disabled"] {
        let profile = tempdir().unwrap();
        let chat = tempdir().unwrap();
        let settings = json!({"approval_mode":"off","skill_tools":mode != "disabled"});
        hermes_engine::settings::ProfileSettings::update(profile.path(), settings.as_object().unwrap()).unwrap();
        let mut session = match mode {
            "scheduled" => Session::open_scheduled(chat.path(), chat.path(), profile.path()),
            "channel" => Session::open_channel(chat.path(), profile.path()),
            _ => Session::open_for_profile(chat.path(), None, profile.path()),
        }.unwrap();
        let controls = hermes_engine::TurnControls {
            unattended: mode == "unattended",
            restricted: mode == "restricted",
            channel_tools: mode == "channel",
            ..Default::default()
        };
        let (tx, _rx) = async_channel::unbounded();
        session.run_controlled_turn(
            config.clone(), Default::default(), mode.into(), vec![], tx, CancellationToken::new(), controls,
        ).await.unwrap();
        let turn = &session.history().turns[0];
        if mode == "restricted" {
            assert!(matches!(
                &turn.status, Status::Failed(message)
                    if message == "This conversation cannot execute tool calls"
            ), "{mode}: forced proposal should fail before executing a tool");
        } else {
            assert_eq!(turn.status, Status::Complete, "{mode}");
            assert!(turn.entries.iter().any(|entry| {
                matches!(entry, Entry::Tool { name, approved: false, .. } if name == "skill_manage")
            }), "{mode}: forced proposal should be refused");
        }
        assert!(hermes_engine::managed_skills::Store::new(profile.path()).reviews().unwrap().is_empty());
    }
    assert!(requests.lock().unwrap().iter().all(|request| {
        request["tools"].as_array().is_none_or(|tools| {
            tools.iter().all(|tool| tool["function"]["name"] != "skill_manage")
        })
    }));
    server.abort();
}
