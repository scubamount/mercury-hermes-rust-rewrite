use super::*;
use crate::{Config, credentials::EndpointStore};
use axum::{Json, Router, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use std::sync::mpsc;

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{address}"), task)
}

#[tokio::test]
async fn independently_selected_targets_use_exact_saved_credentials_and_model_overrides() {
    let (chat_tx, chat_rx) = mpsc::channel();
    let (embed_tx, embed_rx) = mpsc::channel();
    let router = Router::new()
        .route(
            "/chat/v1/chat/completions",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    chat_tx.send((headers, body)).unwrap();
                    Json(json!({"choices":[{"message":{"content":"{\"accepted\":true}"}}]}))
                },
            ),
        )
        .route(
            "/embed/v1/embeddings",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    embed_tx.send((headers, body)).unwrap();
                    Json(json!({"model":"embedding-fixture","data":[
                        {"index":1,"embedding":[4.0,5.0,6.0]},
                        {"index":0,"embedding":[1.0,2.0,3.0]}
                    ]}))
                },
            ),
        );
    let (base, server) = serve(router).await;
    let profile = tempfile::tempdir().unwrap();
    let endpoints = EndpointStore::open(&profile.path().join("providers")).unwrap();
    endpoints
        .save(
            Some("other-at-same-scope"),
            "Different account at same scope",
            &Config {
                kind: Default::default(),
                cliproxyapi: None,
                base_url: format!("{base}/chat/v1"),
                model: "other-saved-model".into(),
                api_key: "other-secret".into(),
            },
        )
        .unwrap();
    let completion = endpoints
        .save(
            Some("completion"),
            "Completion fixture",
            &Config {
                kind: Default::default(),
                cliproxyapi: None,
                base_url: format!("{base}/chat/v1"),
                model: "saved-completion-model".into(),
                api_key: "completion-secret".into(),
            },
        )
        .unwrap();
    let embedding = endpoints
        .save(
            Some("embedding"),
            "Embedding fixture",
            &Config {
                kind: Default::default(),
                cliproxyapi: None,
                base_url: format!("{base}/embed/v1"),
                model: "saved-embedding-model".into(),
                api_key: "embedding-secret".into(),
            },
        )
        .unwrap();
    let chat = Config {
        kind: Default::default(),
        cliproxyapi: None,
        base_url: format!("{base}/unexpected/v1"),
        model: "chat-fixture".into(),
        api_key: "chat-secret".into(),
    };

    let completion_target = InferenceTarget::parse(&format!("endpoint:{}", completion.id)).unwrap();
    let embedding_target = InferenceTarget::parse(&format!("endpoint:{}", embedding.id)).unwrap();
    let completion = CompletionInference::open(
        profile.path(),
        &chat,
        &completion_target,
        Some("completion-override"),
        Some("low"),
    )
    .await
    .unwrap();
    assert_eq!(completion.route().model, "completion-override");
    assert_eq!(completion.route().provider, format!("{base}/chat/v1"));
    let embedding = EmbeddingInference::open(
        profile.path(),
        &embedding_target,
        Some("embedding-fixture"),
        3,
    )
    .await
    .unwrap();
    assert_eq!(embedding.route().model, "embedding-fixture");
    assert_eq!(embedding.route().provider, format!("{base}/embed/v1"));
    assert_eq!(embedding.dimensions(), 3);
    assert!(chat_rx.try_recv().is_err());
    assert!(embed_rx.try_recv().is_err());

    let other_profile = tempfile::tempdir().unwrap();
    assert!(
        CompletionInference::open(other_profile.path(), &chat, &completion_target, None, None)
            .await
            .is_err()
    );
    let parsed = completion
        .complete_json(
            "Return the requested object.",
            "A synthetic fixture request.",
            "fixture_result",
            &json!({"type":"object","properties":{"accepted":{"type":"boolean"}},"required":["accepted"],"additionalProperties":false}),
        )
        .await
        .unwrap();
    assert_eq!(parsed, json!({"accepted":true}));
    let vectors = embedding
        .embed(
            &[
                "first synthetic input".into(),
                "second synthetic input".into(),
            ],
            4096,
        )
        .await
        .unwrap();
    assert_eq!(vectors, vec![vec![1.0, 2.0, 3.0], vec![4.0, 5.0, 6.0]]);

    let (headers, body) = chat_rx.recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer completion-secret");
    assert_eq!(
        headers["user-agent"],
        concat!("HermesRust/", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(body["model"], "completion-override");
    assert_eq!(body["reasoning_effort"], "low");
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(
        body["messages"][0]["content"],
        "Return the requested object."
    );
    assert_eq!(
        body["response_format"]["json_schema"]["name"],
        "fixture_result"
    );

    let (headers, body) = embed_rx.recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer embedding-secret");
    assert_eq!(
        headers["user-agent"],
        concat!("HermesRust/", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(body["model"], "embedding-fixture");
    assert_eq!(
        body["input"],
        json!(["first synthetic input", "second synthetic input"])
    );
    assert_eq!(body["dimensions"], 3);

    assert!(
        embedding
            .embed(&["bounded synthetic input".into()], 16)
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn saved_completion_becomes_stale_after_cliproxyapi_billing_key_rotation() {
    let profile = tempfile::tempdir().unwrap();
    let endpoints = EndpointStore::open(&profile.path().join("providers")).unwrap();
    let mut settings = crate::cliproxyapi::CliproxyApiOptions::default();
    settings.billing = Some(crate::cliproxyapi::BillingGateway {
        base_url: "http://127.0.0.1:8318/v1".into(),
        api_key: "original-billing-key".into(),
    });
    let mut config = Config {
        kind: crate::ProviderKind::CliProxyApi,
        base_url: "http://127.0.0.1:8317/v1".into(),
        model: "fixture-model".into(),
        api_key: "source-client-key".into(),
        cliproxyapi: Some(std::sync::Arc::new(settings.clone())),
    };
    let saved = endpoints.save(None, "CLIProxyAPI", &config).unwrap();
    let target = InferenceTarget::Endpoint(saved.id.clone());
    let resolved = target.resolve(profile.path(), None, None).unwrap().config;
    let completion = CompletionInference(
        TaskProvider::open(resolved, Default::default()).await.unwrap(),
    );
    assert!(completion
        .matches_saved_endpoint(profile.path(), &saved.id, None)
        .unwrap());

    settings.billing.as_mut().unwrap().api_key = "rotated-billing-key".into();
    config.cliproxyapi = Some(std::sync::Arc::new(settings));
    endpoints.save(Some(&saved.id), &saved.name, &config).unwrap();
    assert!(!completion
        .matches_saved_endpoint(profile.path(), &saved.id, None)
        .unwrap());
}

#[tokio::test]
async fn chat_and_managed_account_targets_use_hermes_defaults_without_auth_at_bind() {
    let (tx, rx) = mpsc::channel();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                tx.send((headers, body)).unwrap();
                Json(json!({"choices":[{"message":{"content":"{}"}}]}))
            },
        ),
    );
    let (base, server) = serve(router).await;
    let profile = tempfile::tempdir().unwrap();
    let chat = Config {
        kind: Default::default(),
        cliproxyapi: None,
        base_url: format!("{base}/v1"),
        model: "chat-default".into(),
        api_key: "chat-fixture-key".into(),
    };
    let selected = InferenceTarget::parse("chat").unwrap();
    let completion = CompletionInference::open(profile.path(), &chat, &selected, None, None)
        .await
        .unwrap();
    assert_eq!(completion.route().model, "chat-default");
    assert!(rx.try_recv().is_err());
    completion
        .complete_json("system", "input", "result", &json!({"type":"object"}))
        .await
        .unwrap();
    let (headers, body) = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("complete_json must send its request");
    assert_eq!(headers["authorization"], "Bearer chat-fixture-key");
    assert_eq!(body["model"], "chat-default");
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("reasoning").is_none());

    assert!(
        EmbeddingInference::open(profile.path(), &selected, None, 3)
            .await
            .is_err()
    );
    for id in ["openai-codex", "qwen-oauth", "minimax-oauth", "xai-oauth"] {
        let key = format!("account:{id}");
        let account = InferenceTarget::parse(&key).unwrap();
        assert_eq!(account.key(), key);
        let expected = crate::accounts::provider(id).unwrap();
        let completion = CompletionInference::open(profile.path(), &chat, &account, None, None)
            .await
            .unwrap();
        assert_eq!(completion.route().model, expected.default_model);
        assert_eq!(completion.route().provider, expected.base_url);
    }
    let codex = InferenceTarget::parse("account:openai-codex").unwrap();
    assert!(
        EmbeddingInference::open(profile.path(), &codex, Some("not-embeddings"), 3)
            .await
            .is_err()
    );
    assert_eq!(
        InferenceTarget::parse("account:nous").unwrap().key(),
        "account:nous"
    );
    for invalid in [
        "account:anthropic",
        "account:claude-code",
        "account:unknown",
        "endpoint:",
        "chat:",
    ] {
        assert!(InferenceTarget::parse(invalid).is_err());
    }
    server.abort();
}

#[tokio::test]
async fn a_saved_go_endpoint_route_drives_structured_inference() {
    let (tx, rx) = mpsc::channel();
    let router = Router::new().route(
        "/anthropic/v1/messages",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                tx.send((headers, body)).unwrap();
                Json(json!({
                    "stop_reason":"end_turn",
                    "content":[{"type":"text","text":"{\"accepted\":true}"}]
                }))
            },
        ),
    );
    let (base, server) = serve(router).await;
    let profile = tempfile::tempdir().unwrap();
    let endpoints = EndpointStore::open(&profile.path().join("providers")).unwrap();
    let saved = endpoints
        .save(
            None,
            "OpenCode Go",
            &Config {
                kind: crate::ProviderKind::OpenCodeGo,
                cliproxyapi: None,
                base_url: base.clone(),
                model: "claude-sonnet-5-5".into(),
                api_key: "go-fixture-key".into(),
            },
        )
        .unwrap();
    endpoints
        .set_route(
            &saved.id,
            Some(&NativeRoute {
                protocol: Some("messages".into()),
                base_url: Some(format!("{base}/anthropic/v1")),
                reasoning_field: Some("reasoning_content".into()),
                reasoning_efforts: vec!["low".into(), "high".into()],
            }),
        )
        .unwrap();

    let chat = Config {
        kind: Default::default(),
        cliproxyapi: None,
        base_url: format!("{base}/unused/v1"),
        model: "unused".into(),
        api_key: String::new(),
    };
    let target = InferenceTarget::Endpoint(saved.id.clone());
    let completion = CompletionInference::with_route_options(
        profile.path(), &crate::inference::ProviderRoute::new(chat, None), &target, None, GenerationOptions::default(),
    )
    .await
    .unwrap();
    let parsed = completion
        .complete_json("system", "input", "result", &json!({"type":"object"}))
        .await
        .unwrap();
    assert_eq!(parsed["accepted"], true);
    let (headers, body) = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("complete_json must send its request");
    assert_eq!(headers["authorization"], "Bearer go-fixture-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(headers["x-opencode-session"].to_str().unwrap().starts_with("ses_"));
    assert_eq!(body["model"], "claude-sonnet-5-5");
    server.abort();
}

#[tokio::test]
async fn explicit_group_is_bound_to_completion_and_embedding_routes() {
    use crate::cliproxyapi::{BillingGateway, CliproxyApiOptions, GroupOverride};
    use std::sync::Arc;
    let home = tempfile::tempdir().unwrap();
    let mut settings = CliproxyApiOptions::default();
    settings.billing = Some(BillingGateway { base_url: "http://127.0.0.1:9001".into(), api_key: "global-key".into() });
    settings.groups.insert("team".into(), GroupOverride { billing_api_key: "team-key".into(), ..Default::default() });
    let config = Config { kind: crate::ProviderKind::CliProxyApi, base_url: "http://127.0.0.1:9000".into(), model: "model-a".into(), api_key: "source-key".into(), cliproxyapi: Some(Arc::new(settings)) };
    EndpointStore::open(&home.path().join("providers")).unwrap().save(Some("proxy"), "Proxy", &config).unwrap();
    let target = InferenceTarget::parse("endpoint:proxy:team").unwrap();
    assert_eq!(target.key(), "endpoint:proxy:team");
    let route = target.resolve(home.path(), None, Some("model-b")).unwrap();
    assert_eq!(route.endpoint_id.as_deref(), Some("proxy"));
    assert_eq!(route.group.as_deref(), Some("team"));
    assert_eq!(route.config.model, "model-b");
    let embedding = EmbeddingInference::open(home.path(), &target, Some("model-b"), 3).await.unwrap();
    assert_eq!(embedding.task.provider.options().provider_group.as_deref(), Some("team"));
    assert!(!embedding.route().provider.contains("team-key"));
    let ungrouped = EmbeddingInference::open(home.path(), &InferenceTarget::parse("endpoint:proxy").unwrap(), Some("model-b"), 3).await.unwrap();
    assert_ne!(embedding.route().provider, ungrouped.route().provider);
}

#[test]
fn catalog_route_can_be_resolved_before_model_selection() {
    let home = tempfile::tempdir().unwrap();
    let route = ProviderRoute::new(Config {
        kind: crate::ProviderKind::CliProxyApi,
        base_url: "http://127.0.0.1:9000".into(),
        model: String::new(),
        api_key: "source-key".into(),
        cliproxyapi: None,
    }, Some("team".into()));
    let selected = InferenceTarget::Chat.resolve_catalog(home.path(), Some(&route)).unwrap();
    assert_eq!(selected.group.as_deref(), Some("team"));
    assert!(selected.config.model.is_empty());
    assert!(InferenceTarget::Chat.resolve(home.path(), Some(&route), None).is_err());
    assert_eq!(InferenceTarget::Chat.resolve(home.path(), Some(&route), Some("model"))
        .unwrap().config.model, "model");
}

#[test]
fn effective_identity_distinguishes_destinations_without_leaking_route_data() {
    let config = Config { base_url: "http://127.0.0.1:9000/private/v1".into(), model: "model".into(), api_key: "secret".into(), ..Default::default() };
    let first = Provider::new_with_options(config.clone(), Default::default()).unwrap();
    let mut other = config;
    other.base_url = "http://127.0.0.1:9001/private/v1".into();
    let second = Provider::new_with_options(other, Default::default()).unwrap();
    let first = effective_identity(&first);
    let second = effective_identity(&second);
    assert_ne!(first.provider, second.provider);
    assert!(!first.provider.contains("secret"));
    assert_eq!(first.model, "model");
}
