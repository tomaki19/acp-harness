//! Model detection across the configured backends.
//!
//! The harness serves one model list merged from every configured
//! OpenAI-protocol endpoint: `[llm]` (the backend named `default`) plus any
//! `[[backends]]`. Detection runs once per process, concurrently, with a short
//! timeout, and a backend that cannot be reached simply contributes no models
//! rather than failing the harness.

use std::time::Duration;

use anyhow::Result;
use futures_util::future::join_all;

use super::ModelBinding;
use crate::config::{Config, LlmConfig, VirtualModelConfig};

/// The detection timeout per backend. A dead endpoint must not hold startup
/// hostage: after this it is skipped and a warning is logged.
const DETECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The backend name under which virtual models are listed.
pub const VIRTUAL: &str = "virtual";

/// One selectable model, as advertised to ACP clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    /// Backend key this model lives on.
    pub backend: String,
    /// Model id as the backend's API names it.
    pub model: String,
    /// Selection id used on the wire: `backend/model`.
    pub value_id: String,
    /// Human-readable label.
    pub label: String,
}

/// Every model the harness can drive, and which one starts selected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalog {
    pub entries: Vec<ModelEntry>,
    /// The `value_id` of the entry new sessions start on.
    pub default_value_id: String,
}

impl ModelCatalog {
    /// The entry a selection id refers to.
    pub fn find(&self, value_id: &str) -> Option<&ModelEntry> {
        self.entries.iter().find(|entry| entry.value_id == value_id)
    }

    /// A catalog holding only the configured `[llm]` model, without probing
    /// anything. Used where detection cannot run (sync contexts); the full
    /// catalog replaces it once [`detect`] has executed.
    pub fn configured_only(config: &std::sync::Arc<Config>) -> Self {
        let entry = ModelEntry {
            backend: "default".to_string(),
            model: config.llm.model.clone(),
            value_id: format!("default/{}", config.llm.model),
            label: config.llm.model.clone(),
        };
        Self {
            default_value_id: entry.value_id.clone(),
            entries: vec![entry],
        }
    }

    /// Whether any backend could be reached. An empty catalog means the
    /// harness falls back to the configured `[llm]` model only.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Probes every backend's `/v1/models` and merges the results.
///
/// The configured default model (`[llm].model`) is always present, even if the
/// endpoint's model list does not mention it: a server that hides its models
/// must not break the default selection.
pub async fn detect(config: &Config) -> ModelCatalog {
    let mut backends: Vec<(String, LlmConfig)> = vec![("default".to_string(), config.llm.clone())];
    for backend in &config.backends {
        if backend.name.is_empty() {
            tracing::warn!("a [[backends]] entry has no name; skipping it");
            continue;
        }
        if backend.name == "default" {
            tracing::warn!("a [[backends]] entry cannot be named \"default\"; skipping it");
            continue;
        }
        if backends.iter().any(|(name, _)| name == &backend.name) {
            tracing::warn!(backend = %backend.name, "duplicate backend name; skipping it");
            continue;
        }
        if backend.name == VIRTUAL && !config.virtual_models.is_empty() {
            tracing::warn!("the backend name \"virtual\" is reserved for virtual models; skipping it");
            continue;
        }
        backends.push((backend.name.clone(), backend.resolve(&config.llm)));
    }

    let probes = backends.iter().map(|(name, llm)| async move {
        let models = probe_backend(llm).await;
        (name.clone(), models)
    });
    let results = join_all(probes).await;

    let mut entries = Vec::new();
    for (backend, models) in results {
        match models {
            Ok(models) => {
                for model in models {
                    entries.push(ModelEntry {
                        value_id: format!("{backend}/{model}"),
                        label: format!("{model} ({backend})"),
                        backend: backend.clone(),
                        model,
                    });
                }
            }
            Err(error) => {
                tracing::warn!(backend = %backend, %error, "model detection failed; backend skipped");
            }
        }
    }

    // The configured default must always be selectable, even when its backend
    // did not answer or did not list it.
    let default_value_id = format!("default/{}", config.llm.model);
    if !entries.iter().any(|entry| entry.value_id == default_value_id) {
        entries.push(ModelEntry {
            backend: "default".to_string(),
            model: config.llm.model.clone(),
            value_id: default_value_id.clone(),
            label: format!("{} (default)", config.llm.model),
        });
    }

    let virtual_entries = virtual_entries(config, &entries);
    entries.extend(virtual_entries);
    entries.sort_by(|a, b| a.value_id.cmp(&b.value_id));
    ModelCatalog { entries, default_value_id }
}

/// Lists the usable virtual models. An unusable one is skipped with a warning,
/// like an unreachable backend.
fn virtual_entries(config: &Config, known: &[ModelEntry]) -> Vec<ModelEntry> {
    let mut entries: Vec<ModelEntry> = Vec::new();
    for definition in &config.virtual_models {
        let name = &definition.name;
        if name.is_empty() || entries.iter().any(|entry| &entry.model == name) {
            tracing::warn!(name, "virtual model has no name or a name already used; skipping it");
            continue;
        }
        let roles = model_ids(definition);
        if let Some(id) = roles.iter().find(|id| ModelBinding::resolve(config, id).is_none()) {
            tracing::warn!(name, model = id, "virtual model names a model that cannot be used; skipping it");
            continue;
        }
        for id in roles {
            // Not fatal: some servers do not list every model they serve.
            if !known.iter().any(|entry| entry.value_id == id) {
                tracing::warn!(name, model = id, "model is not in its backend's list");
            }
            warn_about_inherited_key(config, id);
        }
        entries.push(ModelEntry {
            backend: VIRTUAL.to_string(),
            model: name.clone(),
            value_id: format!("{VIRTUAL}/{name}"),
            label: format!("{name} (virtual)"),
        });
    }
    entries
}

/// Every model a definition names. The driver is first, and present even when
/// empty, so that a missing one is caught.
fn model_ids(definition: &VirtualModelConfig) -> Vec<&str> {
    let mut ids = vec![definition.driver.as_str()];
    ids.extend(definition.subagent.as_deref());
    ids.extend(definition.summariser.as_deref());
    if let Some(decisions) = &definition.decisions {
        ids.push(&decisions.model);
        ids.extend(decisions.difficulty.as_deref());
        ids.extend(decisions.stuck.as_deref());
    }
    ids.extend(definition.advisor.as_ref().map(|advisor| advisor.model.as_str()));
    ids
}

/// A backend without its own key inherits the one from `[llm]`. With several
/// providers in play, that sends one provider's key to another.
fn warn_about_inherited_key(config: &Config, id: &str) {
    let inherits = config.backends.iter().any(|backend| {
        id.split_once('/').is_some_and(|(name, _)| name == backend.name)
            && backend.api_key.is_none()
            && backend.base_url != config.llm.base_url
    });
    if inherits && config.llm.api_key.is_some() {
        tracing::warn!(model = id, "backend has no api_key and is sent the one from [llm]; set api_key = \"\" to prevent it");
    }
}

async fn probe_backend(llm: &LlmConfig) -> Result<Vec<String>> {
    // A short request timeout: detection must not inherit the hour-long
    // generation timeout.
    let probing = LlmConfig {
        request_timeout_secs: DETECT_TIMEOUT.as_secs(),
        read_timeout_secs: DETECT_TIMEOUT.as_secs(),
        ..llm.clone()
    };
    let client = crate::llm::LlmClient::new(&probing)?;
    tokio::time::timeout(DETECT_TIMEOUT, client.list_models()).await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BackendConfig;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A one-shot OpenAI-style `/models` endpoint on an OS-assigned port.
    /// Serves a canned response to the first request, then stops.
    fn serve_models(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test endpoint");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}/v1")
    }

    fn config(base_url: String, backends: Vec<BackendConfig>) -> Config {
        Config {
            llm: LlmConfig {
                base_url,
                model: "default-model".into(),
                ..LlmConfig::default()
            },
            backends,
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn detection_merges_backends_and_prefixes_ids() {
        let default_url = serve_models(r#"{"data":[{"id":"default-model"},{"id":"other"}]}"#);
        let extra_url = serve_models(r#"{"data":[{"id":"mistral-small-latest"}]}"#);
        let cfg = config(
            default_url,
            vec![BackendConfig {
                name: "mistral".into(),
                base_url: extra_url,
                ..BackendConfig::default()
            }],
        );
        let catalog = detect(&cfg).await;
        let ids: Vec<&str> = catalog.entries.iter().map(|e| e.value_id.as_str()).collect();
        assert!(ids.contains(&"default/default-model"), "ids: {ids:?}");
        assert!(ids.contains(&"default/other"), "ids: {ids:?}");
        assert!(ids.contains(&"mistral/mistral-small-latest"), "ids: {ids:?}");
        assert_eq!(catalog.default_value_id, "default/default-model");
        // Entries are sorted by value id, so the catalog is stable.
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
    }

    #[tokio::test]
    async fn usable_virtual_models_are_listed_and_the_default_stays() {
        let mut cfg = config("http://127.0.0.1:1/v1".into(), Vec::new());
        let define = |name: &str, driver: &str| VirtualModelConfig {
            name: name.into(),
            driver: driver.into(),
            ..VirtualModelConfig::default()
        };
        let plain = detect(&cfg).await;
        cfg.virtual_models = vec![
            define("good", "default/default-model"),
            define("good", "default/other"),
            define("unknown-backend", "nope/m"),
            define("no-driver", ""),
            define("", "default/m"),
            VirtualModelConfig { subagent: Some("nope/m".into()), ..define("bad-role", "default/m") },
        ];
        let catalog = detect(&cfg).await;
        let added: Vec<&str> = catalog
            .entries
            .iter()
            .filter(|entry| !plain.entries.contains(entry))
            .map(|entry| entry.value_id.as_str())
            .collect();
        assert_eq!(added, ["virtual/good"]);
        assert_eq!(catalog.default_value_id, plain.default_value_id);
    }

    #[tokio::test]
    async fn unreachable_backend_is_skipped_not_fatal() {
        // Port 1 on localhost is never the test endpoint: connection refused.
        let cfg = config(
            "http://127.0.0.1:1/v1".into(),
            vec![BackendConfig {
                name: "dead".into(),
                base_url: "http://127.0.0.1:1/v1".into(),
                ..BackendConfig::default()
            }],
        );
        let catalog = detect(&cfg).await;
        // The configured default survives even though nothing answered.
        assert_eq!(catalog.entries.len(), 1);
        assert_eq!(catalog.entries[0].value_id, "default/default-model");
        assert_eq!(catalog.entries[0].backend, "default");
    }

    #[tokio::test]
    async fn backend_named_default_is_rejected() {
        let cfg = config(
            "http://127.0.0.1:1/v1".into(),
            vec![BackendConfig {
                name: "default".into(),
                base_url: "http://127.0.0.1:1/v1".into(),
                ..BackendConfig::default()
            }],
        );
        let catalog = detect(&cfg).await;
        assert_eq!(catalog.entries.len(), 1);
        assert!(catalog.entries[0].value_id.starts_with("default/"));
    }

    #[tokio::test]
    async fn default_model_is_present_even_if_endpoint_hides_it() {
        let url = serve_models(r#"{"data":[{"id":"something-else"}]}"#);
        let cfg = config(url, Vec::new());
        let catalog = detect(&cfg).await;
        let ids: Vec<&str> = catalog.entries.iter().map(|e| e.value_id.as_str()).collect();
        assert!(ids.contains(&"default/default-model"), "ids: {ids:?}");
        assert!(ids.contains(&"default/something-else"), "ids: {ids:?}");
    }
}
