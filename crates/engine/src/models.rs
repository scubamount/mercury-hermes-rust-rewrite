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
    /// Catalog model kind: `chat`, `decision`, `embedding`, `image`, and so on.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub model_type: Option<String>,
    /// The protocol OpenCode serves natively for this model, when the catalog says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_api: Option<String>,
    /// Per-protocol native endpoints and compatibility notes from the catalog.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub api: BTreeMap<String, ModelApi>,
    /// OpenCode Go plan metadata, when this catalog is the Go gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go: Option<GoModelInfo>,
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

    pub fn is_chat(&self) -> bool {
        self.model_type.as_deref().is_none_or(|kind| kind == "chat")
    }

    pub fn reasoning_field(&self, protocol: &str) -> Option<&str> {
        self.api
            .get(protocol)
            .and_then(|api| api.compatibility.reasoning_field.as_deref())
    }

    pub fn for_provider_group(mut self, group: Option<&str>) -> Self {
        if let Some(metadata) = group.and_then(|group| self.group_metadata.get(group)).cloned() {
            metadata.apply(&mut self);
        }
        self
    }
}

/// One entry in a catalog model's `api` map. `base_url` is the native endpoint base;
/// `compatibility.reasoning_field` names the wire field that carries reasoning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelApi {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default)]
    pub compatibility: ModelCompatibility,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCompatibility {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
}

/// OpenCode Go plan metadata. These are policy facts, not capability claims.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoModelInfo {
    /// Monthly usage weight per Go plan, keyed by plan (`go`, `go-plus`, `go-teams`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub monthly_usage: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub training: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zdr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limited_regions: Option<bool>,
}

/// The three OpenCode Go usage windows returned by `GET {base}/v1/usage`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GoUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling: Option<GoUsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly: Option<GoUsageWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly: Option<GoUsageWindow>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GoUsageWindow {
    /// `ok` or `rate-limited`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Whole percent used, 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    /// When the window resets, as ISO 8601.
    #[serde(default, rename = "resetsAt", skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

impl GoUsageWindow {
    pub fn limited(&self) -> bool {
        self.status.as_deref().is_some_and(|status| status.eq_ignore_ascii_case("rate-limited"))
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

/// The provider-native route chosen for one model: the wire protocol, the catalog's base URL,
/// and the reasoning field/efforts the catalog declares for that protocol. It is persisted with
/// the saved endpoint so sessions created without desktop options still route natively.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRoute {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
}

impl NativeRoute {
    pub fn is_empty(&self) -> bool {
        self.protocol.is_none()
            && self.base_url.is_none()
            && self.reasoning_field.is_none()
            && self.reasoning_efforts.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(protocol) = &self.protocol {
            ensure!(
                !protocol.is_empty()
                    && protocol.len() <= 64
                    && protocol.chars().all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-')),
                "Unsupported provider protocol"
            );
        }
        if let Some(url) = &self.base_url {
            ensure!(!url.chars().any(char::is_control) && url.len() <= 2048, "Invalid provider base URL");
        }
        if let Some(field) = &self.reasoning_field {
            ensure!(
                !field.is_empty()
                    && field.len() <= 64
                    && field.chars().all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-')),
                "Invalid reasoning field"
            );
        }
        ensure!(self.reasoning_efforts.len() <= 32, "Too many reasoning efforts");
        for effort in &self.reasoning_efforts {
            ensure!(
                ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"].contains(&effort.as_str()),
                "Unsupported reasoning effort"
            );
        }
        Ok(())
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
    /// The native protocol chosen for this model (`chat-completions`, `responses`, or
    /// `messages`). Persisted with the model options; `None` falls back to Chat Completions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_protocol: Option<String>,
    /// The catalog's native base URL for the chosen protocol, when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    /// The catalog field that carries reasoning text for Chat Completions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
    /// The catalog's supported reasoning efforts for the selected model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
    /// OpenCode Go conversation identity for `x-opencode-session`. Runtime data only: it is
    /// derived per conversation and never serialized with saved options or turn records.
    #[serde(skip)]
    #[doc(hidden)]
    pub session_id: String,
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
        self.native_route().validate()
    }

    /// The native route this option set applies to the selected model.
    pub fn native_route(&self) -> NativeRoute {
        NativeRoute {
            protocol: self.api_protocol.clone(),
            base_url: self.api_base_url.clone(),
            reasoning_field: self.reasoning_field.clone(),
            reasoning_efforts: self.reasoning_efforts.clone(),
        }
    }

    /// Replace the native route fields as one unit.
    pub fn set_native_route(&mut self, route: &NativeRoute) {
        self.api_protocol.clone_from(&route.protocol);
        self.api_base_url.clone_from(&route.base_url);
        self.reasoning_field.clone_from(&route.reasoning_field);
        self.reasoning_efforts.clone_from(&route.reasoning_efforts);
    }

    /// Fill native route fields that are absent, keeping an explicit per-session choice.
    /// A route for a different protocol never overwrites the session's selected protocol.
    pub fn fill_native_route(&mut self, route: &NativeRoute) {
        if route.is_empty() {
            return;
        }
        if self.api_protocol.is_none() {
            self.set_native_route(route);
            return;
        }
        if self.api_protocol == route.protocol {
            if self.api_base_url.is_none() {
                self.api_base_url.clone_from(&route.base_url);
            }
            if self.reasoning_field.is_none() {
                self.reasoning_field.clone_from(&route.reasoning_field);
            }
            if self.reasoning_efforts.is_empty() {
                self.reasoning_efforts.clone_from(&route.reasoning_efforts);
            }
        }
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

/// Read the OpenCode Go usage meters. This is a plain authenticated GET and never runs
/// inference.
pub async fn opencode_go_usage(config: Config) -> Result<GoUsage> {
    ensure!(config.kind.is_opencode_go(), "OpenCode Go usage is only available for OpenCode Go");
    let provider = Provider::for_catalog(config)?;
    provider.opencode_go_usage().await
}

const GO_LIMIT_TTL: std::time::Duration = std::time::Duration::from_secs(300);

fn cached_go_limit_is_fresh(at: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(at) < GO_LIMIT_TTL
}

/// The catalog's `limit.output` for a Go model. The lookup is cached briefly so the
/// per-turn output clamp does not add a catalog request to every message.
pub(crate) async fn opencode_go_output_limit(config: &Config) -> Option<u64> {
    static LIMITS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<(String, String), (std::time::Instant, Option<u64>)>>,
    > = std::sync::LazyLock::new(Default::default);
    let key = (config.base_url.clone(), config.model.clone());
    if let Ok(limits) = LIMITS.lock()
        && let Some((at, limit)) = limits.get(&key)
        && cached_go_limit_is_fresh(*at, std::time::Instant::now())
    {
        return *limit;
    }
    let limit = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        discover(config.clone()),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .and_then(|models| models.into_iter().find(|model| model.id == config.model))
    .and_then(|model| model.max_output_tokens);
    if let Ok(mut limits) = LIMITS.lock() {
        limits.insert(key, (std::time::Instant::now(), limit));
    }
    limit
}

/// List available models, observing the CLIProxyAPI catalog TTL unless refreshed explicitly.
pub async fn list_catalog(config: Config, refresh: bool) -> Result<Vec<Model>> {
    let config = catalog_config(config, accounts::access_token).await?;
    let kind = config.kind;
    let provider = Provider::for_catalog(config)?;
    if kind == ProviderKind::CliProxyApi {
        return cliproxyapi::discover(&provider, refresh).await;
    }
    discover_catalog(kind, provider.catalog_requests()?, |_, _| None).await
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
    kind: ProviderKind,
    requests: Vec<reqwest::RequestBuilder>,
    group: impl Fn(&str, Option<&str>) -> Option<String>,
) -> Result<Vec<Model>> {
    for request in requests {
        let models = read_catalog_response(kind, request, &group, false).await?;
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
    read_catalog_response(ProviderKind::Auto, request, &group, true).await
}

/// A model-catalog request failed. Discovery is a read-only capability check rather than an
/// inference attempt, so an HTTP 401 from a catalog must never make the inference fallback path
/// treat the selected provider as unavailable and switch models.
#[derive(Debug)]
pub(crate) struct CatalogFailure(anyhow::Error);

impl std::fmt::Display for CatalogFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for CatalogFailure {}

async fn read_catalog_response(
    kind: ProviderKind,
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
        if !response.status().is_success() {
            // Use the same entitlement mapping as inference so Discover models reports an
            // uncovered key or plan verbatim instead of a generic credential hint.
            return Err(CatalogFailure(crate::provider::http_error(response, true, kind).await).into());
        }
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
        let capabilities = entry.get("capabilities").filter(|value| value.is_object());
        let reasoning = capabilities.and_then(|capabilities| capabilities.get("reasoning"));
        let reasoning_efforts: Vec<String> = reasoning
            .and_then(|reasoning| reasoning.get("effort"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|effort| matches!(*effort, "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"))
            .map(str::to_owned)
            .collect();
        let supports_reasoning = reasoning
            .and_then(|reasoning| reasoning.get("supported").and_then(Value::as_bool))
            .or_else(|| {
                reasoning
                    .and_then(|reasoning| reasoning.get("toggle").and_then(Value::as_bool))
                    .filter(|toggle| *toggle)
            })
            .or_else(|| (!reasoning_efforts.is_empty()).then_some(true));
        if entry.get("supported_reasoning_levels").and_then(Value::as_array)
            .is_some_and(|levels| levels.iter().any(|level| level["effort"].is_string()))
            && !supported_parameters.iter().any(|parameter| parameter == "reasoning")
        {
            supported_parameters.push("reasoning".into());
        }
        if supports_reasoning == Some(true)
            && !supported_parameters.iter().any(|parameter| matches!(parameter.as_str(), "reasoning" | "reasoning_effort"))
        {
            supported_parameters.push("reasoning_effort".into());
        }
        if capabilities
            .and_then(|capabilities| capabilities.get("temperature"))
            .and_then(Value::as_bool)
            == Some(true)
            && !supported_parameters.iter().any(|parameter| parameter == "temperature")
        {
            supported_parameters.push("temperature".into());
        }
        let inputs: Vec<&str> = entry
            .pointer("/modalities/input")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let modalities_known = !inputs.is_empty();
        // Catalogs spell these either as a bare family (`image`, `pdf`) or as a MIME type
        // (`image/png`, `application/pdf`). Accept both shapes.
        let supports_vision = modalities_known.then(|| {
            inputs.iter().any(|kind| matches!(*kind, "image") || kind.starts_with("image/"))
        });
        let supports_pdf = modalities_known.then(|| {
            inputs.iter().any(|kind| matches!(*kind, "pdf" | "application/pdf"))
        });
        let supports_tools = capabilities
            .and_then(|capabilities| capabilities.pointer("/tools/supported"))
            .and_then(Value::as_bool);
        let supports_structured_output = capabilities
            .and_then(|capabilities| capabilities.get("structured_output"))
            .and_then(Value::as_bool);
        let max_output_tokens = entry
            .pointer("/top_provider/max_completion_tokens")
            .or_else(|| entry.get("max_output_tokens"))
            .or_else(|| entry.pointer("/limit/output"))
            .and_then(Value::as_u64);
        if max_output_tokens.is_some()
            && !supported_parameters.iter().any(|parameter| matches!(parameter.as_str(), "max_tokens" | "max_completion_tokens"))
        {
            supported_parameters.push("max_tokens".into());
        }
        let api: BTreeMap<String, ModelApi> = entry
            .get("api")
            .and_then(Value::as_object)
            .map(|entries| {
                entries
                    .iter()
                    .map(|(protocol, spec)| {
                        let base_url = spec.get("base_url").and_then(Value::as_str).map(str::to_owned);
                        let reasoning_field = spec
                            .pointer("/compatibility/reasoning_field")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        (
                            protocol.clone(),
                            ModelApi {
                                base_url,
                                compatibility: ModelCompatibility { reasoning_field },
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let go = entry.get("go").filter(|value| value.is_object()).map(|go| GoModelInfo {
            monthly_usage: go
                .get("monthly_usage")
                .and_then(Value::as_object)
                .map(|usage| {
                    usage
                        .iter()
                        .filter_map(|(plan, value)| value.as_u64().map(|value| (plan.clone(), value)))
                        .collect()
                })
                .unwrap_or_default(),
            training: go.get("training").and_then(Value::as_bool),
            zdr: go.get("zdr").and_then(Value::as_bool),
            limited_regions: go.get("limited_regions").and_then(Value::as_bool),
        });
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
            model_type: entry
                .get("type")
                .and_then(Value::as_str)
                .filter(|kind| kind.len() < 64)
                .map(str::to_owned),
            recommended_api: entry
                .get("recommended_api")
                .and_then(Value::as_str)
                .filter(|api| api.len() < 64)
                .map(str::to_owned),
            api,
            go,
            supports_vision,
            supports_pdf,
            supports_structured_output,
            supports_tools,
            supports_reasoning,
            model_family: entry
                .get("family")
                .and_then(Value::as_str)
                .filter(|family| family.len() < 128)
                .map(str::to_owned),
            reasoning_efforts,
            context_length: entry
                .get("context_length")
                .or_else(|| entry.get("max_input_tokens"))
                .or_else(|| entry.get("context_window"))
                .or_else(|| entry.pointer("/limit/context"))
                .and_then(Value::as_u64),
            max_output_tokens,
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

    #[test]
    fn a_default_native_route_is_empty() {
        assert!(NativeRoute::default().is_empty());
        assert!(!NativeRoute { reasoning_efforts: vec!["low".into()], ..Default::default() }.is_empty());
    }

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
        let catalog = discover_catalog(ProviderKind::Auto, requests, |_, _| None).await.unwrap();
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
            let error = discover_catalog(ProviderKind::Auto, requests, |_, _| None).await.unwrap_err().to_string();
            assert!(error.contains(&format!("HTTP {status}")));
            assert_eq!(seen.load(Ordering::SeqCst), 1);
        }
        // A framing failure also must not turn into another catalog request.
        seen.store(0, Ordering::SeqCst);
        let requests = vec![
            client.get(format!("http://{address}/models?status=200")),
            client.get(format!("http://{address}/models?status=200")),
        ];
        assert!(discover_catalog(ProviderKind::Auto, requests, |_, _| None).await.is_err());
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        server.abort();
    }

    fn body(options: GenerationOptions) -> Value {
        let mut body = json!({"model": "m"});
        options.apply(&mut body, false).unwrap();
        body
    }
    #[test]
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

#[cfg(test)]
mod opencode_go_catalog_tests {
    use super::*;

    #[test]
    fn go_entries_expose_limits_protocols_and_policy_metadata() {
        let entries = json!([{
            "id": "deepseek-v4.1-flash",
            "name": "DeepSeek V4.1 Flash 1017",
            "type": "chat",
            "modalities": {"input": ["text", "image/png", "application/pdf"], "output": ["text"]},
            "capabilities": {
                "tools": {"supported": true},
                "reasoning": {"supported": true, "effort": ["low", "high", "max"]},
                "structured_output": true,
                "temperature": true
            },
            "limit": {"context": 1000000, "output": 384000},
            "api": {"chat-completions": {
                "base_url": "https://opencode.ai/inference/go/openai/v1",
                "compatibility": {"reasoning_field": "reasoning_content"}
            }},
            "recommended_api": "chat-completions",
            "go": {
                "monthly_usage": {"go": 100, "go-plus": 200},
                "training": false, "zdr": true, "limited_regions": false
            }
        }, {
            "id": "jev-1.14", "name": "Decision fixture", "type": "decision"
        }]);
        let models = catalog_entries(entries.as_array().unwrap(), &|_, _| None, true).unwrap();
        let model = models.iter().find(|model| model.id == "deepseek-v4.1-flash").unwrap();
        assert_eq!(model.model_type.as_deref(), Some("chat"));
        assert!(model.is_chat());
        assert_eq!(model.context_length, Some(1_000_000));
        assert_eq!(model.max_output_tokens, Some(384_000));
        assert_eq!(model.reasoning_efforts, ["low", "high", "max"]);
        assert_eq!(model.supports_reasoning, Some(true));
        assert_eq!(model.supports_tools, Some(true));
        assert_eq!(model.supports_vision, Some(true));
        assert_eq!(model.supports_pdf, Some(true));
        assert_eq!(model.supports_structured_output, Some(true));
        assert!(model.supports("max_tokens") && model.supports("temperature"));
        assert!(model.supports("reasoning_effort"));
        assert_eq!(model.recommended_api.as_deref(), Some("chat-completions"));
        assert_eq!(model.reasoning_field("chat-completions"), Some("reasoning_content"));
        assert_eq!(model.api["chat-completions"].base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        let go = model.go.as_ref().unwrap();
        assert_eq!(go.monthly_usage["go"], 100);
        assert_eq!((go.training, go.zdr, go.limited_regions), (Some(false), Some(true), Some(false)));
        let decision = models.iter().find(|model| model.id == "jev-1.14").unwrap();
        assert!(!decision.is_chat());
    }

    #[test]
    fn modality_inputs_accept_bare_families_and_mime_types() {
        let entries = json!([
            {"id":"mime","modalities":{"input":["text","image/png","application/pdf"]}},
            {"id":"bare","modalities":{"input":["text","image","pdf"]}}
        ]);
        let models = catalog_entries(entries.as_array().unwrap(), &|_, _| None, true).unwrap();
        for id in ["mime", "bare"] {
            let model = models.iter().find(|model| model.id == id).unwrap();
            assert_eq!(model.supports_vision, Some(true), "{id}");
            assert_eq!(model.supports_pdf, Some(true), "{id}");
        }
    }

    #[tokio::test]
    async fn go_discovery_surfaces_entitlement_errors_verbatim() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        for (status, body, expected) in [
            (
                StatusCode::FORBIDDEN,
                json!({"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}),
                "OpenCode Go subscription required.",
            ),
            (
                StatusCode::BAD_REQUEST,
                json!({"error":{"message":"This model isn't included in OpenCode Go"}}),
                "This model isn't included in OpenCode Go",
            ),
        ] {
            let app = Router::new().route("/v1/models", get(move || {
                let body = body.clone();
                async move { (status, Json(body)) }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let error = discover(Config {
                base_url: format!("http://{address}"),
                model: String::new(),
                api_key: "go-fixture-key".into(),
                kind: crate::ProviderKind::OpenCodeGo,
                ..Default::default()
            }).await.unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains(expected), "{error}");
            server.abort();
        }
    }

    #[tokio::test]
    async fn catalog_auth_failure_never_enters_the_inference_fallback_path() {
        use axum::{Router, http::StatusCode, routing::get};
        let app = Router::new().route("/v1/models", get(|| async { StatusCode::UNAUTHORIZED }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = discover(Config {
            base_url: format!("http://{address}/v1"),
            model: "m".into(),
            api_key: "fixture-key".into(),
            ..Default::default()
        }).await.unwrap_err();
        assert!(format!("{error:#}").contains("HTTP 401"));
        assert!(!crate::provider::can_fallback(&error),
            "discovery auth failure must not make inference switch models");
        server.abort();
    }

    #[tokio::test]
    async fn go_discovery_uses_v1_models_with_bearer_auth() {
        use axum::{Json, Router, http::HeaderMap, routing::get};
        let app = Router::new().route("/v1/models", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer go-fixture-key");
            Json(json!({"object":"list","data":[{
                "id":"kimi-k3","name":"Kimi K3","type":"chat",
                "limit":{"context":262144,"output":1048576},
                "recommended_api":"chat-completions"
            }]}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let catalog = discover(Config {
            base_url: format!("http://{address}"),
            model: String::new(),
            api_key: "go-fixture-key".into(),
            kind: crate::ProviderKind::OpenCodeGo,
            ..Default::default()
        }).await.unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].id, "kimi-k3");
        assert_eq!(catalog[0].max_output_tokens, Some(1_048_576));
        server.abort();
    }
}

#[cfg(test)]
mod opencode_go_usage_tests {
    use super::*;

    #[tokio::test]
    async fn go_usage_reads_the_three_meters_with_bearer_auth() {
        use axum::{Json, Router, http::HeaderMap, routing::get};
        let app = Router::new().route("/v1/usage", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer go-fixture-key");
            Json(json!({"usage":{
                "rolling":{"status":"ok","percent":30,"resetsAt":"2026-11-21T15:00:00.000Z"},
                "weekly":{"status":"rate-limited","percent":100,"resetsAt":"2026-11-23T00:00:00.000Z"},
                "monthly":{"status":"ok","percent":50,"resetsAt":"2026-12-01T00:00:00.000Z"}
            }}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let usage = opencode_go_usage(Config {
            base_url: format!("http://{address}"),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            kind: crate::ProviderKind::OpenCodeGo,
            ..Default::default()
        }).await.unwrap();
        assert_eq!(usage.rolling.as_ref().unwrap().percent, Some(30.0));
        assert!(!usage.rolling.as_ref().unwrap().limited());
        assert!(usage.weekly.as_ref().unwrap().limited());
        assert_eq!(usage.weekly.as_ref().unwrap().percent, Some(100.0));
        assert_eq!(usage.monthly.as_ref().unwrap().resets_at.as_deref(), Some("2026-12-01T00:00:00.000Z"));
        server.abort();
    }

    #[tokio::test]
    async fn go_usage_keeps_entitlement_errors_final() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        let app = Router::new().route("/v1/usage", get(|| async {
            (StatusCode::FORBIDDEN, Json(json!({"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}})))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = opencode_go_usage(Config {
            base_url: format!("http://{address}"),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            kind: crate::ProviderKind::OpenCodeGo,
            ..Default::default()
        }).await.unwrap_err();
        assert!(format!("{error:#}").contains("OpenCode Go subscription required."), "{error:#}");
        server.abort();
    }
    #[test]
    fn native_catalog_entries_keep_every_model_field() {
        let long_name = "n".repeat(2_048);
        let entries = vec![
            json!({
                "id": "native-model",
                "display_name": "Native Model",
                "type": "chat",
                "recommended_api": "responses",
                "api": {"responses": {"base_url": "https://opencode.ai/inference/go/openai/v1", "compatibility": {"reasoning_field": "reasoning_content"}}},
                "go": {"monthly_usage": {"go": 3}, "training": true, "zdr": false, "limited_regions": true},
                "capabilities": {"reasoning": {"supported": true, "effort": ["low", "high"]}, "temperature": true, "tools": {"supported": true}, "structured_output": true},
                "modalities": {"input": ["text", "image/png", "application/pdf"]},
                "family": "kimi",
                "context_window": 200_000,
                "max_output_tokens": 8_192,
                "supported_parameters": ["temperature"],
                "pricing": {"prompt": "0", "completion": "0"}
            }),
            json!({
                "id": "boundary-model",
                "display_name": long_name,
                "type": "c".repeat(64),
                "recommended_api": "r".repeat(64),
                "family": "f".repeat(128)
            }),
            json!({
                "id": "effort-model",
                "capabilities": {"reasoning": {"effort": ["minimal", "high"]}}
            }),
            json!({
                "id": "levels-model",
                "capabilities": {"reasoning": {"supported": true}},
                "supported_reasoning_levels": [{"effort": "low"}],
                "max_output_tokens": 100,
                "supported_parameters": ["max_tokens"]
            }),
        ];
        let models = catalog_entries(&entries, &|_, _| None, true).unwrap();
        let model = &models[0];
        assert_eq!(model.id, "native-model");
        assert_eq!(model.name, "Native Model");
        assert_eq!(model.model_type.as_deref(), Some("chat"));
        assert_eq!(model.recommended_api.as_deref(), Some("responses"));
        let api = model.api.get("responses").unwrap();
        assert_eq!(api.base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        assert_eq!(api.compatibility.reasoning_field.as_deref(), Some("reasoning_content"));
        let go = model.go.as_ref().unwrap();
        assert_eq!(go.monthly_usage.get("go"), Some(&3));
        assert_eq!((go.training, go.zdr, go.limited_regions), (Some(true), Some(false), Some(true)));
        assert_eq!(model.supports_vision, Some(true));
        assert_eq!(model.supports_pdf, Some(true));
        assert_eq!(model.supports_structured_output, Some(true));
        assert_eq!(model.supports_tools, Some(true));
        assert_eq!(model.supports_reasoning, Some(true));
        assert_eq!(model.model_family.as_deref(), Some("kimi"));
        assert_eq!(model.reasoning_efforts, ["low", "high"]);
        assert_eq!(model.context_length, Some(200_000));
        assert_eq!(model.max_output_tokens, Some(8_192));
        assert_eq!(model.supported_parameters, ["temperature", "reasoning_effort", "max_tokens"]);
        assert!(model.free);

        let boundary = &models[1];
        assert_eq!(boundary.name, "boundary-model");
        assert_eq!(boundary.model_type, None);
        assert_eq!(boundary.recommended_api, None);
        assert_eq!(boundary.model_family, None);
        assert_eq!(boundary.supports_vision, None);

        assert_eq!(models[2].supports_reasoning, Some(true));
        assert_eq!(models[3].supports_reasoning, Some(true));
        assert_eq!(models[3].supported_parameters, ["max_tokens", "reasoning"]);
    }

    #[test]
    fn filling_a_native_route_preserves_an_explicit_protocol() {
        let mut options = GenerationOptions::default();
        options.fill_native_route(&NativeRoute {
            protocol: Some("responses".into()),
            base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
        });
        assert_eq!(options.api_protocol.as_deref(), Some("responses"));
        assert_eq!(options.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        assert_eq!(options.reasoning_field.as_deref(), Some("reasoning_content"));
        assert_eq!(options.reasoning_efforts, ["low", "high"]);

        let mut same = GenerationOptions {
            api_protocol: Some("responses".into()),
            ..Default::default()
        };
        same.fill_native_route(&NativeRoute {
            protocol: Some("responses".into()),
            base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["max".into()],
        });
        assert_eq!(same.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        assert_eq!(same.reasoning_field.as_deref(), Some("reasoning_content"));
        assert_eq!(same.reasoning_efforts, ["max"]);

        let mut different = GenerationOptions {
            api_protocol: Some("messages".into()),
            api_base_url: Some("https://opencode.ai/inference/go/anthropic/v1".into()),
            reasoning_field: Some("thinking".into()),
            reasoning_efforts: vec!["low".into()],
            ..Default::default()
        };
        different.fill_native_route(&NativeRoute {
            protocol: Some("responses".into()),
            base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["high".into()],
        });
        assert_eq!(different.api_protocol.as_deref(), Some("messages"));
        assert_eq!(different.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/anthropic/v1"));
        assert_eq!(different.reasoning_field.as_deref(), Some("thinking"));
        assert_eq!(different.reasoning_efforts, ["low"]);

        different.fill_native_route(&NativeRoute::default());
        assert_eq!(different.api_protocol.as_deref(), Some("messages"));
        assert_eq!(different.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/anthropic/v1"));
        assert_eq!(different.reasoning_field.as_deref(), Some("thinking"));
        assert_eq!(different.reasoning_efforts, ["low"]);
    }

    #[test]
    fn the_go_limit_cache_expires_at_the_ttl_boundary() {
        let now = std::time::Instant::now();
        assert!(cached_go_limit_is_fresh(now, now));
        assert!(cached_go_limit_is_fresh(now, now + GO_LIMIT_TTL - std::time::Duration::from_millis(1)));
        assert!(!cached_go_limit_is_fresh(now, now + GO_LIMIT_TTL));
    }

    #[tokio::test]
    async fn read_catalog_reads_an_authoritative_listing() {
        use axum::{Json, Router, routing::get};
        let app = Router::new().route("/v1/models", get(|| async {
            Json(json!({"data": [{"id": "model-a", "display_name": "Model A"}]}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let request = reqwest::Client::new().get(format!("http://{address}/v1/models"));
        let models = read_catalog(request, |_, _| None).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "model-a");
        assert_eq!(models[0].name, "Model A");

        let empty = Router::new().route("/v1/models", get(|| async { Json(json!({"data": []})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, empty).await.unwrap() });
        let request = reqwest::Client::new().get(format!("http://{address}/v1/models"));
        assert!(read_catalog(request, |_, _| None).await.unwrap().is_empty());
        server.abort();
    }

}
