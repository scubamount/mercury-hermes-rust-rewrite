//! Profile-owned fallback routes for the active chat turn.

use crate::{
    Config, ProviderKind,
    cliproxyapi::{ImportedSelection, Wire, root, valid_group, validate_url},
    inference::{InferenceTarget, ProviderRoute},
    models::GenerationOptions,
    provider::{Provider, retry_until},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};

static COOLDOWNS: LazyLock<Mutex<HashMap<[u8; 32], Instant>>> = LazyLock::new(Default::default);

pub(crate) fn cooldown_until(identity: &[u8; 32]) -> Option<Instant> {
    COOLDOWNS
        .lock()
        .expect("provider cooldowns")
        .get(identity)
        .copied()
        .filter(|deadline| *deadline > Instant::now())
}

pub(crate) fn cooling(identity: &[u8; 32]) -> bool {
    cooldown_until(identity).is_some()
}

pub(crate) fn note_failure(provider: &Provider, error: &anyhow::Error) {
    let Some(until) = retry_until(error) else {
        return;
    };
    let now = Instant::now();
    if until <= now {
        return;
    }
    let mut entries = COOLDOWNS.lock().expect("provider cooldowns");
    entries.retain(|_, deadline| *deadline > now);
    let identity = crate::provider::failed_cooldown_identity(error).unwrap_or_else(|| provider.cooldown_identity());
    let entry = entries.entry(identity).or_insert(until);
    *entry = (*entry).max(until);
    if entries.len() > 64
        && let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, until)| *until)
            .map(|(key, _)| *key)
    {
        entries.remove(&oldest);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackProvider {
    /// "chat", "endpoint:<saved id>", or "account:<managed account id>".
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_mode: Option<Wire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Default)]
pub struct ImportedFallbacks {
    pub primary: Option<Vec<FallbackProvider>>,
    pub delegation: Option<Vec<FallbackProvider>>,
}

pub(crate) fn routes(
    profile: &Path, native: &crate::settings::ProfileSettings, delegated: bool,
) -> Vec<FallbackProvider> {
    if delegated && let Some(routes) = &native.delegation_fallback_providers {
        return routes.clone();
    }
    if !delegated && let Some(routes) = &native.fallback_providers {
        return routes.clone();
    }
    let imported = crate::models::cliproxyapi_fallbacks(profile);
    if delegated && let Some(routes) = imported.delegation {
        return routes;
    }
    native.fallback_providers.clone().or(imported.primary).unwrap_or_default()
}

pub(crate) fn validate(routes: &[FallbackProvider]) -> Result<()> {
    ensure!(routes.len() <= 8, "Set up to eight provider fallbacks");
    let mut seen = HashSet::new();
    for route in routes {
        InferenceTarget::parse(&route.provider)?;
        ensure!(
            !route.model.trim().is_empty()
                && route.model.len() <= 256
                && !route.model.chars().any(char::is_control),
            "Enter a model ID for each fallback"
        );
        ensure!(
            route.provider_group.as_deref().is_none_or(valid_group),
            "Invalid fallback provider group"
        );
        if let Some(url) = &route.base_url {
            validate_url(url)?;
        }
        ensure!(seen.insert(route), "Remove duplicate provider fallbacks");
    }
    Ok(())
}

fn configure_selection(config: &mut Config, group: Option<String>, base_url: Option<String>) -> Result<()> {
    let mut settings = config.cliproxyapi.as_deref().cloned().unwrap_or_default();
    if let Some(profile) = &settings.imported
        && let Some(base) = &profile.source_base
    {
        config.base_url.clone_from(base);
    }
    if settings.billing.is_none() && let Some(base) = &base_url {
        config.base_url = root(base)?.to_string();
    }
    if let Some(base_url) = base_url {
        settings.imported.get_or_insert_with(Default::default).selected = Some(ImportedSelection {
            model: Some(config.model.clone()),
            group,
            wire: None,
            base_url: Some(base_url),
        });
    }
    config.cliproxyapi = Some(Arc::new(settings));
    Ok(())
}

fn fallback_options(
    base: &GenerationOptions,
    group: Option<String>,
    native: &crate::models::NativeRoute,
    proxy: bool,
) -> GenerationOptions {
    let mut options = GenerationOptions {
        provider_group: group,
        max_output_tokens: base.max_output_tokens,
        reasoning_effort: proxy
            .then(|| base.reasoning_effort.clone())
            .flatten(),
        session_id: base.session_id.clone(),
        ..Default::default()
    };
    if !proxy {
        options.fill_native_route(native);
    }
    options
}

pub(crate) struct Chain {
    primary: Config,
    options: GenerationOptions,
    remaining: std::vec::IntoIter<FallbackProvider>,
}

impl Chain {
    pub(crate) fn new(
        primary: Config,
        options: GenerationOptions,
        routes: Vec<FallbackProvider>,
    ) -> Self {
        Self {
            primary,
            options,
            remaining: routes.into_iter(),
        }
    }

    pub(crate) fn has_next(&self) -> bool {
        self.remaining.len() != 0
    }

    pub(crate) async fn next(
        &mut self,
        profile: &Path,
        seen: &mut HashSet<[u8; 32]>,
    ) -> Option<Provider> {
        for route in self.remaining.by_ref() {
            let Ok(target) = InferenceTarget::parse(&route.provider) else {
                continue;
            };
            let chat = ProviderRoute::new(self.primary.clone(), self.options.provider_group.clone())
                .with_native(self.options.native_route())
                .with_session(self.options.session_id.clone());
            let Ok(resolved) = target.resolve(profile, Some(&chat), Some(&route.model)) else {
                continue;
            };
            let (mut config, named_group, native) = (resolved.config, resolved.group, resolved.native);
            let proxy = config.kind == ProviderKind::CliProxyApi;
            if !proxy && (route.api_mode.is_some() || route.provider_group.is_some() || route.base_url.is_some()) {
                continue;
            }
            let group = route.provider_group.or(named_group);
            if proxy && configure_selection(&mut config, group.clone(), route.base_url).is_err() {
                continue;
            }
            let options = fallback_options(&self.options, group, &native, proxy);
            let Ok(resolved) = Provider::resolve_config(config.clone()).await else {
                continue;
            };
            let Ok(provider) = Provider::new_with_options(resolved, options) else {
                continue;
            };
            let Ok(provider) = provider.with_model_route().await else {
                continue;
            };
            let Ok(provider) = provider.override_wire(route.api_mode) else {
                continue;
            };
            let provider = provider.renewing(&config);
            let identity = provider.route_identity();
            if !cooling(&provider.cooldown_identity()) && seen.insert(identity) {
                return Some(provider);
            }
        }
        None
    }
}

#[cfg(test)]
mod route_selection_tests {
    use super::*;
    use crate::cliproxyapi::{CliproxyApiOptions, ImportedProfile};

    #[test]
    fn cooldown_lookup_returns_only_live_deadlines() {
        let live = [201; 32];
        let expired = [202; 32];
        let now = Instant::now();
        let deadline = now + std::time::Duration::from_secs(60);
        {
            let mut entries = COOLDOWNS.lock().unwrap();
            entries.insert(live, deadline);
            entries.insert(expired, now);
        }
        assert_eq!(cooldown_until(&live), Some(deadline));
        assert!(cooling(&live));
        assert_eq!(cooldown_until(&expired), None);
        assert!(!cooling(&expired));
        let mut entries = COOLDOWNS.lock().unwrap();
        entries.remove(&live);
        entries.remove(&expired);
    }

    #[test]
    fn fallback_options_keep_the_session_and_only_fill_native_routes_for_direct_providers() {
        let base = GenerationOptions {
            session_id: "ses_fallback".into(),
            max_output_tokens: Some(321),
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        let native = crate::models::NativeRoute {
            protocol: Some("responses".into()),
            base_url: Some("https://native.example/v1".into()),
            ..Default::default()
        };
        let proxy = fallback_options(&base, Some("team".into()), &native, true);
        assert_eq!(proxy.session_id, "ses_fallback");
        assert_eq!(proxy.provider_group.as_deref(), Some("team"));
        assert_eq!(proxy.max_output_tokens, Some(321));
        assert_eq!(proxy.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(proxy.api_protocol, None);
        let direct = fallback_options(&base, None, &native, false);
        assert_eq!(direct.session_id, "ses_fallback");
        assert_eq!(direct.api_protocol.as_deref(), Some("responses"));
        assert_eq!(direct.api_base_url.as_deref(), Some("https://native.example/v1"));
        assert_eq!(direct.reasoning_effort, None);
    }

    #[test]
    fn fallback_keeps_matching_imported_selection_without_explicit_override() {
        let mut settings = CliproxyApiOptions::default();
        settings.imported = Some(ImportedProfile {
            selected: Some(ImportedSelection { model: Some("model-a".into()), group: Some("team".into()), base_url: Some("http://127.0.0.1:9001".into()), wire: Some(Wire::CodexResponses) }),
            ..Default::default()
        });
        let mut config = Config { kind: ProviderKind::CliProxyApi, model: "model-a".into(), cliproxyapi: Some(Arc::new(settings)), ..Default::default() };
        configure_selection(&mut config, Some("team".into()), None).unwrap();
        let settings = config.cliproxyapi.as_ref().unwrap();
        assert!(settings.selected_route("model-a", Some("team")).is_some());
        assert!(settings.selected_route("model-b", Some("team")).is_none());
        assert!(settings.selected_route("model-a", Some("other")).is_none());
    }
}
