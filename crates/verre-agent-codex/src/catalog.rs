use std::{collections::BTreeMap, path::Path};

use serde_json::{json, Value};
use verre_agent_api::{AgentError, Result};
use verre_proto::{rpc::ErrorCode, ConfigCategory, ConfigChoice, ConfigOption};

use crate::{
    bad_request,
    mapping::{array, string},
    unavailable, App,
};

/// A method an older Codex does not have, so its list is simply not offered.
fn offered_by_older_codex(error: &AgentError) -> bool {
    matches!(error.code, ErrorCode::NotResumable | ErrorCode::BadRequest)
}

#[derive(Default)]
pub(crate) struct Catalog {
    models: Vec<Value>,
    modes: Vec<Value>,
    permissions: Vec<Value>,
    approvals: Option<Vec<Value>>,
    sandboxes: Option<Vec<Value>>,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    default_permissions: Option<String>,
    default_approval: Option<String>,
    default_sandbox: Option<String>,
    default_service_tier: Option<String>,
    /// Codex's own `fast_mode` feature switch; off hides the speed choice as Codex does.
    speed_disabled: bool,
    /// Enabled MCP server names from `config/read`, disabled during isolated title runs.
    mcp_servers: Vec<String>,
    /// Why a list Codex offers could not be read, so the options shown would miss choices.
    pub(crate) unread: Option<String>,
}

/// The tier Codex documents as standard speed.
const STANDARD_TIER: &str = "default";

impl Catalog {
    pub(crate) async fn load(app: &App, cwd: Option<&Path>) -> Result<Self> {
        let mut catalog = Self {
            models: pages(app, "model/list", json!({})).await?,
            ..Self::default()
        };
        let mut unread = None;
        let mut note = |error: AgentError| {
            if !offered_by_older_codex(&error) {
                unread.get_or_insert(error.message);
            }
        };
        match app.call("collaborationMode/list", json!({})).await {
            Ok(response) => catalog.modes = array(&response["data"]).to_vec(),
            Err(error) => note(error),
        }
        let params = cwd.map_or_else(|| json!({}), |cwd| json!({"cwd": cwd}));
        match pages(app, "permissionProfile/list", params).await {
            Ok(permissions) => catalog.permissions = permissions,
            Err(error) => note(error),
        }
        let params = cwd.map_or_else(|| json!({}), |cwd| json!({"cwd": cwd}));
        let config = app.call("config/read", params).await;
        if let Err(error) = &config {
            note(error.clone());
        }
        if let Ok(response) = config {
            let config = &response["config"];
            catalog.configured_model = string(config, "model");
            catalog.configured_effort = string(config, "model_reasoning_effort");
            catalog.default_approval = choice_id(&config["approval_policy"]);
            catalog.default_sandbox = string(config, "sandbox_mode");
            catalog.default_service_tier = string(config, "service_tier");
            catalog.speed_disabled = config["features"]["fast_mode"] == false;
            if let Some(servers) = config["mcp_servers"].as_object() {
                catalog.mcp_servers = servers
                    .iter()
                    .filter(|(_, value)| value["enabled"] != false)
                    .map(|(name, _)| name.clone())
                    .collect();
                catalog.mcp_servers.sort();
            }
            catalog.default_permissions = string(config, "default_permissions").or_else(|| {
                match catalog.default_sandbox.as_deref()? {
                    "read-only" => Some(":read-only".into()),
                    "workspace-write" => Some(":workspace".into()),
                    "danger-full-access" => Some(":danger-full-access".into()),
                    _ => None,
                }
            });
        }
        let requirements = match app.call("configRequirements/read", json!({})).await {
            Ok(mut response) => response["requirements"].take(),
            Err(error) => {
                note(error);
                Value::Null
            }
        };
        catalog.approvals = requirements["allowedApprovalPolicies"].as_array().cloned();
        catalog.sandboxes = requirements["allowedSandboxModes"].as_array().cloned();
        catalog.unread = unread;
        Ok(catalog)
    }

    fn model(&self, selected: &BTreeMap<String, String>) -> Option<&Value> {
        let lookup = |id: &str| self.models.iter().find(|entry| model_id(entry) == Some(id));
        if let Some(id) = selected.get("model") {
            return lookup(id);
        }
        self.configured_model
            .as_deref()
            .and_then(lookup)
            .or_else(|| self.models.iter().find(|entry| entry["isDefault"] == true))
    }

    pub(crate) fn mcp_servers(&self) -> &[String] {
        &self.mcp_servers
    }

    /// Picks the lightest runnable model from this account's catalog and its lowest supported
    /// reasoning effort for isolated title generation.
    pub(crate) fn title_target(
        &self,
        selected: &BTreeMap<String, String>,
    ) -> (Option<String>, Option<String>) {
        let fast = self
            .models
            .iter()
            .filter(|entry| {
                model_id(entry).is_some()
                    && entry["hidden"] != true
                    && !entry["upgrade"].is_string()
            })
            .filter_map(|entry| {
                let id = model_id(entry)?;
                let lower = id.to_ascii_lowercase();
                let desc = entry["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let rank = if lower.contains("nano")
                    || lower.contains("spark")
                    || lower.contains("mini")
                {
                    0
                } else if desc.contains("cheapest")
                    || desc.contains("affordable")
                    || desc.contains("low-cost")
                {
                    1
                } else {
                    return None;
                };
                Some((rank, entry))
            })
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, entry)| entry);
        let chosen = fast.or_else(|| self.model(selected));
        let model = chosen.and_then(model_id).map(str::to_owned);
        let effort = chosen.and_then(lowest_effort_for_model);
        (model, effort)
    }

    pub(crate) fn options(&self, selected: &BTreeMap<String, String>) -> Vec<ConfigOption> {
        let model = self.model(selected);
        let models = self.models.iter().filter_map(|model| {
            let id = model_id(model)?;
            Some(choice(
                id,
                model["displayName"].as_str().unwrap_or(id),
                string(model, "description"),
            ))
        });
        let efforts: Vec<_> = model
            .into_iter()
            .flat_map(|entry| array(&entry["supportedReasoningEfforts"]))
            .filter_map(|entry| {
                let id = entry["reasoningEffort"].as_str()?;
                Some(choice(id, id, string(entry, "description")))
            })
            .collect();
        let effort = self
            .configured_effort
            .as_deref()
            .filter(|id| efforts.iter().any(|choice| choice.value == *id))
            .or_else(|| model?.get("defaultReasoningEffort")?.as_str());
        let speeds = self.speeds(model);
        let modes = self.modes.iter().filter_map(|entry| {
            let id = entry["mode"].as_str()?;
            Some(choice(id, entry["name"].as_str().unwrap_or(id), None))
        });
        let permissions: Vec<_> = self
            .permissions
            .iter()
            .filter(|profile| profile["allowed"] != false)
            .filter_map(|profile| {
                let id = profile["id"].as_str()?;
                let name = match id {
                    ":read-only" => "Read only",
                    ":workspace" => "Workspace",
                    ":danger-full-access" => "Full access",
                    other => profile["name"].as_str().unwrap_or(other),
                };
                let description = string(profile, "description").or_else(|| {
                    (id == ":danger-full-access").then(|| "No sandbox restrictions".into())
                });
                Some(choice(id, name, description))
            })
            .collect();
        let approvals: Vec<_> = match &self.approvals {
            Some(allowed) => allowed.iter().filter_map(choice_id).collect(),
            None => ["on-request", "never"]
                .into_iter()
                .chain(
                    self.default_approval
                        .as_deref()
                        .filter(|value| !matches!(*value, "on-request" | "never")),
                )
                .map(str::to_owned)
                .collect(),
        };
        let approvals = approvals.iter().map(|id| match id.as_str() {
            "on-request" => choice(
                id,
                "On request",
                Some("Ask for approval when needed".into()),
            ),
            "never" => choice(
                id,
                "Never ask",
                Some("Run commands and edits without approval prompts".into()),
            ),
            value if value.starts_with('{') => choice(id, "Granular", None),
            value => choice(id, value, None),
        });
        let sandboxes = self
            .sandbox_modes()
            .into_iter()
            .filter(|_| permissions.is_empty())
            .map(|id| {
                let (name, description) = match id {
                    "read-only" => ("Read only", None),
                    "workspace-write" => ("Workspace", None),
                    "danger-full-access" => ("Full access", Some("No sandbox restrictions".into())),
                    value => (value, None),
                };
                choice(id, name, description)
            })
            .collect::<Vec<_>>();
        let mut options: Vec<_> = [
            option(
                "model",
                "Model",
                ConfigCategory::Model,
                selected,
                model.and_then(model_id),
                models,
            ),
            option(
                "effort",
                "Reasoning effort",
                ConfigCategory::ThoughtLevel,
                selected,
                effort,
                efforts.into_iter(),
            ),
            option(
                "serviceTier",
                "Speed",
                ConfigCategory::Other,
                selected,
                self.default_service_tier
                    .as_deref()
                    .or_else(|| model.and_then(|model| model["defaultServiceTier"].as_str()))
                    .or(Some(STANDARD_TIER)),
                speeds.into_iter(),
            ),
            option(
                "mode",
                "Collaboration mode",
                ConfigCategory::Mode,
                selected,
                self.modes
                    .iter()
                    .find(|mode| mode["mode"] == "default")
                    .and_then(|mode| mode["mode"].as_str()),
                modes,
            ),
            option(
                "permissions",
                "Sandbox profile",
                ConfigCategory::Mode,
                selected,
                self.default_permissions.as_deref(),
                permissions.into_iter(),
            ),
            option(
                "approvalPolicy",
                "Approval policy",
                ConfigCategory::Mode,
                selected,
                self.default_approval.as_deref(),
                approvals,
            ),
            option(
                "sandbox",
                "Sandbox",
                ConfigCategory::Mode,
                selected,
                self.default_sandbox.as_deref(),
                sandboxes.into_iter(),
            ),
        ]
        .into_iter()
        .filter(|entry| !entry.choices.is_empty())
        .collect();
        verre_agent_api::normalize_option_danger(&mut options);
        options
    }

    /// Standard speed plus the service tiers the model offers, named as Codex names them. Empty when
    /// the model offers none.
    fn speeds(&self, model: Option<&Value>) -> Vec<ConfigChoice> {
        let Some(model) = model.filter(|_| !self.speed_disabled) else {
            return Vec::new();
        };
        let mut tiers: Vec<_> = array(&model["serviceTiers"])
            .iter()
            .filter_map(|tier| {
                let id = tier["id"].as_str()?;
                Some(choice(
                    id,
                    tier["name"].as_str().unwrap_or(id),
                    string(tier, "description"),
                ))
            })
            .collect();
        if tiers.is_empty() && model.get("serviceTiers").is_none() {
            tiers = array(&model["additionalSpeedTiers"])
                .iter()
                .filter_map(Value::as_str)
                .map(|id| choice(id, id, None))
                .collect();
        }
        tiers.retain(|tier| tier.value != STANDARD_TIER);
        if tiers.is_empty() {
            return tiers;
        }
        std::iter::once(choice(STANDARD_TIER, "Standard", None))
            .chain(tiers)
            .collect()
    }

    fn sandbox_modes(&self) -> Vec<&str> {
        match &self.sandboxes {
            Some(allowed) => allowed.iter().filter_map(Value::as_str).collect(),
            None => vec!["read-only", "workspace-write", "danger-full-access"],
        }
    }

    pub(crate) fn validate(
        &self,
        id: &str,
        value: &str,
        selected: &BTreeMap<String, String>,
    ) -> Result<()> {
        let advertised = self
            .options(selected)
            .iter()
            .find(|option| option.id == id)
            .map(|option| option.choices.iter().any(|choice| choice.value == value));
        let permitted =
            advertised.unwrap_or_else(|| match id {
                "sandbox" => self.sandbox_modes().contains(&value),
                _ => false,
            }) || (id == "approvalPolicy" && self.approvals.is_none() && value == "untrusted");
        if permitted {
            Ok(())
        } else {
            Err(bad_request(format!(
                "Unsupported Codex option {id}={value}"
            )))
        }
    }

    pub(crate) fn start_params(
        &self,
        cwd: &Path,
        selected: &BTreeMap<String, String>,
    ) -> Result<(Value, Value)> {
        if selected.contains_key("permissions") && selected.contains_key("sandbox") {
            return Err(bad_request(
                "Codex permissions and sandbox cannot be selected together",
            ));
        }
        let mut thread = json!({ "cwd": cwd });
        let mut turn = json!({});
        for (id, value) in selected {
            self.validate(id, value, selected)?;
            match id.as_str() {
                "mode" => {}
                "effort" => turn["effort"] = json!(value),
                "approvalPolicy" => thread[id] = approval_value(value),
                _ => thread[id] = json!(value),
            }
        }
        Ok((thread, turn))
    }

    pub(crate) fn collaboration(
        &self,
        mode: &str,
        selected: &BTreeMap<String, String>,
    ) -> Result<Value> {
        self.validate("mode", mode, selected)?;
        let model = selected
            .get("model")
            .map(String::as_str)
            .or_else(|| self.model(selected).and_then(model_id))
            .ok_or_else(|| bad_request("Codex collaboration mode requires a model"))?;
        let mut settings = json!({"model": model});
        if let Some(effort) = selected.get("effort") {
            settings["reasoning_effort"] = json!(effort);
        }
        Ok(json!({"mode": mode, "settings": settings}))
    }
}

fn model_id(model: &Value) -> Option<&str> {
    model["model"].as_str().or_else(|| model["id"].as_str())
}

fn choice(value: &str, name: &str, description: Option<String>) -> ConfigChoice {
    ConfigChoice {
        value: value.to_owned(),
        name: name.to_owned(),
        description,
        group: None,
        danger: false,
    }
}

fn option(
    id: &str,
    name: &str,
    category: ConfigCategory,
    selected: &BTreeMap<String, String>,
    default: Option<&str>,
    choices: impl Iterator<Item = ConfigChoice>,
) -> ConfigOption {
    ConfigOption {
        id: id.into(),
        name: name.into(),
        description: None,
        category,
        current_value: selected
            .get(id)
            .cloned()
            .or_else(|| default.map(str::to_owned))
            .unwrap_or_default(),
        choices: choices.collect(),
    }
}

pub(crate) fn choice_id(value: &Value) -> Option<String> {
    if let Some(value) = value.as_str() {
        Some(value.to_owned())
    } else if value.is_object() {
        Some(value.to_string())
    } else {
        None
    }
}

pub(crate) fn approval_value(value: &str) -> Value {
    if value.starts_with('{') {
        serde_json::from_str(value).unwrap_or_else(|_| json!(value))
    } else {
        json!(value)
    }
}

pub(crate) async fn pages(app: &App, method: &str, mut params: Value) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    loop {
        let mut page = app.call(method, params.clone()).await?;
        if let Some(items) = page["data"].as_array_mut() {
            entries.append(items);
        }
        let Some(cursor) = string(&page, "nextCursor") else {
            return Ok(entries);
        };
        if params["cursor"] == cursor {
            return Err(unavailable(format!("Codex {method} repeated its cursor")));
        }
        params["cursor"] = json!(cursor);
    }
}

pub(crate) fn open_browser(url: &str) -> Result<()> {
    if !url.starts_with("https://")
        && !url.starts_with("http://localhost:")
        && !url.starts_with("http://127.0.0.1:")
    {
        return Err(unavailable("Codex returned an unsupported sign-in URL"));
    }
    if url.contains(['\0', '\r', '\n']) {
        return Err(unavailable("Codex returned an invalid sign-in URL"));
    }
    launch_browser(url)
}

#[cfg(windows)]
fn launch_browser(url: &str) -> Result<()> {
    use std::ptr::null;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let url: Vec<u16> = url.encode_utf16().chain([0]).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        return Err(unavailable("Could not open the Codex sign-in URL"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn launch_browser(url: &str) -> Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut opener = std::process::Command::new(opener);
    #[cfg(target_os = "linux")]
    verre_agent_api::process::remove_appimage_environment(&mut opener);
    let status = opener
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !status.is_ok_and(|status| status.success()) {
        return Err(unavailable("Could not open the Codex sign-in URL"));
    }
    Ok(())
}

fn lowest_effort_for_model(entry: &Value) -> Option<String> {
    let supported: Vec<&str> = array(&entry["supportedReasoningEfforts"])
        .iter()
        .filter_map(|item| item["reasoningEffort"].as_str())
        .collect();
    for preferred in ["none", "minimal", "low", "medium"] {
        if supported.contains(&preferred) {
            return Some(preferred.to_owned());
        }
    }
    supported.first().map(|effort| (*effort).to_owned())
}

#[cfg(test)]
#[test]
fn preview_resolves_native_defaults_without_setting_turn_overrides() {
    let mut catalog = Catalog {
        models: vec![
            json!({"id": "first", "isDefault": true, "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": [{"reasoningEffort": "medium"}]}),
            json!({"id": "second", "defaultReasoningEffort": "low",
                "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "high"}]}),
        ],
        configured_model: Some("second".into()),
        configured_effort: Some("high".into()),
        ..Catalog::default()
    };
    let preview = |catalog: &Catalog, selected: &BTreeMap<String, String>| {
        catalog
            .options(selected)
            .into_iter()
            .filter(|o| matches!(o.id.as_str(), "model" | "effort"))
            .map(|o| o.current_value)
            .collect::<Vec<_>>()
    };
    let empty = BTreeMap::new();
    let cwd = Path::new("project");
    assert_eq!(preview(&catalog, &empty), ["second", "high"]);
    assert_eq!(
        catalog.start_params(cwd, &empty).unwrap(),
        (json!({"cwd": cwd}), json!({}))
    );
    let low = BTreeMap::from([("effort".into(), "low".into())]);
    assert_eq!(preview(&catalog, &low), ["second", "low"]);
    assert_eq!(
        catalog.start_params(cwd, &low).unwrap(),
        (json!({"cwd": cwd}), json!({"effort": "low"}))
    );
    let switch = BTreeMap::from([("model".into(), "first".into())]);
    assert_eq!(preview(&catalog, &switch), ["first", "medium"]);
    assert!(catalog.validate("effort", "high", &switch).is_err());
    catalog.configured_effort = None;
    assert_eq!(preview(&catalog, &empty), ["second", "low"]);
    catalog.configured_model = Some("removed".into());
    assert_eq!(preview(&catalog, &empty), ["first", "medium"]);
}

#[cfg(test)]
#[test]
fn title_target_prefers_fast_non_legacy_model_with_lowest_effort() {
    let catalog = Catalog {
        models: vec![
            json!({
                "id": "gpt-6-heavy",
                "isDefault": true,
                "supportedReasoningEfforts": [{"reasoningEffort": "medium"}, {"reasoningEffort": "high"}]
            }),
            json!({
                "id": "gpt-5-mini-old",
                "upgrade": "gpt-6-mini",
                "supportedReasoningEfforts": [{"reasoningEffort": "low"}]
            }),
            json!({
                "id": "gpt-6-mini",
                "supportedReasoningEfforts": [{"reasoningEffort": "minimal"}, {"reasoningEffort": "low"}]
            }),
        ],
        ..Catalog::default()
    };
    let selected = BTreeMap::from([("model".into(), "gpt-6-heavy".into())]);
    assert_eq!(
        catalog.title_target(&selected),
        (Some("gpt-6-mini".into()), Some("minimal".into()))
    );

    let single = Catalog {
        models: vec![catalog.models[0].clone()],
        ..Catalog::default()
    };
    assert_eq!(
        single.title_target(&selected),
        (Some("gpt-6-heavy".into()), Some("medium".into()))
    );
}
