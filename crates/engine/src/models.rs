//! Read-only model discovery and supported request options for native providers.
use crate::{Config, ProviderKind, accounts, portal, provider::Provider};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

mod cliproxyapi;
pub use cliproxyapi::{
    ConfiguredEndpoint, ModelRoute, ProviderCatalog, catalog_storage_root, cliproxyapi_command_enabled,
    cliproxyapi_credential_variables,
    configured_cliproxyapi, group_label as provider_group_label, identity as cliproxyapi_scope, register_cliproxyapi,
};
pub use cliproxyapi::{
    command as run_cliproxyapi_command, endpoint_key as cliproxyapi_endpoint_key, report as cliproxyapi_status,
    management_root as cliproxyapi_management_root,
};
pub(crate) use cliproxyapi::{cliproxyapi_fallbacks, context_length as cliproxyapi_context_length, resolve_route as resolve_cliproxyapi_route};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_groups: Vec<String>,
    /// A separate billing key may list this model only inside a group.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_pdf: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_structured_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
    pub context_length: Option<u64>,
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub supported_parameters: Vec<String>,
    #[serde(default)]
    pub free: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub group_metadata: BTreeMap<String, ModelMetadata>,
}
impl Model {
    pub fn supports(&self, parameter: &str) -> bool {
        self.supported_parameters
            .iter()
            .any(|name| name == parameter)
    }

    pub fn for_provider_group(mut self, group: Option<&str>) -> Self {
        if let Some(metadata) = group.and_then(|group| self.group_metadata.get(group)).cloned() {
            metadata.apply(&mut self);
        }
        self
    }
}

/// Published model capabilities. An absent field has no claim about support.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMetadata {
    pub context_length: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub supports_vision: Option<bool>,
    pub supports_pdf: Option<bool>,
    pub supports_structured_output: Option<bool>,
    pub supports_tools: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub reasoning_efforts: Option<Vec<String>>,
    pub model_family: Option<String>,
}

impl From<&Model> for ModelMetadata {
    fn from(model: &Model) -> Self {
        Self {
            context_length: model.context_length,
            max_output_tokens: model.max_output_tokens,
            supports_vision: model.supports_vision,
            supports_pdf: model.supports_pdf,
            supports_structured_output: model.supports_structured_output,
            supports_tools: model.supports_tools,
            supports_reasoning: model.supports_reasoning.or_else(|| {
                (model.supports("reasoning") || model.supports("reasoning_effort")).then_some(true)
            }),
            reasoning_efforts: (!model.reasoning_efforts.is_empty())
                .then(|| model.reasoning_efforts.clone()),
            model_family: model.model_family.clone(),
        }
    }
}

impl ModelMetadata {
    pub fn merge(&mut self, preferred: Self) {
        self.context_length = preferred.context_length.or(self.context_length);
        self.max_output_tokens = preferred.max_output_tokens.or(self.max_output_tokens);
        self.supports_vision = preferred.supports_vision.or(self.supports_vision);
        self.supports_pdf = preferred.supports_pdf.or(self.supports_pdf);
        self.supports_structured_output =
            preferred.supports_structured_output.or(self.supports_structured_output);
        self.supports_tools = preferred.supports_tools.or(self.supports_tools);
        self.supports_reasoning = preferred.supports_reasoning.or(self.supports_reasoning);
        if let Some(efforts) = preferred.reasoning_efforts {
            self.reasoning_efforts = Some(efforts);
        }
        if let Some(family) = preferred.model_family {
            self.model_family = Some(family);
        }
    }

    pub fn efforts(&self) -> &[String] {
        if self.supports_reasoning == Some(false) {
            &[]
        } else {
            self.reasoning_efforts.as_deref().unwrap_or_default()
        }
    }

    pub fn apply(&self, model: &mut Model) {
        model.context_length = self.context_length;
        model.max_output_tokens = self.max_output_tokens;
        model.supports_vision = self.supports_vision;
        model.supports_pdf = self.supports_pdf;
        model.supports_structured_output = self.supports_structured_output;
        model.supports_tools = self.supports_tools;
        model.supports_reasoning = self.supports_reasoning.or_else(|| {
            (!self.efforts().is_empty()).then_some(true)
        });
        model.model_family.clone_from(&self.model_family);
        model.reasoning_efforts = self.efforts().to_vec();
        if model.supports_reasoning == Some(true) && !model.supports("reasoning_effort") {
            model.supported_parameters.push("reasoning_effort".into());
        } else if model.supports_reasoning != Some(true) {
            model.supported_parameters.retain(|name| {
                !matches!(name.as_str(), "reasoning" | "reasoning_effort")
            });
        }
        if model.max_output_tokens.is_some() && !model.supports("max_tokens") {
            model.supported_parameters.push("max_tokens".into());
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationOptions {
    pub temperature: Option<f64>,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
    /// Optional provider group for a CLIProxyAPI model, carried with queued session settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_group: Option<String>,
    #[serde(default)] pub fast:bool,
    #[serde(default)]
    pub reasoning_object: bool,
    #[serde(default)]
    pub max_completion_tokens: bool,
}
impl GenerationOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.provider_group.as_deref().is_none_or(crate::cliproxyapi::valid_group),
            "Invalid CLIProxyAPI group"
        );
        if let Some(value) = self.temperature {
            ensure!(
                value.is_finite() && (0.0..=2.0).contains(&value),
                "Temperature must be between 0 and 2"
            );
        }
        if let Some(value) = self.max_output_tokens {
            ensure!(
                (1..=1_048_576).contains(&value),
                "Maximum output tokens must be between 1 and 1,048,576"
            );
        }
        if let Some(value) = &self.reasoning_effort {
            ensure!(
                ["none", "minimal", "low", "medium", "high", "xhigh","max","ultra"].contains(&value.as_str()),
                "Unsupported reasoning effort"
            );
        }
        Ok(())
    }
    pub(crate) fn apply(&self, body: &mut Value, anthropic: bool) -> Result<()> {
        self.validate()?;
        if self.fast && !anthropic{body["service_tier"]=json!("priority");}
        if let Some(value) = self.temperature {
            if anthropic {
                ensure!(
                    value <= 1.0,
                    "Anthropic temperature must be between 0 and 1"
                );
            }
            body["temperature"] = json!(value);
        }
        if let Some(value) = self.max_output_tokens {
            body[if !anthropic && self.max_completion_tokens {
                "max_completion_tokens"
            } else {
                "max_tokens"
            }] = json!(value);
        }
        if let Some(value) = &self.reasoning_effort {
            ensure!(
                !anthropic,
                "Native Anthropic reasoning configuration is not supported by this model control"
            );
            let value=if value=="ultra"{"max"}else{value.as_str()};
            if self.reasoning_object && value=="none"{body["reasoning"]=json!({"enabled":false});}
            else if self.reasoning_object {
                body["reasoning"] = json!({"effort":value});
            } else {
                body["reasoning_effort"] = json!(value);
            }
        }
        Ok(())
    }

    pub(crate) fn apply_responses(&self, body: &mut Value) -> Result<()> {
        self.validate()?;
        if let Some(value) = self.max_output_tokens {
            body["max_output_tokens"] = json!(value);
        }
        if let Some(effort) = &self.reasoning_effort {
            let effort = if effort == "ultra" { "max" } else { effort };
            body["reasoning"] = json!({"effort": effort});
        }
        Ok(())
    }
}

/// The last successful CLIProxyAPI listing for this endpoint and credential.
pub fn cached_catalog(config: &Config) -> Option<Vec<Model>> {
    cliproxyapi::cached_catalog(config)
}

/// GET /models only: selecting or inspecting a model never invokes inference.
pub async fn discover(config: Config) -> Result<Vec<Model>> {
    list_catalog(config, true).await
}

/// List available models, observing the CLIProxyAPI catalog TTL unless refreshed explicitly.
pub async fn list_catalog(config: Config, refresh: bool) -> Result<Vec<Model>> {
    let config = catalog_config(config, accounts::access_token).await?;
    let kind = config.kind;
    let provider = Provider::for_catalog(config)?;
    if kind == ProviderKind::CliProxyApi {
        return cliproxyapi::discover(&provider, refresh).await;
    }
    discover_catalog(provider.catalog_requests()?, |_, _| None).await
}

async fn catalog_config<F, Fut>(config: Config, token: F) -> Result<Config>
where
    F: FnOnce(&'static str) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let mut config = config;
    if config.model.trim().is_empty() {
        config.model = "catalog-discovery".into();
    }
    config.validate()?;
    if config.kind == ProviderKind::CliProxyApi {
        return Ok(config);
    }
    accounts::resolve_with(portal::catalog_credentials(config).await?, token).await
}

/// Read a bounded provider catalog using the provider's grouping rule.
pub async fn discover_catalog(
    requests: Vec<reqwest::RequestBuilder>,
    group: impl Fn(&str, Option<&str>) -> Option<String>,
) -> Result<Vec<Model>> {
    for request in requests {
        let models = read_catalog_response(request, &group, false).await?;
        if !models.is_empty() {
            return Ok(models);
        }
    }
    anyhow::bail!("Provider returned an empty model catalog")
}

/// Read one authoritative catalog. A valid listing may contain no models.
pub async fn read_catalog(
    request: reqwest::RequestBuilder,
    group: impl Fn(&str, Option<&str>) -> Option<String>,
) -> Result<Vec<Model>> {
    read_catalog_response(request, &group, true).await
}

async fn read_catalog_response(
    request: reqwest::RequestBuilder,
    group: &impl Fn(&str, Option<&str>) -> Option<String>,
    authoritative: bool,
) -> Result<Vec<Model>> {
    let mut models = Vec::new();
    let mut total_bytes = 0;
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut page = request.try_clone().context("Cannot repeat a model catalog request")?;
        if let Some(after) = &cursor { page = page.query(&[("after_id", after)]); }
        let mut response = page
            .send()
            .await
            .map_err(|_| anyhow!("Could not reach the provider model catalog"))?;
        ensure!(
            response.status().is_success(),
            "Model discovery returned HTTP {}; check this provider's connection and credentials",
            response.status()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("Model catalog download was interrupted"))?
        {
            ensure!(
                total_bytes + bytes.len() + chunk.len() <= 16 * 1_048_576,
                "Model catalog exceeded the maximum size"
            );
            bytes.extend_from_slice(&chunk);
        }
        let value: Value =
            serde_json::from_slice(&bytes).context("Provider returned an invalid model catalog")?;
        let entries = if authoritative {
            value.get("data").or_else(|| value.get("models")).and_then(Value::as_array)
        } else {
            value.get("data").and_then(Value::as_array)
                .or_else(|| value.get("models").and_then(Value::as_array))
        }.context("Provider returned no model list")?;
        total_bytes += bytes.len();
        models.extend(catalog_entries(entries, group, authoritative)?);
        ensure!(models.len() <= 20_000, "Model catalog exceeded the model limit");
        if value["has_more"] != true { break; }
        let next = value["last_id"].as_str().filter(|id| !id.is_empty()).context("Missing model catalog cursor")?;
        ensure!(seen.len() < 256 && seen.insert(next.to_owned()), "Invalid model catalog pagination");
        cursor = Some(next.to_owned());
    }
    let mut ids = HashSet::new();
    models.retain(|model| ids.insert(model.id.clone()));
    models.sort_by_cached_key(|model| (model.name.to_lowercase(), model.id.clone()));
    Ok(models)
}

fn catalog_entries(
    entries: &[Value],
    group: &impl Fn(&str, Option<&str>) -> Option<String>,
    authoritative: bool,
) -> Result<Vec<Model>> {
    let mut models = Vec::new();
    let mut valid_list = entries.is_empty();
    for entry in entries.iter().take(20_000) {
        let Some(id) = entry
            .get("id")
            .or_else(|| entry.get("slug"))
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty() && id.len() <= 1024)
        else {
            continue;
        };
        valid_list = true;
        if entry.get("visibility").and_then(Value::as_str).is_some_and(|value| {
            value.eq_ignore_ascii_case("hide") || value.eq_ignore_ascii_case("hidden")
        }) {
            continue;
        }
        let provider_groups = group(id, entry["owned_by"].as_str()).into_iter().collect();
        let mut supported_parameters: Vec<String> = entry
            .get("supported_parameters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|name| name.len() < 128)
            .map(str::to_owned)
            .collect();
        if entry.get("supported_reasoning_levels").and_then(Value::as_array)
            .is_some_and(|levels| levels.iter().any(|level| level["effort"].is_string()))
            && !supported_parameters.iter().any(|parameter| parameter == "reasoning")
        {
            supported_parameters.push("reasoning".into());
        }
        let zero = |key: &str| {
            entry
                .pointer(&format!("/pricing/{key}"))
                .and_then(|v| {
                    v.as_str()
                        .and_then(|v| v.parse::<f64>().ok())
                        .or_else(|| v.as_f64())
                })
                .is_some_and(|value| value == 0.0)
        };
        models.push(Model {
            id: id.into(),
            name: entry
                .get("display_name")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .filter(|name| name.len() < 2048)
                .unwrap_or(id)
                .into(),
            provider_groups,
            context_length: entry
                .get("context_length")
                .or_else(|| entry.get("max_input_tokens"))
                .or_else(|| entry.get("context_window"))
                .and_then(Value::as_u64),
            max_output_tokens: entry
                .pointer("/top_provider/max_completion_tokens")
                .or_else(|| entry.get("max_output_tokens"))
                .and_then(Value::as_u64),
            supported_parameters,
            free: zero("prompt") && zero("completion"),
            ..Model::default()
        });
    }
    ensure!(!authoritative || valid_list, "Provider returned an invalid model list");
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovery_reads_later_pages_and_returns_each_model_id_once() {
        use axum::{extract::Query, Json, Router, routing::get};
        let app = Router::new().route("/v1/models", get(|Query(query): Query<std::collections::HashMap<String,String>>| async move {
            if query.get("after_id").is_some_and(|id| id == "same") {
                Json(json!({"data":[{"id":"last"},{"id":"same","name":"Gamma"}],"has_more":false}))
            } else {
                Json(json!({"data":[{"id":"same","name":"Alpha"},{"id":"middle","name":"Beta"}],"has_more":true,"last_id":"same"}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config { base_url:format!("http://{}/v1",listener.local_addr().unwrap()), model:"fixture".into(), api_key:String::new(), kind:Default::default(), cliproxyapi:None };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let rows = discover(config).await.unwrap();
        assert_eq!(rows.iter().filter(|model| model.id == "same").count(), 1);
        assert!(rows.iter().any(|model| model.id == "last"));
        server.abort();
    }

    #[tokio::test]
    async fn managed_catalog_configuration_resolves_account_tokens() {
        for account in accounts::CATALOG.iter().filter(|account| accounts::for_base_url(account.base_url).is_some()) {
            let config = catalog_config(Config {
                kind: Default::default(),
                cliproxyapi: None,
                base_url: account.base_url.into(), model: String::new(), api_key: String::new(),
            }, |selected| {
                assert_eq!(selected, account.id);
                std::future::ready(Ok("catalog-fixture-token".into()))
            }).await.unwrap();
            let provider = Provider::new_with_options(config, GenerationOptions::default()).unwrap();
            for request in provider.catalog_requests().unwrap() {
                let request = request.build().unwrap();
                assert_eq!(request.headers()["authorization"], "Bearer catalog-fixture-token");
                assert_eq!(request.method(), reqwest::Method::GET);
                assert!(request.body().is_none());
            }
        }
    }

    #[tokio::test]
    async fn catalog_discovery_reads_native_rows_without_running_inference() {
        use axum::{Json, Router, http::HeaderMap, routing::get};

        let app = Router::new().route("/v1/models", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer catalog-fixture-token");
            Json(json!({"models":[
                {"slug":"subscription-fixture-model", "display_name":"Subscription fixture",
                 "context_window":262144, "supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
                {"slug":"hidden-fixture-model", "visibility":"hide"},
                {"id":"compatible-fixture-model", "name":"Compatible fixture", "context_length":8192,
                 "supported_parameters":["temperature"], "pricing":{"prompt":"0","completion":"0"}}
            ]}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let catalog = discover(Config {
            kind: Default::default(),
            cliproxyapi: None,
            base_url: format!("http://{address}/v1/chat/completions"),
            model: String::new(),
            api_key: "catalog-fixture-token".into(),
        }).await.unwrap();
        assert_eq!(catalog.len(), 2);
        let native = catalog.iter().find(|model| model.id == "subscription-fixture-model").unwrap();
        assert_eq!(native.name, "Subscription fixture");
        assert_eq!(native.context_length, Some(262144));
        assert!(native.supports("reasoning"));
        let compatible = catalog.iter().find(|model| model.id == "compatible-fixture-model").unwrap();
        assert!(compatible.supports("temperature"));
        assert!(compatible.free);
        server.abort();
    }

    #[tokio::test]
    async fn catalog_compatibility_fallback_stays_on_the_selected_route() {
        use axum::{Json, Router, extract::Query, http::HeaderMap, routing::get};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        let seen = Arc::new(AtomicUsize::new(0));
        let calls = seen.clone();
        let app = Router::new().route("/subscription/models", get(move |headers: HeaderMap, Query(query): Query<std::collections::HashMap<String, String>>| {
            let calls = calls.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer catalog-fixture-token");
                let index = calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(query["client_version"], if index == 0 { "99.0.0" } else { "0.0.0" });
                Json(if index == 0 { json!({"models":[]}) } else { json!({"models":[{"slug":"fallback-fixture-model"}]}) })
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let client = reqwest::Client::new();
        let requests = ["99.0.0", "0.0.0"].iter().map(|version| {
            client.get(format!("http://{address}/subscription/models"))
                .query(&[("client_version", version)])
                .bearer_auth("catalog-fixture-token")
        }).collect();
        let catalog = discover_catalog(requests, |_, _| None).await.unwrap();
        assert_eq!(catalog[0].id, "fallback-fixture-model");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn catalog_failures_do_not_retry_the_compatibility_request() {
        use axum::{Router, extract::Query, http::StatusCode, routing::get};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        let seen = Arc::new(AtomicUsize::new(0));
        let calls = seen.clone();
        let app = Router::new().route("/models", get(move |Query(query): Query<std::collections::HashMap<String, u16>>| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                (StatusCode::from_u16(query["status"]).unwrap(), "fixture failure")
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let client = reqwest::Client::new();
        for status in [401, 429, 503] {
            seen.store(0, Ordering::SeqCst);
            let requests = vec![
                client.get(format!("http://{address}/models?status={status}")),
                client.get(format!("http://{address}/models?status=200")),
            ];
            let error = discover_catalog(requests, |_, _| None).await.unwrap_err().to_string();
            assert!(error.contains(&format!("HTTP {status}")));
            assert_eq!(seen.load(Ordering::SeqCst), 1);
        }
        // A framing failure also must not turn into another catalog request.
        seen.store(0, Ordering::SeqCst);
        let requests = vec![
            client.get(format!("http://{address}/models?status=200")),
            client.get(format!("http://{address}/models?status=200")),
        ];
        assert!(discover_catalog(requests, |_, _| None).await.is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        server.abort();
    }

    fn body(options: GenerationOptions) -> Value {
        let mut body = json!({"model": "m"});
        options.apply(&mut body, false).unwrap();
        body
    }
    #[test]
    #[test]
    fn every_effort_level_has_a_defined_wire_value_on_each_wire() {
        // The desktop offers none..ultra. Whatever is picked must reach the request with a defined
        // value on all three wires, and the two internal levels above high must both clamp (ultra
        // is internal, so no declared wire set may carry it).
        for (level, wire) in [
            ("none", "none"), ("minimal", "minimal"), ("low", "low"), ("medium", "medium"),
            ("high", "high"), ("xhigh", "xhigh"), ("max", "max"), ("ultra", "max"),
        ] {
            let chat = body(GenerationOptions { reasoning_effort: Some(level.into()), ..Default::default() });
            assert_eq!(chat["reasoning_effort"], wire, "chat wire, {level}");
            let object = body(GenerationOptions { reasoning_effort: Some(level.into()), reasoning_object: true, ..Default::default() });
            // `none` is the one level that becomes an explicit disable on the object wire.
            let expected = if level == "none" { json!({"enabled": false}) } else { json!({"effort": wire}) };
            assert_eq!(object["reasoning"], expected, "object wire, {level}");
            let mut responses = serde_json::json!({});
            GenerationOptions { reasoning_effort: Some(level.into()), ..Default::default() }.apply_responses(&mut responses).unwrap();
            assert_eq!(responses["reasoning"], json!({"effort": wire}), "responses wire, {level}");
        }
        // No declared wire value is the internal level.
        for level in ["none","minimal","low","medium","high","xhigh","max","ultra"] {
            let chat = body(GenerationOptions { reasoning_effort: Some(level.into()), ..Default::default() });
            assert_ne!(chat["reasoning_effort"], "ultra", "ultra is internal");
        }
        // An unknown level is refused rather than sent.
        assert!(GenerationOptions { reasoning_effort: Some("turbo".into()), ..Default::default() }.validate().is_err());
    }

    fn picked_effort_reaches_the_request() {
        let high = GenerationOptions { reasoning_effort: Some("high".into()), ..Default::default() };
        assert_eq!(body(high.clone())["reasoning_effort"], "high");
        assert_eq!(body(GenerationOptions { reasoning_object: true, ..high })["reasoning"], json!({"effort": "high"}));
        // Ultra is clamped to the strongest wire level, and Thinking off disables reasoning.
        assert_eq!(body(GenerationOptions { reasoning_effort: Some("ultra".into()), ..Default::default() })["reasoning_effort"], "max");
        assert_eq!(body(GenerationOptions { reasoning_effort: Some("none".into()), reasoning_object: true, ..Default::default() })["reasoning"], json!({"enabled": false}));
        assert!(body(GenerationOptions::default()).get("reasoning_effort").is_none());
    }
}
