//! A window subscribes to the selected gateway even when another client owns the active turn.
use super::{Message, connections};
use hermes_engine::{CancellationToken, Config, Entry, History, Status, ToolCall, Turn};
use hermes_gateway::client::{ClientError, ClientMessage, ClientOptions, ConnectionState, GatewayClient};
use iced::{Task, futures::SinkExt};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Audience {
    General,
    Project { project_id: String },
    Bot { registration_id: String, profile_name: String },
    Group { group_id: String },
    Retired,
}
impl Audience {
    pub fn for_roster(roster: &hermes_library::RosterAudience) -> Self {
        match roster {
            hermes_library::RosterAudience::Bot { registration_id, profile_name } => Self::Bot { registration_id: registration_id.clone(), profile_name: profile_name.clone() },
            hermes_library::RosterAudience::Group { group_id } => Self::Group { group_id: group_id.clone() },
        }
    }
}
pub(super) fn audience(value: &Value) -> Option<Audience> { serde_json::from_value(value.get("audience")?.clone()).ok() }
pub(super) fn in_project_scope(value: &Value, scope: Option<&str>) -> bool {
    if !value["roster_audience"].is_null() { return false; }
    match audience(value) {
        Some(Audience::General) => scope.is_none() && value["project_id"].is_null(),
        Some(Audience::Project { project_id }) => scope == Some(project_id.as_str()) && value["project_id"].as_str() == Some(project_id.as_str()),
        _ => false,
    }
}
pub(super) fn snapshot_in_scope(value:&Value, scope:Option<&str>, roster:Option<&hermes_library::RosterAudience>, advertised:bool)->bool {
    let expected=roster.map(Audience::for_roster).unwrap_or_else(||scope.map(|id|Audience::Project{project_id:id.into()}).unwrap_or(Audience::General));
    match audience(value) {
        Some(actual)=>actual==expected,
        None=>!advertised && roster.is_none(),
    }
}

const POLICY_INVALID: &str = "Gateway permission changed";
fn resume_error(error: ClientError) -> String {
    if matches!(error.reason(), Some("permission_denied" | "policy_changed")) { POLICY_INVALID.into() } else { error.to_string() }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Route {
    Local,
    Remote {
        origin: String,
        /// The authenticated dashboard URL for a stock gateway and its profile mounts.
        stock_base: Option<String>,
        token: String,
        binding: String,
        tls_ca: Option<PathBuf>,
        tls_pin: Option<Vec<u8>>,
    },
}

fn tls_ca(value: &str) -> Option<PathBuf> {
    (!value.trim().is_empty()).then(|| PathBuf::from(value.trim()))
}

#[derive(Clone, serde::Deserialize)]
pub(super) struct StockProfile {
    pub name: String,
    pub model: Option<String>,
}

fn valid_stock_profile(name: &str) -> bool {
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    match name.as_bytes() {
        [first, rest @ ..] if alphanumeric(*first) && rest.len() < 64 =>
            rest.iter().copied().all(|byte| alphanumeric(byte) || matches!(byte, b'-' | b'_')),
        _ => false,
    }
}

impl Route {
    pub fn remote(root: &Path, origin: &str, ca: &str) -> Result<Self, String> {
        let origin = origin.trim().trim_end_matches('/').to_owned();
        if origin.is_empty() { return Err("Select a gateway URL before opening a chat.".into()); }
        let token = connections::saved_token(root, &origin)?;
        let (binding, stock) = if token.is_empty() {
            super::gateway_oauth::view_identity(root, &origin)?
        } else {
            (token_binding(&token), false)
        };
        let tls_ca = tls_ca(ca);
        let tls_pin = tls_ca.is_none().then(|| crate::tls_trust::pin(root, &origin)).flatten();
        let stock_base = stock.then(|| origin.clone());
        Ok(Self::Remote { origin, stock_base, token, binding, tls_ca, tls_pin })
    }
    pub fn auth_origin(&self) -> Option<&str> {
        match self {
            Self::Remote { origin, stock_base, .. } => Some(stock_base.as_deref().unwrap_or(origin)),
            Self::Local => None,
        }
    }
    pub fn is_stock(&self) -> bool {
        matches!(self, Self::Remote { stock_base: Some(_), .. })
    }
    fn for_stock_profile(mut self, profile: &str) -> Result<Self, String> {
        if let Self::Remote { origin, stock_base: Some(base), .. } = &mut self {
            if !valid_stock_profile(profile) {
                return Err("Invalid gateway profile name.".into());
            }
            *origin = match profile {
                "default" => base.clone(),
                _ => format!("{base}/p/{profile}"),
            };
        }
        Ok(self)
    }
    pub fn selected(root: &Path, state: &connections::State) -> Result<Self, String> {
        match state.config.mode {
            connections::Mode::Local => Ok(Self::Local),
            connections::Mode::Ssh => {
                let tunnel = state.tunnel.as_ref()
                    .ok_or("Connect the selected SSH tunnel before opening a chat.")?;
                let pin = tls_ca(&state.config.tls_ca).is_none()
                    .then(|| crate::tls_trust::pin(root, &tunnel.url)).flatten();
                Ok(Self::Remote {
                    origin: tunnel.url.clone(),
                    stock_base: None,
                    token: tunnel.token.clone(),
                    binding: token_binding(&tunnel.token),
                    tls_ca: tls_ca(&state.config.tls_ca),
                    tls_pin: pin,
                })
            }
            connections::Mode::Remote | connections::Mode::Cloud => {
                Self::remote(root, &state.config.url, &state.config.tls_ca)?
                    .for_stock_profile(state.stock_profile())
            }
        }
    }
}

fn token_binding(token: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

impl Route {
    pub fn view_key(&self) -> Option<String> {
        match self { Self::Remote { origin, binding, .. } => Some(format!("{}:{}:{}", origin.len(), origin, binding)), Self::Local => None }
    }
}

pub(super) struct Connection {
    pub route: Route,
    root: PathBuf,
    provider: Mutex<Config>,
    client: GatewayClient,
    connecting: tokio::sync::Mutex<()>,
    configuration: tokio::sync::Mutex<()>,
    owner_instance: Mutex<Option<String>>,
    stock_sessions: Mutex<HashMap<String, StockSession>>,
    selection: AtomicU64,
    stop: CancellationToken,
}

struct StockSession {
    runtime: String,
    attached: bool,
}

impl Connection {
    pub fn new(root: PathBuf, route: Route, provider: Config) -> Arc<Self> {
        let (tls_ca, tls_pin) = match &route {
            Route::Local => (None, None),
            Route::Remote { tls_ca, tls_pin, .. } => (tls_ca.clone(), tls_pin.clone()),
        };
        Arc::new(Self {
            root,
            route,
            provider: Mutex::new(provider),
            client: GatewayClient::new(ClientOptions { tls_ca, tls_pin, ..Default::default() }),
            connecting: Default::default(),
            configuration: Default::default(),
            owner_instance: Mutex::new(None),
            stock_sessions: Mutex::new(HashMap::new()),
            selection: AtomicU64::new(0),
            stop: CancellationToken::new(),
        })
    }
    pub fn close(&self) { self.stop.cancel(); self.client.close(); }
    pub fn is_open(&self) -> bool { self.client.connection_state() == ConnectionState::Open }
    pub fn watch_policy(self: Arc<Self>) -> Task<Message> {
        let mut events = self.client.subscribe();
        let stop = self.stop.clone();
        let route = self.route.clone();
        let stream = iced::stream::channel::<Option<bool>>(4, async move |mut out| loop {
            let message = tokio::select! { _ = stop.cancelled() => return, result = events.recv() => result };
            match message {
                Ok(ClientMessage::Event(frame)) => {
                    let event = frame.get("params").unwrap_or(&frame);
                    let withdrawn = event["type"] == "teams.membership.withdrawn";
                    if (withdrawn || event["type"] == "teams.policy.changed") && out.send(Some(withdrawn)).await.is_err() { return; }
                }
                Ok(ClientMessage::State(ConnectionState::Closed | ConnectionState::Error)) => { if out.send(None).await.is_err() {return;} }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        });
        Task::run(stream, move |event| match event {Some(withdrawn)=>Message::GatewayPolicy(route.clone(), withdrawn),None=>Message::GatewayOffline(route.clone())})
    }
    pub fn matches(&self, root: &Path, route: &Route) -> bool {
        self.root == root && self.route == *route
    }
    #[cfg(test)]
    pub fn has_startup_provider(&self, provider: &Config) -> bool {
        let captured = self.provider.lock().unwrap();
        captured.base_url == provider.base_url && captured.api_key == provider.api_key
            && captured.kind == provider.kind && captured.cliproxyapi == provider.cliproxyapi
            && captured.model == provider.model
    }
    pub fn select_settings(&self) -> u64 {
        self.selection.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn selection_is_current(&self, selection: u64) -> Result<(), String> {
        if self.selection.load(Ordering::SeqCst) == selection { Ok(()) }
        else { Err("The selected settings changed before they were applied".into()) }
    }
    pub async fn connect(&self) -> Result<(), String> {
        let _guard = self.connecting.lock().await;
        if self.client.connection_state() == ConnectionState::Open {
            return Ok(());
        }
        match &self.route {
            Route::Local => {
                let provider = self.provider.lock().unwrap().clone();
                let owner = hermes_gateway::owner::ensure_local(&self.root, &provider)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                owner
                    .connect(&self.client)
                    .await
                    .map_err(|e| format!("Could not attach to the local gateway: {e}"))?;
                *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
                Ok(())
            }
            Route::Remote { origin, stock_base, token, tls_ca, tls_pin, .. } => {
                let auth_origin = stock_base.as_deref().unwrap_or(origin);
                if stock_base.is_some() {
                    for session in self.stock_sessions.lock().unwrap().values_mut() {
                        session.attached = false;
                    }
                }
                if origin.starts_with("https://") && tls_ca.is_none() {
                    let certificate = hermes_gateway::client::probe_tls(origin)
                        .await
                        .map_err(|e| e.to_string())?;
                    if tls_pin.as_deref() != Some(certificate.der.as_slice()) {
                        crate::tls_trust::save_pending(
                            &self.root,
                            auth_origin,
                            &certificate.fingerprint,
                            &certificate.der,
                        )?;
                        return Err(format!("TLS_CERT_REQUIRED:{auth_origin}"));
                    }
                }
                let bearer = if token.is_empty() {
                    super::gateway_oauth::access_token(&self.root, auth_origin).await?
                } else {
                    token.clone()
                };
                match self.client.connect_remote(origin, &bearer).await {
                    Err(error) if token.is_empty() && error.reason() == Some("unauthorized") => {
                        let fresh = super::gateway_oauth::refresh_rejected(&self.root, auth_origin, &bearer).await?;
                        self.client.connect_remote(origin, &fresh).await.map_err(|e| e.to_string())
                    }
                    result => result.map_err(|e| e.to_string()),
                }
            }
        }
    }
    pub async fn stock_profiles(&self) -> Result<Vec<StockProfile>, String> {
        let Route::Remote { stock_base: Some(base), tls_ca, tls_pin, .. } = &self.route else {
            return Ok(Vec::new());
        };
        self.connect().await?;
        let bearer = super::gateway_oauth::access_token(&self.root, base).await?;
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none());
        builder = match (tls_ca.as_deref(), tls_pin.as_deref()) {
            (None, None) => builder,
            (ca, pin) => builder.use_preconfigured_tls(
                hermes_gateway::client::tls_client_config(ca, pin).map_err(|error| error.to_string())?,
            ),
        };
        #[derive(serde::Deserialize)]
        struct Profiles { profiles: Vec<StockProfile> }
        let mut profiles = builder.build().map_err(|error| error.to_string())?
            .get(format!("{base}/api/profiles"))
            .bearer_auth(bearer)
            .send().await.map_err(|error| error.to_string())?
            .error_for_status().map_err(|error| error.to_string())?
            .json::<Profiles>().await.map_err(|error| error.to_string())?
            .profiles;
        profiles.retain(|profile| valid_stock_profile(&profile.name));
        Ok(profiles)
    }
    pub async fn request(&self, method: &str, mut params: Value) -> Result<Value, String> {
        self.connect().await?;
        if self.route.is_stock() {
            self.prepare_stock_request(method, &mut params).await?;
        }
        let result = if self.route.is_stock() && method == "session.create" && params.get("idempotency_key").is_some() {
            let result = self.client.request(method, params.clone()).await;
            match result {
                Err(error @ ClientError::Rpc { code: Some(-32602), .. }) if error.to_string().contains("idempotency_key") => {
                    params.as_object_mut().unwrap().remove("idempotency_key");
                    self.client.request(method, params).await
                }
                result => result,
            }
        } else {
            self.client.request(method, params).await
        }.map_err(|e| format!("{method}: {e}"))?;
        if self.route.is_stock() && method == "session.create" {
            let stored = result["stored_session_id"].as_str()
                .filter(|id| !id.is_empty()).ok_or("The gateway returned no stored session ID")?;
            self.remember_stock_session(stored, &result)?;
        }
        Ok(result)
    }
    fn stock_runtime(&self, stored: &str, attached: bool) -> Option<String> {
        self.stock_sessions.lock().unwrap().get(stored)
            .filter(|session| match attached {
                true => session.attached,
                false => true,
            })
            .map(|session| session.runtime.clone())
    }
    fn remember_stock_session(&self, stored: &str, snapshot: &Value) -> Result<(), String> {
        let runtime = snapshot["session_id"].as_str()
            .filter(|id| !id.is_empty()).ok_or("The gateway returned no live session ID")?;
        self.stock_sessions.lock().unwrap().insert(stored.to_owned(), StockSession {
            runtime: runtime.to_owned(), attached: true,
        });
        Ok(())
    }
    async fn prepare_stock_request(&self, method: &str, params: &mut Value) -> Result<(), String> {
        match method {
            "session.list" => {
                let input = params.as_object_mut().ok_or("Invalid stock session list parameters")?;
                input.retain(|key, _| matches!(key.as_str(), "limit" | "title" | "include_hidden"));
            }
            "session.create" => {
                let input = params.as_object_mut().ok_or("Invalid stock session creation parameters")?;
                if let Some(request) = input.remove("request_id") {
                    input.insert("idempotency_key".into(), request);
                }
                input.remove("profile");
                input.remove("project_id");
            }
            "prompt.submit" | "session.title" | "session.interrupt" | "file.attach" | "approval.respond" => {
                let stored = params["session_id"].as_str().ok_or("Missing stored session ID")?;
                let runtime = match self.stock_runtime(stored, true) {
                    Some(runtime) => runtime,
                    None => self.resume(stored, false).await?["session_id"].as_str()
                        .ok_or("The gateway returned no live session ID")?.to_owned(),
                };
                params["session_id"] = json!(runtime);
                let input = params.as_object_mut().expect("session parameters form an object");
                match method {
                    "prompt.submit" => input.retain(|key, _| matches!(key.as_str(), "session_id" | "text" | "queued" | "surface")),
                    "approval.respond" => { input.remove("prompt_id"); }
                    _ => {}
                }
                input.remove("execution_generation");
            }
            _ => {}
        }
        Ok(())
    }
    pub async fn request_reason(&self, method: &str, params: Value) -> Result<Value, (String, Option<String>)> {
        self.connect().await.map_err(|error| (error, None))?;
        self.client.request(method, params).await.map_err(|error| {
            let reason = error.reason().map(str::to_owned);
            (format!("{method}: {error}"), reason)
        })
    }
    async fn selected_settings(
        &self, sid: &str, provider: &Config, options: &hermes_engine::models::GenerationOptions, selection: u64,
    ) -> Result<Value, String> {
        self.selection_is_current(selection)?;
        let owner = hermes_gateway::owner::ensure_configured(&self.root, provider)
            .await.map_err(|e| format!("Could not apply provider settings: {e:#}"))?;
        self.selection_is_current(selection)?;
        let same_owner = self.owner_instance.lock().unwrap().as_deref() == Some(owner.instance_id());
        if !same_owner || self.client.connection_state() != ConnectionState::Open {
            owner.connect(&self.client).await.map_err(|e| e.to_string())?;
            *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
        }
        *self.provider.lock().unwrap() = provider.clone();
        let desired = json!({"model":provider.model,"generation_options":options});
        for _ in 0..3 {
            let mut snapshot = self.resume(sid, false).await?;
            self.selection_is_current(selection)?;
            if snapshot["info"]["model"] != desired["model"]
                || snapshot["info"]["generation_options"] != desired["generation_options"] {
                let mutation = json!({"session_id":sid,"operation":"model","payload":desired,
                    "request_id":uuid::Uuid::new_v4().to_string(),
                    "expected_revision":snapshot["revision"],"expected_generation":snapshot["execution_generation"]});
                match self.client.request("session.mutate", mutation).await {
                    Ok(receipt) => {
                        snapshot["revision"] = receipt["revision"].clone();
                        snapshot["execution_generation"] = receipt["execution_generation"].clone();
                        snapshot["info"]["model"] = desired["model"].clone();
                        snapshot["info"]["generation_options"] = desired["generation_options"].clone();
                    }
                    Err(error) if matches!(error.reason(), Some("revision_conflict" | "stale_generation")) => continue,
                    Err(error) => return Err(format!("Could not apply session model settings: {error}")),
                }
            }
            snapshot["expected_instance_id"] = json!(owner.instance_id());
            self.selection_is_current(selection)?;
            return Ok(snapshot);
        }
        Err("Session settings changed in another client; retry your selection".into())
    }
    /// Apply only the chosen fields to the gateway's current settings. A fenced retry
    /// rereads those settings so it preserves edits made to other fields in another window.
    pub async fn configure_remote_options(
        &self, sid: &str, changes: &Map<String, Value>,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        for _ in 0..3 {
            let mut snapshot = self.resume(sid, false).await?;
            let current = &snapshot["info"]["generation_options"];
            let mut desired = current.clone();
            desired.as_object_mut().ok_or("The gateway did not provide generation options")?.extend(changes.clone());
            if *current == desired {
                return Ok(snapshot);
            }
            let mutation = json!({
                "session_id":sid, "operation":"model",
                "payload":{"model":snapshot["info"]["model"],"generation_options":desired},
                "request_id":uuid::Uuid::new_v4().to_string(),
                "expected_revision":snapshot["revision"],
                "expected_generation":snapshot["execution_generation"],
            });
            match self.client.request("session.mutate", mutation).await {
                Ok(_) => {
                    snapshot["info"]["generation_options"] = desired;
                    return Ok(snapshot);
                }
                Err(error) if matches!(error.reason(), Some("revision_conflict" | "stale_generation")) => continue,
                Err(error) => return Err(format!("Could not apply chat settings: {error}")),
            }
        }
        Err("Session settings changed in another client; retry your selection".into())
    }
    pub async fn configure_session(
        &self, sid: &str, provider: &Config, options: &hermes_engine::models::GenerationOptions, selection: u64,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        let _connecting = self.connecting.lock().await;
        self.selected_settings(sid, provider, options, selection).await
    }
    pub async fn submit_selected(
        &self, sid: &str, mut params: Value, provider: &Config, options: &hermes_engine::models::GenerationOptions, selection: u64,
        explicit: bool,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        let _connecting = self.connecting.lock().await;
        self.selection_is_current(selection)?;
        let owner = hermes_gateway::owner::ensure_local(&self.root, provider).await.map_err(|e| format!("{e:#}"))?;
        if !owner.is_native() {
            if explicit { return Err("Apply model and provider changes through this gateway's own controls".into()); }
            let same_owner = self.owner_instance.lock().unwrap().as_deref() == Some(owner.instance_id());
            if !same_owner || self.client.connection_state() != ConnectionState::Open {
                owner.connect(&self.client).await.map_err(|e| e.to_string())?;
                *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
            }
            self.selection_is_current(selection)?;
            self.resume(sid, false).await?;
            return self.client.request("prompt.submit", params).await.map_err(|e| format!("prompt.submit: {e}"));
        }
        let snapshot = self.selected_settings(sid, provider, options, selection).await?;
        params["expected_instance_id"] = snapshot["expected_instance_id"].clone();
        params["expected_revision"] = snapshot["revision"].clone();
        params["expected_generation"] = snapshot["execution_generation"].clone();
        // No reconnect between the acknowledged settings and admission. The
        // server also fences this request against another client's mutation.
        self.client.request("prompt.submit", params).await.map_err(|e| format!("prompt.submit: {e}"))
    }
    async fn resume(&self, sid: &str, detach_others: bool) -> Result<Value, String> {
        if self.route.is_stock() {
            if let Some(runtime) = self.stock_runtime(sid, false) {
                if let Some(barrier) = self.client.session_replay_barrier(&runtime) {
                    match barrier.wait().await {
                        true => {}
                        false => return Err("Gateway disconnected during replay".into()),
                    }
                }
                match self.client.request("session.activate", json!({"session_id":runtime})).await {
                    Ok(snapshot) => {
                        self.remember_stock_session(sid, &snapshot)?;
                        return Ok(snapshot);
                    }
                    Err(ClientError::Rpc { code: Some(4007), .. }) => {}
                    Err(error) => return Err(resume_error(error)),
                }
            }
            let snapshot = self.client.request("session.resume", json!({"session_id":sid}))
                .await.map_err(resume_error)?;
            self.remember_stock_session(sid, &snapshot)?;
            return Ok(snapshot);
        }
        if let Some(barrier) = self.client.session_replay_barrier(sid)
            && !barrier.wait().await
        {
            return Err("Gateway disconnected during replay".into());
        }
        if detach_others {
            let reply = self.client.request("session.resume", json!({"session_id":sid,"detach_others":true})).await;
            // Older gateways may reject the optional parameter.
            if !matches!(&reply, Err(ClientError::Rpc { code: Some(-32602), .. })) {
                return reply.map_err(resume_error);
            }
        }
        self.client
            .request("session.resume", json!({"session_id":sid}))
            .await
            .map_err(resume_error)
    }
    pub fn watch(
        self: Arc<Self>,
        sid: String,
        epoch: u64,
        detach: CancellationToken,
        mode: tokio::sync::watch::Receiver<super::stream_pacing::Mode>,
    ) -> Task<Message> {
        let stream = iced::stream::channel::<Update>(64, async move |mut out| {
            let mut delay = 250;
            loop {
                let mut events = self.client.subscribe();
                let attach = async {
                    self.connect().await?;
                    self.resume(&sid, true).await
                };
                let result =
                    tokio::select! { _ = detach.cancelled() => return, result = attach => result };
                let error = match result {
                    Err(error) => error,
                    Ok(snap) => {
                        delay = 250;
                        let stock = self.route.is_stock();
                        let mut runtime = if stock { snap["session_id"].as_str().unwrap_or(&sid).to_owned() } else { sid.clone() };
                        let mut watermark = snap["last_sequence"].as_u64().unwrap_or(0);
                        if out.send(Update::Snapshot(snap)).await.is_err() {
                            return;
                        }
                        loop {
                            let message = tokio::select! { _ = detach.cancelled() => return, event = events.recv() => event };
                            let fetch = match message {
                                Ok(ClientMessage::Event(frame)) => {
                                    let event = frame.get("params").unwrap_or(&frame);
                                    if event["session_id"].as_str() != Some(runtime.as_str()) {
                                        continue;
                                    }
                                    let seq = event["seq"].as_u64();
                                    if seq.is_some_and(|s| s <= watermark) {
                                        continue;
                                    }
                                    let gap =
                                        seq.is_some_and(|s| watermark != 0 && s > watermark + 1);
                                    if let Some(seq) = seq {
                                        watermark = seq;
                                    }
                                    let kind = event["type"].as_str().unwrap_or_default();
                                    if !gap
                                        && matches!(
                                            kind,
                                            "message.start"
                                                | "message.delta"
                                                | "message.correction"
                                                | "message.complete"
                                                | "error"
                                                | "message.error"
                                                | "message.warning"
                                                | "subagent.progress"
                                        )
                                    {
                                        if out.send(Update::Event(event.clone())).await.is_err() {
                                            return;
                                        }
                                    }
                                    gap || matches!(
                                        kind,
                                        "message.start"
                                            | "session.info"
                                            | "session.updated"
                                            | "message.complete"
                                            | "tool.start"
                                            | "tool.complete"
                                            | "approval.request"
                                            | "approval.settled"
                                            | "approval.cancelled"
                                            | "session.replay_gap"
                                            | "session.snapshot_required"
                                            | "replay.snapshot_required"
                                    )
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                                Ok(ClientMessage::State(
                                    ConnectionState::Closed | ConnectionState::Error,
                                ))
                                | Err(_) => break "Gateway disconnected".into(),
                                _ => continue,
                            };
                            if fetch {
                                let result = tokio::select! { _ = detach.cancelled() => return, result = self.resume(&sid, false) => result };
                                match result {
                                    Ok(snap) => {
                                        if stock && let Some(session_id) = snap["session_id"].as_str() {
                                            runtime = session_id.to_owned();
                                        }
                                        watermark =
                                            snap["last_sequence"].as_u64().unwrap_or(watermark);
                                        if out.send(Update::Snapshot(snap)).await.is_err() {
                                            return;
                                        }
                                    }
                                    Err(error) => break error,
                                }
                            }
                        }
                    }
                };
                if error == POLICY_INVALID {
                    let _ = out.send(Update::PolicyChanged).await;
                    return;
                }
                if super::gateway_oauth::expired(&error) {
                    let _ = out.send(Update::AccessWithdrawn).await;
                    return;
                }
                if out.send(Update::Offline(error)).await.is_err() {
                    return;
                }
                tokio::select! { _ = detach.cancelled() => return, _ = tokio::time::sleep(Duration::from_millis(delay)) => () }
                delay = (delay * 2).min(5000);
            }
        });
        Task::run(super::stream_pacing::paced(stream, mode), move |update| Message::Gateway(epoch, update))
    }
}

#[derive(Clone)]
pub(super) enum Update {
    Snapshot(Value),
    Event(Value),
    Deltas(Vec<Value>),
    Offline(String),
    PolicyChanged,
    AccessWithdrawn,
    SignedOut,
    Created(Result<String, String>),
    Submitted(String, Result<Value, String>),
    Renamed(Result<String, String>),
    Controlled(Result<Value, String>),
    Listed(Result<Value, String>),
    StockProfiles(Result<Vec<StockProfile>, String>),
    Projects(Result<Value, String>),
    Configured(u64, Result<Value, String>),
}

// Only UI state lives under this directory. Remote strings never become literal paths.
pub fn cache(root: &Path, key: &str) -> PathBuf {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut path = root.to_owned();
    let encoded = URL_SAFE_NO_PAD.encode(key);
    for part in encoded.as_bytes().chunks(64) {
        path.push(format!(
            "k-{}",
            std::str::from_utf8(part).expect("base64 is ASCII")
        ));
    }
    path
}

pub fn remote_summary(
    root: &Path,
    origin: &str,
    row: &Value,
) -> Option<hermes_library::SessionSummary> {
    let id = row["session_id"].as_str().or_else(|| row["id"].as_str())?;
    if id.is_empty() || id.len() > 256 {
        return None;
    }
    let profile = cache(&root.join("gateway-views"), origin);
    let directory = cache(&profile.join("sessions"), id);
    let title = row["title"].as_str().unwrap_or("New chat").to_owned();
    let date = row["started_at"]
        .as_i64()
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|t| t.to_rfc3339())
        .unwrap_or_default();
    Some(hermes_library::SessionSummary {
        id: id.into(),
        title,
        project_id: row["project_id"].as_str().map(Into::into),
        directory,
        created_at: date.clone(),
        updated_at: date,
        last_active: None,
        bot: None,
        source: hermes_library::SessionSource::Native,
        archived: row["archived"].as_bool().unwrap_or(false),
        pinned: row["pinned"].as_bool().unwrap_or(false),
        member_readable: None,
        roster_audience: row.get("roster_audience").and_then(|value|serde_json::from_value(value.clone()).ok()),
    })
}

pub(super) fn scoped_sessions(sessions: Vec<hermes_library::SessionSummary>, scope: Option<&str>) -> Vec<hermes_library::SessionSummary> {
    sessions.into_iter().filter(|session| session.roster_audience.is_none() && session.project_id.as_deref() == scope).collect()
}

pub(super) fn history(snapshot: &Value) -> Result<History, String> {
    if let Some(native) = snapshot.get("native_history") {
        return serde_json::from_value(native.clone())
            .map_err(|e| format!("Invalid gateway history: {e}"));
    }
    let rows = snapshot["messages"]
        .as_array()
        .ok_or("The gateway returned no session history")?;
    let mut history = History::default();
    let model = snapshot["info"]["model"].as_str().unwrap_or_default();
    for row in rows {
        let hidden = row["display_kind"] == "hidden";
        let text = row["text"]
            .as_str()
            .or_else(|| row["content"].as_str())
            .unwrap_or_default()
            .to_owned();
        match row["role"].as_str() {
            Some("user") if !hidden => history.turns.push(Turn {
                context: String::new(),
                attachments: vec![],
                prompt: text,
                model: row["model"].as_str().unwrap_or(model).into(),
                entries: vec![],
                status: Status::Complete,
            }),
            Some("assistant") => {
                if let Some(turn) = history.turns.last_mut() {
                    let metadata = &row["display_metadata"];
                    let parsed = metadata
                        .as_str()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                    let interrupted = parsed.as_ref().unwrap_or(metadata)["interrupted"] == true;
                    if interrupted {
                        turn.status = Status::Interrupted;
                    }
                    if hidden {
                        continue;
                    }

                    let calls: Vec<_> = row["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|call| ToolCall {
                            id: call["id"].as_str().unwrap_or_default().into(),
                            name: call["function"]["name"].as_str().unwrap_or_default().into(),
                            arguments: call["function"]["arguments"]
                                .as_str()
                                .unwrap_or_default()
                                .into(),
                        })
                        .collect();
                    // Model-only rows can precede a continuation. The visible reply has gone on
                    // only after the gateway stores more assistant text or a new tool call.
                    if !interrupted && (!text.trim().is_empty() || !calls.is_empty()) {
                        turn.status = Status::Complete;
                    }
                    turn.entries.push(Entry::Assistant { continuation: None, text, calls });
                }
            }
            Some("tool") if !hidden => {
                if let Some(turn) = history.turns.last_mut() {
                    turn.entries.push(Entry::Tool {
                        content: None,
                        id: row["tool_call_id"].as_str().unwrap_or_default().into(),
                        name: row["name"].as_str().unwrap_or_default().into(),
                        approved: row["approved"].as_bool().unwrap_or(true),
                        result: text,
                    });
                }
            }
            _ => {}
        }
    }
    if let Some(last) = history.turns.last_mut() {
        if snapshot["running"] == true {
            last.status = Status::Running;
        } else if let Some(status) = terminal_status(&snapshot["latest_outcome"]) {
            last.status = status;
        }
    }
    Ok(history)
}

/// The turn a frame belongs to. Gateways older than the execution generation omit it, so a frame
/// without one belongs to the turn the chat is already on.
pub(super) fn frame_generation(frame: &Value, current: u64) -> u64 {
    frame["execution_generation"].as_u64().unwrap_or(current)
}

pub(super) fn terminal_status(payload: &Value) -> Option<Status> {
    Some(match payload["status"].as_str()? {
        "complete" | "completed" => Status::Complete,
        "interrupted" | "cancelled" => Status::Interrupted,
        "failed" | "error" => Status::Failed(
            payload["error"]
                .as_str()
                .or_else(|| payload["message"].as_str())
                .unwrap_or("The gateway turn failed")
                .into(),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stock_profile_names_fit_a_single_mount_segment() {
        for name in ["a", "0", "staff-2_dev", &"a".repeat(64)] {
            assert!(valid_stock_profile(name), "{name}");
        }
        for name in ["", "-staff", "_staff", "Staff", "a/b", "a%2fb", &"a".repeat(65)] {
            assert!(!valid_stock_profile(name), "{name}");
        }
    }

    #[test]
    fn stock_continuations_keep_one_visible_reply_and_preserve_a_real_stop() {
        let stop = json!({"role":"assistant","display_kind":"hidden","display_metadata":r#"{"interrupted":true}"#});
        let mut rows = vec![json!({"role":"user","content":"question"}), json!({"role":"assistant","content":"Checking"}), stop];
        let project = |rows: &[Value]| history(&json!({"messages":rows})).unwrap();
        assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
        rows.push(json!({"role":"user","display_kind":"hidden","content":"Background heartbeat"}));
        assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
        rows.push(json!({"role":"user","display_kind":"hidden","content":"Continue where you left off."}));
        rows.push(json!({"role":"assistant","content":"  "}));
        assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
        rows.pop();

        let tool_start = json!({"role":"assistant","tool_calls":[{
            "id":"lookup","function":{"name":"search","arguments":"{}"}
        }]});
        rows.push(tool_start);
        assert_eq!(project(&rows).turns[0].status, Status::Complete);
        rows.pop();

        rows.push(json!({"role":"assistant","content":"Answer"}));
        let continued = project(&rows);
        assert_eq!(continued.turns.len(), 1);
        assert_eq!(continued.turns[0].entries.len(), 2);
        assert_eq!(continued.turns[0].status, Status::Complete);
        rows.push(json!({"role":"assistant","content":"Stopped midway","display_metadata":{"interrupted":true}}));
        rows.push(json!({"role":"tool","display_kind":"hidden","content":"Internal result"}));
        rows.push(json!({"role":"user","content":"Next question"}));
        let stopped = project(&rows);
        assert_eq!(stopped.turns[0].status, Status::Interrupted);
        assert_eq!(stopped.turns[0].entries.len(), 3);
        assert_eq!(stopped.turns[1].prompt, "Next question");
    }

    #[test]
    fn a_remote_row_keeps_the_gateway_pin() {
        let root = tempfile::tempdir().unwrap();
        let row = |pinned| remote_summary(root.path(), "view", &json!({"id":"a","pinned":pinned})).unwrap().pinned;
        assert!(row(json!(true)));
        assert!(!row(json!(false)));
        assert!(!remote_summary(root.path(), "view", &json!({"id":"a"})).unwrap().pinned, "an older gateway sends no flag");
    }
    #[tokio::test]
    async fn stock_profiles_share_the_dashboard_login_and_use_distinct_session_ids() {
        use axum::{
            Json, Router,
            extract::{WebSocketUpgrade, ws::Message as WsMessage},
            http::HeaderMap,
            routing::{get, post},
        };

        async fn ticket(headers: HeaderMap) -> Json<Value> {
            assert_eq!(headers["authorization"], "Bearer stock-fixture");
            Json(json!({"ticket":"profile-fixture"}))
        }

        let router = Router::new()
            .route("/api/auth/ws-ticket", post(ticket))
            .route("/p/worker/api/auth/ws-ticket", post(ticket))
            .route("/api/profiles", get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer stock-fixture");
                Json(json!({"profiles":[
                    {"name":"default","model":null},
                    {"name":"worker","model":"fixture-model"},
                    {"name":"../other"},
                ]}))
            }))
            .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                    while socket.recv().await.is_some() {}
                })
            }))
            .route("/p/worker/api/ws", get(|ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                    let mut unkeyed_attempts = 0;
                    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let params = &request["params"];
                        let outcome = match request["method"].as_str().unwrap() {
                            "session.list" => {
                                assert_eq!(params, &json!({"limit":10}));
                                json!({"sessions":[{"id":"saved-old","title":"Saved chat"}]})
                            }
                            "session.create" => {
                                match params["title"].as_str().unwrap() {
                                    "New chat" => {
                                        assert_eq!(params, &json!({"title":"New chat","source":"gui","idempotency_key":"creation"}));
                                        json!({"stored_session_id":"saved-new","session_id":"live-new"})
                                    }
                                    "Legacy" if params.get("idempotency_key").is_some() => {
                                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{
                                            "code":-32602,"message":"Unknown parameter idempotency_key"
                                        }});
                                        socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                                        continue;
                                    }
                                    "Legacy" => json!({"stored_session_id":"saved-legacy","session_id":"live-legacy"}),
                                    "Rejected" | "Unkeyed" => {
                                        let message = if params["title"] == "Rejected" {
                                            if params.get("idempotency_key").is_some() { "bad title" } else { "unexpected retry" }
                                        } else {
                                            unkeyed_attempts += 1;
                                            if unkeyed_attempts == 1 { "idempotency_key requires a newer gateway" } else { "unexpected retry" }
                                        };
                                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":message}});
                                        socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                                        continue;
                                    }
                                    title => panic!("unexpected creation title {title}"),
                                }
                            }
                            "session.activate" => {
                                match params["session_id"].as_str() {
                                    Some("live-new") => json!({"stored_session_id":"saved-new","session_id":"live-new","messages":[]}),
                                    Some("live-old") => json!({"stored_session_id":"saved-old","session_id":"live-old","messages":[]}),
                                    session => panic!("unexpected activation: {session:?}"),
                                }
                            }
                            "session.resume" => {
                                assert_eq!(params, &json!({"session_id":"saved-old"}));
                                json!({"stored_session_id":"saved-old","session_id":"live-old","messages":[]})
                            }
                            "prompt.submit" => {
                                assert_eq!(params, &json!({"session_id":"live-old","text":"Hello"}));
                                json!({"status":"streaming"})
                            }
                            "approval.respond" => {
                                assert_eq!(params, &json!({"session_id":"live-old","choice":"once"}));
                                json!({"ok":true})
                            }
                            method => panic!("unexpected method {method}"),
                        };
                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":outcome});
                        if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                    }
                })
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        super::super::gateway_oauth::save_stock_fixture_login(root.path(), &base);
        let route = Route::remote(root.path(), &base, "").unwrap();
        assert!(route.is_stock());
        assert!(route.clone().for_stock_profile("../other").is_err());
        let dashboard = Connection::new(root.path().to_owned(), route.clone(), Config::default());
        let profiles = dashboard.stock_profiles().await.unwrap();
        assert_eq!(profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["default", "worker"]);

        let worker = route.clone().for_stock_profile("worker").unwrap();
        assert_eq!(worker.auth_origin(), Some(base.as_str()));
        assert_ne!(route.view_key(), worker.view_key());
        assert!(worker.clone().for_stock_profile("default").unwrap() == route);
        let worker = Connection::new(root.path().to_owned(), worker, Config::default());
        let list = worker.request("session.list", json!({"scope":"stored","archive":"active","query":"","limit":10})).await.unwrap();
        assert_eq!(list["sessions"][0]["id"], "saved-old");
        let created = worker.request("session.create", json!({"title":"New chat","source":"gui","request_id":"creation"})).await.unwrap();
        assert_eq!(created["stored_session_id"], "saved-new");
        let legacy = worker.request("session.create", json!({"title":"Legacy","request_id":"legacy-key"})).await.unwrap();
        assert_eq!(legacy["stored_session_id"], "saved-legacy");
        let bad = worker.request("session.create", json!({"title":"Rejected","request_id":"invalid"})).await.unwrap_err();
        assert!(bad.contains("bad title"), "{bad}");
        let unkeyed = worker.request("session.create", json!({"title":"Unkeyed"})).await.unwrap_err();
        assert!(unkeyed.contains("idempotency_key"), "{unkeyed}");
        assert_eq!(worker.resume("saved-new", true).await.unwrap()["session_id"], "live-new");
        assert_eq!(worker.resume("saved-old", true).await.unwrap()["session_id"], "live-old");
        assert_eq!(worker.stock_runtime("saved-old", true).as_deref(), Some("live-old"));
        let submitted = worker.request("prompt.submit", json!({
            "session_id":"saved-old","text":"Hello","submission_id":"send","client_model":"fixture"
        })).await.unwrap();
        assert_eq!(submitted["status"], "streaming");
        let approval = worker.request("approval.respond", json!({
            "session_id":"saved-old","choice":"once","prompt_id":"ui","execution_generation":3
        })).await.unwrap();
        assert_eq!(approval["ok"], true);
        worker.stock_sessions.lock().unwrap().get_mut("saved-old").unwrap().attached = false;
        assert!(worker.stock_runtime("saved-old", true).is_none());
        assert_eq!(worker.stock_runtime("saved-old", false).as_deref(), Some("live-old"));
        let attached = worker.request("prompt.submit", json!({"session_id":"saved-old","text":"Hello"})).await.unwrap();
        assert_eq!(attached["status"], "streaming");
        assert_eq!(worker.stock_runtime("saved-old", true).as_deref(), Some("live-old"));
        worker.close();
        dashboard.close();
        server.abort();
    }

    #[tokio::test]
    async fn a_mounted_stock_socket_refreshes_only_a_rejected_dashboard_sign_in() {
        use axum::{Json, Router, extract::WebSocketUpgrade, http::{HeaderMap, StatusCode},
            response::IntoResponse, routing::{get, post}};
        use std::sync::atomic::AtomicUsize;

        let refreshes = Arc::new(AtomicUsize::new(0));
        let count = refreshes.clone();
        let router = Router::new()
            .route("/auth/native/refresh", post(move |Json(body): Json<Value>| {
                count.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(body["refresh_token"], "stock-refresh-fixture");
                    Json(json!({"access_token":"renewed","expires_at":chrono::Utc::now().timestamp()+3600}))
                }
            }))
            .route("/p/worker/api/auth/ws-ticket", post(|headers: HeaderMap| async move {
                match headers["authorization"].to_str().unwrap() {
                    "Bearer renewed" => Json(json!({"ticket":"renewed-ticket"})).into_response(),
                    _ => StatusCode::UNAUTHORIZED.into_response(),
                }
            }))
            .route("/p/unavailable/api/auth/ws-ticket", post(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .route("/p/worker/api/ws", get(|ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                    while socket.recv().await.is_some() {}
                })
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        super::super::gateway_oauth::save_stock_fixture_login(root.path(), &base);
        let dashboard = Route::remote(root.path(), &base, "").unwrap();
        let worker = dashboard.clone().for_stock_profile("worker").unwrap();
        let unavailable = dashboard.for_stock_profile("unavailable").unwrap();
        let connection = |route| Connection::new(root.path().into(), route, Config::default());
        let unavailable = connection(unavailable);
        assert!(unavailable.connect().await.unwrap_err().contains("ticket was refused"));
        assert_eq!(refreshes.load(Ordering::SeqCst), 0);

        let static_token = Route::Remote {
            origin: format!("{base}/p/worker"), stock_base: None, token: "static".into(),
            binding: "static-fixture".into(), tls_ca: None, tls_pin: None,
        };
        assert_eq!(connection(static_token).connect().await.unwrap_err(), ClientError::Unauthorized.to_string());
        assert_eq!(refreshes.load(Ordering::SeqCst), 0);
        let worker = connection(worker);
        worker.connect().await.unwrap();
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        worker.close();
        server.abort();
    }

    #[tokio::test]
    async fn two_gateway_connections_remain_independent() {
        use axum::{Router, Json, extract::{State, WebSocketUpgrade, ws::Message as WsMessage}, http::HeaderMap, routing::{get, post}};
        async fn fixture(label: &'static str) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new().route("/api/auth/ws-ticket", post(|State(label): State<&'static str>, headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], format!("Bearer {label}"));
                Json(json!({"ticket":label}))
            })).route("/api/ws", get(|State(label): State<&'static str>, ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let mut reply = json!({"jsonrpc":"2.0","id":request["id"]});
                        if request["method"] == "session.create" {
                            let message = if request["params"]["idempotency_key"] == "native-key" {
                                "idempotency_key is a stock-only compatibility parameter"
                            } else {
                                "unexpected retry"
                            };
                            reply["error"] = json!({"code":-32602,"message":message});
                        } else {
                            reply["result"] = json!({"gateway":label});
                        }
                        if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                    }
                })
            })).with_state(label);
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
            base
        }
        let first = fixture("first").await;
        let second = fixture("second").await;
        let root = tempfile::tempdir().unwrap();
        let a = Connection::new(root.path().to_owned(), Route::Remote { origin:first, stock_base: None, token:"first".into(), binding:"a".into(), tls_ca: None, tls_pin: None }, Config::default());
        let b = Connection::new(root.path().to_owned(), Route::Remote { origin:second, stock_base: None, token:"second".into(), binding:"b".into(), tls_ca: None, tls_pin: None }, Config::default());
        let (a_result, b_result) = tokio::join!(a.request("session.list", json!({})), b.request("session.list", json!({})));
        assert_eq!(a_result.unwrap()["gateway"], "first");
        assert_eq!(b_result.unwrap()["gateway"], "second");
        assert!(a.is_open() && b.is_open());
        assert_eq!(a.request("session.list", json!({})).await.unwrap()["gateway"], "first");
        let error = a.request("session.create", json!({"idempotency_key":"native-key"})).await.unwrap_err();
        assert!(error.contains("stock-only compatibility parameter"), "{error}");
        a.close(); b.close();
    }

    #[tokio::test]
    async fn remote_settings_retry_fences_and_return_other_errors_without_retrying() {
        use axum::{Json, Router, extract::{State, WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
        type Requests = Arc<std::sync::Mutex<Vec<Value>>>;
        let requests: Requests = Arc::default();
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"settings-fixture"})) }))
            .route("/api/ws", get(|State(requests): State<Requests>, ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let method = request["method"].as_str().unwrap();
                        let sid = &request["params"]["session_id"];
                        let attempt = {
                            let mut seen = requests.lock().unwrap();
                            seen.push(request.clone());
                            seen.iter().filter(|call| call["method"] == method && call["params"]["session_id"] == *sid).count()
                        };
                        let mut reply = json!({"jsonrpc":"2.0", "id":request["id"]});
                        let conflict = match (method, sid.as_str(), attempt) {
                            ("session.resume", _, attempt) => {
                                reply["result"] = json!({"revision":attempt,"execution_generation":attempt+10,
                                    "info":{"model":"gateway-model","generation_options":{"temperature":attempt as f64/10.0,"provider_group":"xai"}}});
                                None
                            }
                            ("session.mutate", Some("chat"), 1) => Some("revision_conflict"),
                            ("session.mutate", Some("chat"), 2) => Some("stale_generation"),
                            ("session.mutate", Some("busy"), _) => Some("session_busy"),
                            _ => {
                                reply["result"] = json!({});
                                None
                            }
                        };
                        if let Some(reason) = conflict {
                            reply["error"] = json!({"code":-32000, "message":reason, "data":{"reason":reason}});
                        }
                        if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                    }
                })
            })).with_state(requests.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let connection = Connection::new(root.path().into(), Route::Remote {
            origin, stock_base: None, token: "fixture".into(), binding: "test".into(), tls_ca: None, tls_pin: None,
        }, Config::default());
        connection.connect().await.unwrap();

        let edits = json!({"max_output_tokens":72}).as_object().unwrap().clone();
        let current = connection.configure_remote_options("chat", &edits).await.unwrap();
        let error = connection.configure_remote_options("busy", &edits).await.unwrap_err();
        assert!(error.contains("session_busy"), "{error}");
        let seen = requests.lock().unwrap();
        let edits: Vec<_> = seen.iter().filter(|call| call["method"] == "session.mutate").map(|call| &call["params"]).collect();
        assert_eq!(edits.len(), 4);
        for (revision, edit) in (1..=3).zip(&edits) {
            assert_eq!(edit["expected_revision"], revision);
            assert_eq!(edit["expected_generation"], revision + 10);
            assert_eq!(edit["payload"]["model"], "gateway-model");
            assert_eq!(edit["payload"]["generation_options"], json!({"max_output_tokens":72, "temperature":f64::from(revision)/10.0, "provider_group":"xai"}));
        }
        assert_eq!(edits[3]["session_id"], "busy");
        assert_eq!(current["info"]["generation_options"], edits[2]["payload"]["generation_options"]);
        drop(seen);
        connection.close();
        server.abort();
    }

    #[test]
    fn remote_cache_isolated_by_gateway_and_sign_in() {
        let root = tempfile::tempdir().unwrap();
        let route = |origin: &str, binding: &str| Route::Remote { origin: origin.into(), stock_base: None, token: String::new(), binding: binding.into(), tls_ca: None, tls_pin: None };
        let a = route("https://a.example", "member-one");
        let b = route("https://b.example", "member-one");
        let c = route("https://a.example", "member-two");
        let path = |route: &Route| remote_summary(root.path(), &route.view_key().unwrap(), &json!({"id":"same"})).unwrap().directory;
        assert_ne!(path(&a), path(&b));
        assert_ne!(path(&a), path(&c));
    }
    #[test]
    fn scope_selection_uses_the_gateway_project_id() {
        let root = tempfile::tempdir().unwrap();
        let rows = [json!({"id":"general","project_id":null}), json!({"id":"project","project_id":"p1"}), json!({"id":"other","project_id":"p2"})];
        let sessions: Vec<_> = rows.iter().map(|row| remote_summary(root.path(), "binding", row).unwrap()).collect();
        assert_eq!(scoped_sessions(sessions.clone(), None)[0].id, "general");
        let selected = scoped_sessions(sessions, Some("p1"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "project");
    }
    #[test]
    fn typed_audiences_never_put_roster_or_retired_chats_in_general() {
        let general=json!({"project_id":null,"audience":{"kind":"general"},"roster_audience":null});
        let project=json!({"project_id":"p1","audience":{"kind":"project","project_id":"p1"},"roster_audience":null});
        let bot=json!({"project_id":null,"audience":{"kind":"bot","registration_id":"b1","profile_name":"ada"}});
        let group=json!({"project_id":null,"audience":{"kind":"group","group_id":"g1"}});
        let retired=json!({"project_id":null,"audience":{"kind":"retired"}});
        assert!(in_project_scope(&general,None)); assert!(in_project_scope(&project,Some("p1")));
        for row in [&bot,&group,&retired,&json!({"project_id":null})] {assert!(!in_project_scope(row,None));}
        let expected=hermes_library::RosterAudience::Bot{registration_id:"b1".into(),profile_name:"ada".into()};
        assert!(snapshot_in_scope(&bot,None,Some(&expected),true));
        assert!(!snapshot_in_scope(&group,None,Some(&expected),true));
        assert!(!snapshot_in_scope(&json!({}),None,Some(&expected),false));
    }

    #[tokio::test]
    #[ignore = "requires HERMES_TEST_GATEWAY_EXE pointing at the bundled gateway worker"]
    async fn real_gateway_roster_opens_typed_bot_and_group_chats() {
        struct Worker(std::process::Child);
        impl Drop for Worker { fn drop(&mut self) {let _=self.0.kill();let _=self.0.wait();} }
        let home=tempfile::tempdir().unwrap();
        let library=hermes_library::Library::open(home.path()).unwrap();
        let a=library.create_bot("Ada", "", "", "").unwrap();
        let b=library.create_bot("Bo", "", "", "").unwrap();
        let a_id=library.bot_registration(&a.name).unwrap();
        let b_id=library.bot_registration(&b.name).unwrap();
        let workspace=home.path().join("project"); std::fs::create_dir(&workspace).unwrap();
        let project=library.add_project(&workspace).unwrap();
        let provider = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
        let executable=std::env::var_os("HERMES_TEST_GATEWAY_EXE").expect("set HERMES_TEST_GATEWAY_EXE");
        let mut command=std::process::Command::new(executable);
        command.args(["gateway","run","--ephemeral-token","--port","0","--data-dir"]).arg(home.path())
            .env("HERMES_HOME",home.path().join("stock-home")).env("HERMES_RUST_BASE_URL","http://127.0.0.1:1/v1").env("HERMES_RUST_MODEL","fixture")
            .env_remove("HERMES_RUST_API_KEY").env_remove("OPENAI_API_KEY").env_remove("OPENROUTER_API_KEY").env_remove("ANTHROPIC_API_KEY")
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(windows)] {use std::os::windows::process::CommandExt;command.creation_flags(0x08000000);}
        let _worker=Worker(command.spawn().unwrap());
        let deadline=tokio::time::Instant::now()+Duration::from_secs(15);
        loop {if hermes_gateway::owner::discover(home.path()).await.unwrap().is_some(){break;} assert!(tokio::time::Instant::now()<deadline,"gateway did not start");tokio::time::sleep(Duration::from_millis(50)).await;}
        let conn=Connection::new(home.path().to_owned(),Route::Local,provider);
        let bots=conn.request("bots.list",json!({})).await.unwrap();
        assert!(bots["bots"].as_array().unwrap().iter().any(|row|row["id"]==a_id));
        let opened=conn.request("bots.open",json!({"bot_id":a_id})).await.unwrap();
        let bot_session=opened["session_id"].as_str().unwrap();
        let bot=conn.request("session.resume",json!({"session_id":bot_session})).await.unwrap();
        let expected=hermes_library::RosterAudience::Bot{registration_id:a_id.clone(),profile_name:a.name};
        assert!(snapshot_in_scope(&bot,None,Some(&expected),true));
        let group=conn.request("groups.create",json!({"name":"Research","members":[a_id,b_id]})).await.unwrap();
        let group_id=group["group"]["id"].as_str().unwrap().to_owned();
        let updated=conn.request("groups.update",json!({"group_id":group_id,"name":"Research team","members":[a_id,b_id]})).await.unwrap();
        assert_eq!(updated["group"]["name"],"Research team");
        let groups=conn.request("groups.list",json!({})).await.unwrap();
        assert!(groups["groups"].as_array().unwrap().iter().any(|row|row["id"]==group_id));
        let opened=conn.request("groups.open",json!({"group_id":group_id})).await.unwrap();
        let group_session=opened["session_id"].as_str().unwrap();
        let snapshot=conn.request("session.resume",json!({"session_id":group_session})).await.unwrap();
        let audience=hermes_library::RosterAudience::Group{group_id:group_id.clone()};
        assert!(snapshot_in_scope(&snapshot,None,Some(&audience),true));
        let general=conn.request("session.create",json!({"source":"gui","title":"General"})).await.unwrap();
        let project_chat=conn.request("session.create",json!({"source":"gui","title":"Project","project_id":project.id})).await.unwrap();
        let list=conn.request("session.list",json!({"scope":"stored"})).await.unwrap();
        assert_eq!(list["audience_available"],true);
        let rows=list["sessions"].as_array().unwrap();
        let general_row=rows.iter().find(|row|row["id"]==general["session_id"]).unwrap();
        let project_row=rows.iter().find(|row|row["id"]==project_chat["session_id"]).unwrap();
        assert!(in_project_scope(general_row,None)); assert!(!in_project_scope(project_row,None));
        assert!(in_project_scope(project_row,Some(&project.id)));
        for row in list["sessions"].as_array().unwrap() { if row["id"]==bot_session || row["id"]==group_session {assert!(!in_project_scope(row,None));} }
        conn.request("groups.delete",json!({"group_id":group_id})).await.unwrap();
        let archived=conn.request("session.list",json!({"scope":"stored","archive":"all"})).await.unwrap();
        let retired=archived["sessions"].as_array().unwrap().iter().find(|row|row["id"]==group_session).expect("deleted group chat is retained");
        assert_eq!(retired["audience"]["kind"],"retired"); assert!(!in_project_scope(retired,None));
        conn.close();
    }
    #[test]
    fn failed_and_interrupted_completions_keep_their_outcomes() {
        assert_eq!(
            terminal_status(&json!({"status":"error","error":"provider offline"})),
            Some(Status::Failed("provider offline".into()))
        );
        assert_eq!(
            terminal_status(&json!({"status":"interrupted"})),
            Some(Status::Interrupted)
        );
    }
    #[test]
    fn stock_snapshot_preserves_tool_identity() {
        let h = history(&json!({"messages":[{"role":"user","content":"clock"},{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"time","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"ok"}]})).unwrap();
        assert!(
            matches!(&h.turns[0].entries[0], Entry::Assistant {calls,..} if calls[0].id == "x")
        );
        assert!(matches!(&h.turns[0].entries[1], Entry::Tool{id,..} if id == "x"));
    }
}
