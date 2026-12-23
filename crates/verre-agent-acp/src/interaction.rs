use std::collections::BTreeMap;

use serde_json::{json, Map, Number, Value};
use verre_agent_api::{jsonrpc::RemoteError, AgentError, Result};
use verre_proto::{
    rpc::ErrorCode, InteractionRequest, PermissionOption, PermissionOptionKind, Question,
    QuestionChoice, RequestBody, RequestResolution,
};

use crate::mapping::{array, string};

const PERMISSION: &str = "session/request_permission";

pub fn cancelled(method: &str) -> Value {
    if method == PERMISSION {
        json!({ "outcome": { "outcome": "cancelled" } })
    } else {
        json!({ "action": "cancel" })
    }
}

pub enum Interaction {
    Permission(Option<Value>),
    Form(BTreeMap<String, Field>),
}

pub struct Field {
    choices: BTreeMap<String, String>,
    kind: &'static str,
    multiple: bool,
    required: bool,
    companion: Option<String>,
}

impl Interaction {
    pub fn parse(
        method: &str,
        params: &Value,
        request_id: String,
        kiro: bool,
    ) -> std::result::Result<(Self, InteractionRequest), RemoteError> {
        let (kind, call_id, title, detail, body) = if method == PERMISSION {
            let tool = &params["toolCall"];
            let context = &params["_meta"]["kiro"]["consent"];
            let consent = if kiro && context.is_object() {
                workspace_consent(context)
            } else {
                None
            };
            let options = array(&params["options"])
                .filter_map(permission)
                .filter_map(|mut option| {
                    if kiro && context.is_object() && persistent(option.kind) {
                        consent.as_ref()?;
                        option.label = format!("{} in this workspace", option.label);
                    }
                    Some(option)
                })
                .collect();
            let detail = (kiro && context.is_object())
                .then(|| consent_resource(context))
                .flatten()
                .map(str::to_owned);
            (
                Self::Permission(consent),
                string(tool, "toolCallId"),
                string(tool, "title").unwrap_or_else(|| "Permission request".into()),
                detail,
                RequestBody::Permission { options },
            )
        } else {
            let schema = &params["requestedSchema"];
            if !matches!(params["mode"].as_str(), Some("form") | None)
                || !schema["properties"].is_object()
            {
                return Err(invalid("Only session-scoped form elicitation is supported"));
            }
            let mut raw = Vec::new();
            for (id, property) in schema["properties"].as_object().into_iter().flatten() {
                let required = array(&schema["required"]).any(|field| field.as_str() == Some(id));
                let (field, question) = parse_field(id, property, required)?;
                raw.push((id.clone(), field, question));
            }
            let plain_optional_text = |candidate: &str| {
                raw.iter().any(|(id, field, _)| {
                    id == candidate
                        && !field.required
                        && field.kind == "string"
                        && !field.multiple
                        && field.choices.is_empty()
                })
            };
            let mut companions = BTreeMap::new();
            let mut folded = std::collections::BTreeSet::new();
            for (id, field, _) in &raw {
                if field.required || field.kind != "string" || field.choices.is_empty() {
                    continue;
                }
                let companion = [format!("{id}__other"), format!("{id}_other")]
                    .into_iter()
                    .find(|candidate| {
                        !folded.contains(candidate) && plain_optional_text(candidate)
                    });
                if let Some(companion) = companion {
                    folded.insert(companion.clone());
                    companions.insert(id.clone(), companion);
                }
            }
            let mut fields = BTreeMap::new();
            let mut questions = Vec::new();
            for (id, mut field, mut question) in raw {
                if folded.contains(&id) {
                    continue;
                }
                if let Some(companion) = companions.remove(&id) {
                    field.companion = Some(companion);
                    question.allow_free_text = true;
                }
                fields.insert(id, field);
                questions.push(question);
            }
            if questions.iter().all(|q| question_number(&q.id).is_some()) {
                questions.sort_by_key(|q| question_number(&q.id).unwrap_or(usize::MAX));
            }
            let message = string(params, "message");
            (
                Self::Form(fields),
                string(params, "toolCallId"),
                message.clone().unwrap_or_else(|| "Agent question".into()),
                message,
                RequestBody::Questions { questions },
            )
        };
        Ok((
            kind,
            InteractionRequest {
                request_id,
                call_id,
                title,
                detail,
                body,
                blocking: true,
                expires_at: None,
                resolution: None,
            },
        ))
    }

    pub fn cancel(&self) -> Value {
        cancelled(if matches!(self, Self::Permission(_)) {
            PERMISSION
        } else {
            "elicitation/create"
        })
    }

    pub fn reply(&self, body: &RequestBody, resolution: &RequestResolution) -> Result<Value> {
        match (self, body, resolution) {
            (_, _, RequestResolution::Cancelled) => Ok(self.cancel()),
            (
                Self::Permission(consent),
                RequestBody::Permission { options },
                RequestResolution::Selected { option_id },
            ) => {
                let option = options
                    .iter()
                    .find(|option| option.id == *option_id)
                    .ok_or_else(bad_answer)?;
                let mut result =
                    json!({ "outcome": { "outcome": "selected", "optionId": option_id } });
                if let Some(consent) = consent.as_ref().filter(|_| persistent(option.kind)) {
                    result["_meta"] = json!({ "kiro": { "consent": consent } });
                }
                Ok(result)
            }
            (Self::Form(fields), _, RequestResolution::Answered { answers }) => {
                let mut content = Map::new();
                for id in answers.keys() {
                    if !fields.contains_key(id) {
                        return Err(bad_answer());
                    }
                }
                for (id, field) in fields {
                    let Some(values) = answers.get(id).filter(|values| !values.is_empty()) else {
                        if field.required {
                            return Err(bad_answer());
                        }
                        continue;
                    };
                    if let Some(companion_id) = &field.companion {
                        let mut selected = Vec::new();
                        let mut extra = Vec::new();
                        for value in values {
                            if field.choices.contains_key(value) {
                                if !selected.contains(value) {
                                    selected.push(value.clone());
                                }
                            } else if !value.trim().is_empty() {
                                extra.push(value.as_str());
                            }
                        }
                        if !selected.is_empty() {
                            if field.multiple {
                                content.insert(id.clone(), field.answer(&selected)?);
                            } else if let [one] = selected.as_slice() {
                                content
                                    .insert(id.clone(), field.answer(std::slice::from_ref(one))?);
                            } else {
                                return Err(bad_answer());
                            }
                        }
                        if !extra.is_empty() {
                            content.insert(companion_id.clone(), json!(extra.join("\n")));
                        }
                    } else {
                        content.insert(id.clone(), field.answer(values)?);
                    }
                }
                Ok(json!({ "action": "accept", "content": content }))
            }
            _ => Err(bad_answer()),
        }
    }
}

fn persistent(kind: PermissionOptionKind) -> bool {
    matches!(
        kind,
        PermissionOptionKind::AllowAlways | PermissionOptionKind::RejectAlways
    )
}

fn consent_resource(context: &Value) -> Option<&str> {
    context["triggeringResource"]
        .as_str()
        .or_else(|| context["resource"].as_str())
        .filter(|resource| !resource.is_empty())
}

fn workspace_consent(context: &Value) -> Option<Value> {
    let resource = consent_resource(context)?;
    let root = context["workspaceRoot"].as_str()?;
    if context["persistableConsent"].as_bool() == Some(false)
        || !std::path::Path::new(root).is_absolute()
        || resource.contains(['*', '?', '[', ']', '{', '}', '\0', '\r', '\n'])
    {
        return None;
    }
    Some(json!({ "scope": "workspace", "resource": resource, "workspaceRoot": root }))
}

fn invalid(message: &str) -> RemoteError {
    RemoteError {
        code: -32602,
        message: message.into(),
        data: None,
    }
}

fn bad_answer() -> AgentError {
    AgentError::new(ErrorCode::BadRequest, "Invalid ACP interaction response")
}

fn permission(value: &Value) -> Option<PermissionOption> {
    let id = string(value, "optionId")?;
    let kind = match value["kind"].as_str()? {
        "allow_once" => PermissionOptionKind::AllowOnce,
        "allow_always" => PermissionOptionKind::AllowAlways,
        "reject_once" => PermissionOptionKind::RejectOnce,
        "reject_always" => PermissionOptionKind::RejectAlways,
        _ => return None,
    };
    Some(PermissionOption {
        label: string(value, "name").unwrap_or_else(|| id.clone()),
        id,
        kind,
    })
}

fn parse_field(
    id: &str,
    property: &Value,
    required: bool,
) -> std::result::Result<(Field, Question), RemoteError> {
    let (kind, multiple) = match property["type"].as_str() {
        Some("string") => ("string", false),
        Some("number") => ("number", false),
        Some("integer") => ("integer", false),
        Some("boolean") => ("boolean", false),
        Some("array") => ("string", true),
        _ => return Err(invalid("Unsupported ACP form field")),
    };
    let variants = if multiple {
        &property["items"]
    } else {
        property
    };
    let mut choices = Vec::new();
    let mut values = BTreeMap::new();
    let mut add = |label: &str, value: &str, description: Option<String>| {
        let mut display = label.to_owned();
        if values.contains_key(&display) {
            display = format!("{label} ({value})");
        }
        let description = description.filter(|desc| desc != &display);
        values.insert(display.clone(), value.to_owned());
        choices.push(QuestionChoice {
            label: display,
            description,
        });
    };
    for choice in array(&variants["oneOf"]).chain(array(&variants["anyOf"])) {
        if let Some(value) = choice["const"].as_str() {
            add(
                choice["title"].as_str().unwrap_or(value),
                value,
                string(choice, "description"),
            );
        }
    }
    for (index, value) in array(&variants["enum"])
        .filter_map(Value::as_str)
        .enumerate()
    {
        add(
            variants["enumNames"][index].as_str().unwrap_or(value),
            value,
            None,
        );
    }
    if kind == "boolean" {
        add("true", "true", None);
        add("false", "false", None);
    }
    let title = string(property, "title");
    let description = string(property, "description");
    let (header, text) = match (title, description) {
        (Some(title), Some(desc)) if desc != title => (Some(title), desc),
        (Some(title), _) => (None, title),
        (None, Some(desc)) => (None, desc),
        (None, None) => (None, id.to_owned()),
    };
    Ok((
        Field {
            choices: values,
            kind,
            multiple,
            required,
            companion: None,
        },
        Question {
            id: id.to_owned(),
            header,
            text,
            allow_free_text: choices.is_empty(),
            choices,
            multi_select: multiple,
            required,
        },
    ))
}

fn question_number(id: &str) -> Option<usize> {
    let digits = id.strip_prefix('q')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

impl Field {
    fn answer(&self, values: &[String]) -> Result<Value> {
        let parse = |value: &str| {
            let value = if self.choices.is_empty() {
                value
            } else {
                self.choices
                    .get(value)
                    .map(String::as_str)
                    .ok_or_else(bad_answer)?
            };
            match self.kind {
                "boolean" => value
                    .parse::<bool>()
                    .map(Value::Bool)
                    .map_err(|_| bad_answer()),
                "integer" => value
                    .parse::<i64>()
                    .map(|number| json!(number))
                    .map_err(|_| bad_answer()),
                "number" => value
                    .parse::<f64>()
                    .ok()
                    .and_then(Number::from_f64)
                    .map(Value::Number)
                    .ok_or_else(bad_answer),
                _ => Ok(json!(value)),
            }
        };
        if self.multiple {
            values
                .iter()
                .map(|value| parse(value))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array)
        } else if let [value] = values {
            parse(value)
        } else {
            Err(bad_answer())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiro_persistent_consent_uses_only_the_offered_workspace_and_resource() {
        let cwd = std::env::current_dir().unwrap();
        let mut params = json!({
            "toolCall": {"toolCallId": "call", "title": "Review command"},
            "options": [
                {"optionId": "accept", "name": "Allow", "kind": "allow_once"},
                {"optionId": "always-accept", "name": "Always allow", "kind": "allow_always"}
            ],
            "_meta": {"kiro": {"consent": {
                "capability": "shell", "resource": "npm run *", "triggeringResource": "npm run test",
                "workspaceRoot": cwd, "persistableConsent": true
            }}}
        });
        let selection = |option_id: &str| RequestResolution::Selected {
            option_id: option_id.to_owned(),
        };
        let (protocol, request) =
            Interaction::parse(PERMISSION, &params, "p".into(), true).unwrap();
        assert_eq!(request.detail.as_deref(), Some("npm run test"));
        assert_eq!(
            protocol
                .reply(&request.body, &selection("always-accept"))
                .unwrap(),
            json!({
                "outcome": {"outcome": "selected", "optionId": "always-accept"},
                "_meta": {"kiro": {"consent": {
                    "scope": "workspace", "resource": "npm run test", "workspaceRoot": cwd
                }}}
            })
        );
        assert_eq!(
            protocol.reply(&request.body, &selection("accept")).unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "accept"}})
        );
        params["_meta"]["kiro"]["consent"]["triggeringResource"] = Value::Null;
        let (protocol, request) =
            Interaction::parse(PERMISSION, &params, "p".into(), true).unwrap();
        assert!(protocol
            .reply(&request.body, &selection("always-accept"))
            .is_err());
    }

    #[test]
    fn folds_companion_other_fields_and_orders_numbered_questions() {
        let params = json!({
            "sessionId": "session-1",
            "toolCallId": "ask-1",
            "mode": "form",
            "message": "The agent has 3 questions.",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "q1": {
                        "type": "string",
                        "title": "Which deploy target should we use?",
                        "oneOf": [
                            {"const": "1", "title": "staging", "description": "Pre-production cluster"},
                            {"const": "2", "title": "production"}
                        ]
                    },
                    "q1_other": {
                        "type": "string",
                        "title": "Other",
                        "description": "Optional free-form answer"
                    },
                    "q10": {
                        "type": "string",
                        "title": "Ship it?",
                        "oneOf": [{"const": "1", "title": "Yes"}]
                    },
                    "q10_other": {
                        "type": "string",
                        "title": "Other",
                        "description": "Optional free-form answer"
                    },
                    "q2": {
                        "type": "array",
                        "title": "Which verification stages should run?",
                        "items": {
                            "anyOf": [
                                {"const": "1", "title": "Type checking"},
                                {"const": "2", "title": "Unit tests"},
                                {"const": "3", "title": "Fuzzing"}
                            ]
                        }
                    },
                    "q2_other": {
                        "type": "string",
                        "title": "Other",
                        "description": "Optional free-form answer"
                    }
                }
            }
        });

        let (protocol, request) =
            Interaction::parse("elicitation/create", &params, "e-1".into(), false).unwrap();
        let RequestBody::Questions { ref questions } = request.body else {
            panic!("expected questions");
        };
        let ids: Vec<_> = questions.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, vec!["q1", "q2", "q10"]);
        assert_eq!(questions[0].header, None);
        assert_eq!(questions[0].text, "Which deploy target should we use?");
        assert_eq!(
            questions[0].choices[0].description.as_deref(),
            Some("Pre-production cluster")
        );
        assert!(questions.iter().all(|q| q.allow_free_text && !q.required));
        assert!(!questions[0].multi_select);
        assert!(questions[1].multi_select);

        let choice_reply = protocol
            .reply(
                &request.body,
                &RequestResolution::Answered {
                    answers: BTreeMap::from([
                        ("q1".into(), vec!["production".into()]),
                        ("q2".into(), vec!["Type checking".into(), "Fuzzing".into()]),
                        ("q10".into(), vec!["Yes".into()]),
                    ]),
                },
            )
            .unwrap();
        assert_eq!(
            choice_reply,
            json!({"action": "accept", "content": {"q1": "2", "q2": ["1", "3"], "q10": "1"}})
        );

        let custom_reply = protocol
            .reply(
                &request.body,
                &RequestResolution::Answered {
                    answers: BTreeMap::from([
                        ("q1".into(), vec!["Use canary".into()]),
                        ("q2".into(), vec!["Only integration checks".into()]),
                    ]),
                },
            )
            .unwrap();
        assert_eq!(
            custom_reply,
            json!({"action": "accept", "content": {"q1_other": "Use canary", "q2_other": "Only integration checks"}})
        );

        let combined_reply = protocol
            .reply(
                &request.body,
                &RequestResolution::Answered {
                    answers: BTreeMap::from([(
                        "q2".into(),
                        vec![
                            "Type checking".into(),
                            "Fuzzing".into(),
                            "Run smoke tests too".into(),
                        ],
                    )]),
                },
            )
            .unwrap();
        assert_eq!(
            combined_reply,
            json!({"action": "accept", "content": {"q2": ["1", "3"], "q2_other": "Run smoke tests too"}})
        );

        let deduped_reply = protocol
            .reply(
                &request.body,
                &RequestResolution::Answered {
                    answers: BTreeMap::from([(
                        "q2".into(),
                        vec!["Type checking".into(), "Type checking".into()],
                    )]),
                },
            )
            .unwrap();
        assert_eq!(
            deduped_reply,
            json!({"action": "accept", "content": {"q2": ["1"]}})
        );
    }

    #[test]
    fn preserves_required_and_optional_fields_in_standard_forms() {
        let params = json!({
            "sessionId": "session-1",
            "mode": "form",
            "message": "Confirm release",
            "requestedSchema": {
                "type": "object",
                "required": ["confirm"],
                "properties": {
                    "confirm": {"type": "boolean", "title": "Confirm", "description": "Proceed with release?"},
                    "notes": {"type": "string", "title": "Release notes"}
                }
            }
        });
        let (protocol, request) =
            Interaction::parse("elicitation/create", &params, "e-2".into(), false).unwrap();
        assert_eq!(request.title, "Confirm release");
        assert_eq!(request.detail.as_deref(), Some("Confirm release"));
        let RequestBody::Questions { ref questions } = request.body else {
            panic!("expected questions");
        };
        let confirm = questions.iter().find(|q| q.id == "confirm").unwrap();
        assert!(confirm.required);
        assert_eq!(confirm.header.as_deref(), Some("Confirm"));
        assert_eq!(confirm.text, "Proceed with release?");
        let notes = questions.iter().find(|q| q.id == "notes").unwrap();
        assert!(!notes.required);
        assert_eq!(notes.header, None);
        assert_eq!(notes.text, "Release notes");

        let ok = protocol
            .reply(
                &request.body,
                &RequestResolution::Answered {
                    answers: BTreeMap::from([("confirm".into(), vec!["true".into()])]),
                },
            )
            .unwrap();
        assert_eq!(
            ok,
            json!({"action": "accept", "content": {"confirm": true}})
        );

        assert!(protocol
            .reply(
                &request.body,
                &RequestResolution::Answered {
                    answers: BTreeMap::from([("notes".into(), vec!["no confirm".into()])]),
                },
            )
            .is_err());
    }
}
