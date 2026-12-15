use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use serde::Deserialize;
use uuid::Uuid;

use crate::tools::store::Store;
use crate::{ErrorCode, ErrorContext as _, ErrorKind, Result};

use super::{Script, ScriptMetadata, ScriptParameter, ScriptParameterChoice, ScriptParameterType};

/// The script store's read API (`/api/v1/scripts...`, see fyde-lab/store's
/// `web/api.rs`): unauthenticated, approved scripts only. Knows nothing
/// about scripts business logic beyond translating the store's JSON into
/// the domain types. Abstracted as a trait so callers can be tested against
/// [`MockStoreClient`] instead of a live store.
#[cfg_attr(test, automock)]
#[async_trait]
pub(super) trait StoreClient: Send + Sync {
    /// Every script the store offers, at its latest approved version, most
    /// recently updated first.
    async fn list_scripts(&self) -> Result<Vec<ScriptMetadata>>;

    /// Script `id` at its latest approved version, its content included.
    /// Fails with [`ErrorCode::ScriptNotFound`] if the store has no
    /// approved version of it.
    async fn fetch_script(&self, id: Uuid) -> Result<Script>;
}

/// The production [`StoreClient`], over HTTP.
pub(super) struct HttpStoreClient {
    store: Store,
}

impl HttpStoreClient {
    pub(super) fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl StoreClient for HttpStoreClient {
    async fn list_scripts(&self) -> Result<Vec<ScriptMetadata>> {
        let list: ApiScriptsList = self
            .store
            .get_json(self.store.url("api/v1/scripts")?)
            .await
            .context("failed to list the store's scripts")?;
        list.scripts
            .into_iter()
            .map(|script| Ok(metadata_into_domain(script)?.0))
            .collect()
    }

    async fn fetch_script(&self, id: Uuid) -> Result<Script> {
        let script: ApiScript = match self
            .store
            .get_json(self.store.url(&format!("api/v1/scripts/{id}"))?)
            .await
        {
            Err(err) if err.code() == ErrorCode::NotFoundOnServer => {
                return Err(ErrorKind::ScriptNotFound(id).into());
            }
            result => {
                result.with_context(|| format!("failed to fetch script {id} from the store"))?
            }
        };
        into_domain(script)
    }
}

/// `GET /api/v1/scripts`'s body.
#[derive(Deserialize)]
struct ApiScriptsList {
    scripts: Vec<ApiScript>,
}

/// A script as the store's API serves it. Only what the SDK reads: the
/// store may add fields.
#[derive(Deserialize)]
struct ApiScript {
    id: Uuid,
    name: String,
    version: u64,
    last_updated: i64,
    #[serde(default)]
    description: String,
    #[serde(default)]
    short_description: String,
    #[serde(default)]
    allowed_domains: Vec<String>,
    #[serde(rename = "type")]
    script_type: String,
    #[serde(default)]
    parameters: BTreeMap<String, ApiScriptParameter>,
    icon_id: Option<Uuid>,
    url: String,
    /// Only on a single script's answer, not in the listing.
    source: Option<String>,
}

#[derive(Deserialize)]
struct ApiScriptParameter {
    label: String,
    #[serde(default)]
    placeholder: String,
    #[serde(rename = "type")]
    parameter_type: String,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    secret: bool,
    #[serde(default)]
    choices: Vec<ApiScriptParameterChoice>,
}

#[derive(Deserialize)]
struct ApiScriptParameterChoice {
    value: String,
    label: String,
}

/// An unknown parameter type falls back to
/// [`ScriptParameterType::String`] rather than failing the whole script,
/// since it's just a form-rendering hint.
fn parameter_type_into_domain(parameter_type: &str) -> ScriptParameterType {
    match parameter_type {
        "number" => ScriptParameterType::Number,
        "boolean" => ScriptParameterType::Boolean,
        _ => ScriptParameterType::String,
    }
}

fn parameters_into_domain(
    parameters: BTreeMap<String, ApiScriptParameter>,
) -> HashMap<String, ScriptParameter> {
    parameters
        .into_iter()
        .map(|(key, parameter)| {
            (
                key,
                ScriptParameter {
                    label: parameter.label,
                    placeholder: parameter.placeholder,
                    parameter_type: parameter_type_into_domain(&parameter.parameter_type),
                    required: parameter.required,
                    secret: parameter.secret,
                    choices: parameter
                        .choices
                        .into_iter()
                        .map(|choice| ScriptParameterChoice {
                            value: choice.value,
                            label: choice.label,
                        })
                        .collect(),
                },
            )
        })
        .collect()
}

/// The store's script as [`ScriptMetadata`], with its source if it came
/// with one.
fn metadata_into_domain(script: ApiScript) -> Result<(ScriptMetadata, Option<String>)> {
    let script_type = script
        .script_type
        .parse()
        .context("failed to parse script type returned by the store")?;
    Ok((
        ScriptMetadata {
            id: script.id,
            name: script.name,
            description: script.description,
            short_description: script.short_description,
            // The store serves approved scripts only, to everyone.
            is_public: true,
            icon_id: script.icon_id,
            allowed_domains: script.allowed_domains,
            version: script.version,
            last_updated: script.last_updated,
            script_type,
            parameters: parameters_into_domain(script.parameters),
            url: script.url,
        },
        script.source,
    ))
}

/// The store's script as a [`Script`]: it must come with its source.
fn into_domain(script: ApiScript) -> Result<Script> {
    let id = script.id;
    let (metadata, source) = metadata_into_domain(script)?;
    let source = source.ok_or_else(|| {
        ErrorKind::InvalidResponse(format!("the store served script {id} without its source"))
    })?;
    Ok(Script {
        id: metadata.id,
        name: metadata.name,
        description: metadata.description,
        short_description: metadata.short_description,
        is_public: metadata.is_public,
        icon_id: metadata.icon_id,
        allowed_domains: metadata.allowed_domains,
        version: metadata.version,
        script: source,
        last_updated: metadata.last_updated,
        script_type: metadata.script_type,
        parameters: metadata.parameters,
        url: metadata.url,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::domains::scripts::ScriptType;
    use crate::tools::store::fake_store;

    const ID: &str = "0193a0b4-7c3e-7f00-8000-000000000001";
    const ICON_ID: &str = "0193a0b4-7c3e-7f00-8000-0000000000ff";

    fn api_script(with_source: bool) -> serde_json::Value {
        let mut script = json!({
            "id": ID,
            "name": "Ameli",
            "version": 3,
            "last_updated": 1_765_000_000,
            "description": "Vos remboursements",
            "short_description": "Remboursements",
            "allowed_domains": ["ameli.fr"],
            "type": "scraper",
            "parameters": {
                "username": {"label": "Identifiant", "type": "string", "required": true},
                "method": {
                    "label": "Méthode",
                    "placeholder": "",
                    "type": "string",
                    "choices": [{"value": "sms", "label": "SMS"}]
                },
                "days": {"label": "Jours", "type": "number"},
                "password": {"label": "Mot de passe", "type": "string", "secret": true}
            },
            "icon_id": ICON_ID,
            "uses_browser": true,
            "url": format!("https://store.example/api/v1/scripts/{ID}/versions/3"),
        });
        if with_source {
            script["source"] = json!("return 42");
        }
        script
    }

    async fn client(routes: Vec<(&'static str, u16, &'static str, Vec<u8>)>) -> HttpStoreClient {
        HttpStoreClient::new(fake_store(routes).await)
    }

    fn json_route(
        path: &'static str,
        body: serde_json::Value,
    ) -> (&'static str, u16, &'static str, Vec<u8>) {
        (
            path,
            200,
            "application/json",
            serde_json::to_vec(&body).unwrap(),
        )
    }

    #[tokio::test]
    async fn list_scripts_reads_the_stores_listing() {
        let client = client(vec![json_route(
            "/api/v1/scripts",
            json!({"scripts": [api_script(false)]}),
        )])
        .await;

        let scripts = client.list_scripts().await.unwrap();

        assert_eq!(scripts.len(), 1);
        let script = &scripts[0];
        assert_eq!(script.id().to_string(), ID);
        assert_eq!(script.name(), "Ameli");
        assert_eq!(script.version(), 3);
        assert_eq!(script.script_type(), ScriptType::Scraper);
        assert!(script.is_public());
        assert_eq!(script.icon_id().unwrap().to_string(), ICON_ID);
        assert_eq!(script.allowed_domains(), ["ameli.fr"]);
        assert_eq!(
            script.url(),
            format!("https://store.example/api/v1/scripts/{ID}/versions/3")
        );
        let parameters = script.parameters();
        assert!(parameters["username"].required);
        assert!(parameters["password"].secret);
        assert_eq!(
            parameters["days"].parameter_type,
            ScriptParameterType::Number
        );
        assert_eq!(parameters["method"].choices[0].value, "sms");
    }

    #[tokio::test]
    async fn fetch_script_reads_the_script_with_its_source() {
        let client = client(vec![json_route(
            "/api/v1/scripts/0193a0b4-7c3e-7f00-8000-000000000001",
            api_script(true),
        )])
        .await;

        let script = client.fetch_script(ID.parse().unwrap()).await.unwrap();

        assert_eq!(script.script(), "return 42");
        assert_eq!(script.version(), 3);
        assert_eq!(
            script.url(),
            format!("https://store.example/api/v1/scripts/{ID}/versions/3")
        );
    }

    #[tokio::test]
    async fn fetch_script_fails_as_not_found_for_a_script_the_store_lacks() {
        let client = client(Vec::new()).await;

        let err = client.fetch_script(Uuid::now_v7()).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::ScriptNotFound);
    }

    #[tokio::test]
    async fn fetch_script_fails_without_a_source() {
        let client = client(vec![json_route(
            "/api/v1/scripts/0193a0b4-7c3e-7f00-8000-000000000001",
            api_script(false),
        )])
        .await;

        let err = client.fetch_script(ID.parse().unwrap()).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidServerResponse);
    }

    #[tokio::test]
    async fn list_scripts_fails_on_an_unknown_script_type() {
        let mut script = api_script(false);
        script["type"] = json!("widget");
        let client = client(vec![json_route(
            "/api/v1/scripts",
            json!({"scripts": [script]}),
        )])
        .await;

        let err = client.list_scripts().await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidScriptType);
    }
}
