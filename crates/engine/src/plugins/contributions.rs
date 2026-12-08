//! Prompt and reference contributions admitted at the session's prompt snapshot boundary.
use super::{ContributionKind, PluginRuntime, PluginStatus, PythonPlugin};
use crate::{inference::ProviderRoute, references::Reference, settings::ProfileSettings};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt::Write as _, path::Path, time::Duration};

const MAX_CONTEXT_CHARS: usize = 8000;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct PinnedReference {
    pub(crate) key: String,
    plugin: String,
    registration: String,
}

pub(crate) async fn pin(
    runtime: &PluginRuntime,
    inventory: &[PluginStatus],
    route: &ProviderRoute,
    context: &Value,
    profile: &Path,
) -> (String, Vec<PinnedReference>) {
    let mut prompt = String::new();
    let mut references = BTreeMap::new();
    for status in inventory {
        let Some(plugin) = &status.handle else {
            continue;
        };
        let registration = plugin.contribution_owner();
        for entry in &status.contributions {
            match entry.kind {
                ContributionKind::ContextReference => {
                    references
                        .entry(entry.key.clone())
                        .and_modify(|owner| *owner = None)
                        .or_insert_with(|| {
                            Some(PinnedReference {
                                key: entry.key.clone(),
                                plugin: status.id.clone(),
                                registration: registration.clone(),
                            })
                        });
                }
                ContributionKind::SystemPromptSection
                    if prompt.chars().count() < MAX_CONTEXT_CHARS =>
                {
                    if !current(runtime, plugin, profile).await {
                        continue;
                    }
                    let scoped = plugin.for_route(route.clone());
                    let callback = scoped.request(
                        "hermes/prompt.section",
                        json!({"key":entry.key,"context":context}),
                    );
                    if let Ok(Ok(value)) = tokio::time::timeout(CALLBACK_TIMEOUT, callback).await
                        && let Some(text) = value.as_str()
                        && !text.trim().is_empty()
                        && current(runtime, plugin, profile).await
                    {
                        append(&mut prompt, text);
                    }
                }
                _ => {}
            }
        }
    }
    (prompt, references.into_values().flatten().collect())
}

pub(crate) async fn expand(
    runtime: &PluginRuntime,
    pinned: &[PinnedReference],
    inventory: &[PluginStatus],
    references: &[Reference],
    route: &ProviderRoute,
    context: &Value,
    profile: &Path,
) -> String {
    let mut expanded = String::new();
    for reference in references {
        let Some(entry) = pinned.iter().find(|entry| entry.key == reference.kind) else {
            continue;
        };
        let Some(plugin) = inventory
            .iter()
            .find(|status| status.id == entry.plugin)
            .and_then(|status| status.handle.as_ref())
            .filter(|plugin| plugin.contribution_owner() == entry.registration)
        else {
            continue;
        };
        if !current(runtime, plugin, profile).await {
            continue;
        }
        let scoped = plugin.for_route(route.clone());
        let callback = scoped.request(
            "hermes/context.reference",
            json!({
                "key":entry.key,"target":reference.value,"context":context
            }),
        );
        if let Ok(Ok(value)) = tokio::time::timeout(CALLBACK_TIMEOUT, callback).await
            && let Some(text) = value.as_str()
            && !text.trim().is_empty()
            && current(runtime, plugin, profile).await
        {
            append(&mut expanded, &format!("[{}]\n{text}", reference.raw));
        }
        if expanded.chars().count() >= MAX_CONTEXT_CHARS {
            break;
        }
    }
    expanded
}

async fn current(runtime: &PluginRuntime, plugin: &PythonPlugin, profile: &Path) -> bool {
    runtime.is_current(plugin).await
        && ProfileSettings::load(profile).is_ok_and(|settings| settings.mcp_tools)
}

fn append(output: &mut String, text: &str) {
    let separator = if output.is_empty() { "" } else { "\n\n" };
    let remaining = MAX_CONTEXT_CHARS.saturating_sub(output.chars().count() + separator.len());
    if remaining != 0 {
        let bounded: String = text.chars().take(remaining).collect();
        let _ = write!(output, "{separator}{bounded}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_accounts_for_the_separator_and_unicode_at_the_limit() {
        let mut context = "é".repeat(MAX_CONTEXT_CHARS - 3);
        append(&mut context, "終outside");
        assert_eq!(context.chars().count(), MAX_CONTEXT_CHARS);
        assert!(context.ends_with("\n\n終"));
        let full = context.clone();
        append(&mut context, "another section");
        assert_eq!(context, full);
    }
}
