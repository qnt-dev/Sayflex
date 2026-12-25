//! What each service is asked, and how its answer is read.

use rust_app_core::rewrite_services::{ANTHROPIC, CUSTOM, GEMINI, OPENAI, model_of};
use rust_protocol::{RewriteProviderEntry, TranslationFailureKind as Kind};
use serde_json::{Value, json};

use crate::Failure;

const OPENAI_API: &str = "https://api.openai.com/v1";
const ANTHROPIC_API: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_VERSION: &str = "2026-10-21";
const GEMINI_API: &str = "https://generativelanguage.googleapis.com/v1beta";

/// One HTTPS request.
#[derive(Clone)]
pub struct Plan {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    /// `None` asks for a list.
    pub body: Option<Value>,
    /// The same request without the settings that some models do not know. It is
    /// sent when the service refuses the first one because of them.
    pub plain_body: Option<Value>,
}

/// Neither the key nor the text may reach a log.
impl std::fmt::Debug for Plan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Plan").finish_non_exhaustive()
    }
}

/// Room for the answer. Models that think before they answer count their
/// thoughts here as well.
fn answer_limit(messages: &[(&'static str, String)]) -> usize {
    let characters = messages.last().map_or(0, |(_, text)| text.chars().count());
    (8_000 + characters).min(32_000)
}

/// `messages` are `(role, content)`, the first one with the role `system`.
pub fn plan_rewrite(
    entry: &RewriteProviderEntry,
    secret: &str,
    messages: &[(&'static str, String)],
) -> Result<Plan, Failure> {
    let model = model_of(entry);
    if model.is_empty() {
        return Err(Failure::new(Kind::Misconfigured, "no model is chosen"));
    }
    let limit = answer_limit(messages);
    let instruction = messages
        .iter()
        .find(|(role, _)| *role == "system")
        .map_or("", |(_, text)| text);
    let turns = || messages.iter().filter(|(role, _)| *role != "system");
    let chat = || {
        turns()
            .map(|(role, text)| json!({ "role": role, "content": text }))
            .collect::<Vec<_>>()
    };
    let (url, body, thinking) = match entry.id.as_str() {
        OPENAI => (
            format!("{OPENAI_API}/responses"),
            json!({
                "model": model,
                "instructions": instruction,
                "input": chat(),
                "max_output_tokens": limit,
                // Otherwise the service keeps the text for thirty days.
                "store": false,
            }),
            Some(("reasoning", json!({ "effort": "low" }))),
        ),
        ANTHROPIC => (
            format!("{ANTHROPIC_API}/messages"),
            json!({
                "model": model,
                "max_tokens": limit,
                "system": instruction,
                "messages": chat(),
            }),
            Some(("output_config", json!({ "effort": "low" }))),
        ),
        GEMINI => {
            // The name becomes a part of the address.
            let model = model.strip_prefix("models/").unwrap_or(model);
            if !model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                return Err(Failure::new(Kind::Misconfigured, "not a model name"));
            }
            let contents = turns()
                .map(|(role, text)| {
                    let role = if *role == "assistant" { "model" } else { role };
                    json!({ "role": role, "parts": [{ "text": text }] })
                })
                .collect::<Vec<_>>();
            (
                format!("{GEMINI_API}/models/{model}:generateContent"),
                json!({
                    "systemInstruction": { "parts": [{ "text": instruction }] },
                    "contents": contents,
                    "generationConfig": { "maxOutputTokens": limit },
                }),
                Some((
                    "generationConfig",
                    json!({
                        "maxOutputTokens": limit,
                        "thinkingConfig": { "thinkingLevel": "LOW" },
                    }),
                )),
            )
        }
        CUSTOM => {
            let mut messages = vec![json!({ "role": "system", "content": instruction })];
            messages.extend(chat());
            (
                format!(
                    "{}/chat/completions",
                    own_address(entry.endpoint.as_deref())?
                ),
                json!({ "model": model, "messages": messages, "stream": false }),
                // Newer models of some servers know only the other name of it.
                Some(("max_tokens", json!(limit))),
            )
        }
        _ => return Err(unknown_service()),
    };
    let (body, plain_body) = match thinking {
        Some((name, value)) => {
            let mut full = body.clone();
            full[name] = value;
            (full, Some(body))
        }
        None => (body, None),
    };
    Ok(Plan {
        url,
        headers: headers(&entry.id, secret),
        body: Some(body),
        plain_body,
    })
}

/// Asks which models the key can use.
pub fn plan_models(id: &str, endpoint: Option<&str>, secret: &str) -> Result<Plan, Failure> {
    let url = match id {
        OPENAI => format!("{OPENAI_API}/models"),
        ANTHROPIC => format!("{ANTHROPIC_API}/models?limit=1000"),
        GEMINI => format!("{GEMINI_API}/models?pageSize=1000"),
        CUSTOM => format!("{}/models", own_address(endpoint)?),
        _ => return Err(unknown_service()),
    };
    Ok(Plan {
        url,
        headers: headers(id, secret),
        body: None,
        plain_body: None,
    })
}

fn unknown_service() -> Failure {
    Failure::new(
        Kind::Misconfigured,
        "this version does not know the service",
    )
}

/// Checked again here: a settings file can be edited by hand.
fn own_address(endpoint: Option<&str>) -> Result<String, Failure> {
    endpoint
        .and_then(rust_app_core::rewrite_services::service_address)
        .ok_or_else(|| Failure::new(Kind::Misconfigured, "the address cannot be used"))
}

fn headers(id: &str, secret: &str) -> Vec<(&'static str, String)> {
    match id {
        ANTHROPIC => vec![
            ("x-api-key", secret.to_owned()),
            ("anthropic-version", ANTHROPIC_VERSION.to_owned()),
        ],
        GEMINI => vec![("x-goog-api-key", secret.to_owned())],
        // A program on this computer may want no key.
        _ if secret.is_empty() => Vec::new(),
        _ => vec![("authorization", format!("Bearer {secret}"))],
    }
}

/// The text of a successful answer.
pub fn read_rewrite(id: &str, body: &str) -> Result<String, Failure> {
    let answer = parsed(body)?;
    let mut text = String::new();
    // Why the model stopped, in the words of the service.
    let stop = match id {
        OPENAI => {
            for part in items(&answer["output"])
                .filter(|item| item["type"] == "message")
                .flat_map(|item| items(&item["content"]))
            {
                match part["type"].as_str() {
                    Some("output_text") => text.push_str(string(&part["text"])),
                    Some("refusal") => return Err(declined("refusal")),
                    _ => {}
                }
            }
            match string(&answer["status"]) {
                "completed" => "",
                "incomplete" => string(&answer["incomplete_details"]["reason"]),
                _ => return Err(unreadable()),
            }
        }
        ANTHROPIC => {
            for block in items(&answer["content"]).filter(|block| block["type"] == "text") {
                text.push_str(string(&block["text"]));
            }
            string(&answer["stop_reason"])
        }
        GEMINI => {
            let blocked = string(&answer["promptFeedback"]["blockReason"]);
            if !blocked.is_empty() {
                return Err(declined(blocked));
            }
            let candidate = &answer["candidates"][0];
            for part in items(&candidate["content"]["parts"]) {
                if part["thought"] != true {
                    text.push_str(string(&part["text"]));
                }
            }
            string(&candidate["finishReason"])
        }
        _ => {
            let choice = &answer["choices"][0];
            if !string(&choice["message"]["refusal"]).is_empty() {
                return Err(declined("refusal"));
            }
            let content = string(&choice["message"]["content"]);
            // Some models print their thoughts before the answer.
            text = match content.trim_start().strip_prefix("<think>") {
                Some(thoughts) => thoughts
                    .split_once("</think>")
                    .map_or(String::new(), |(_, answer)| answer.to_owned()),
                None => content.to_owned(),
            };
            string(&choice["finish_reason"])
        }
    };
    match stop {
        "" | "end_turn" | "stop_sequence" | "stop" | "STOP" => {}
        "max_output_tokens"
        | "max_tokens"
        | "MAX_TOKENS"
        | "length"
        | "model_context_window_exceeded" => {
            return Err(Failure::new(
                Kind::UnsupportedRequest,
                "the answer was cut off",
            ));
        }
        reason => return Err(declined(reason)),
    }
    if text.trim().is_empty() {
        return Err(Failure::new(Kind::EmptyResponse, "no text in the answer"));
    }
    Ok(text)
}

/// The names of the models that can rewrite text. The order of a service that
/// sorts them by age stays.
pub fn read_models(id: &str, body: &str) -> Result<Vec<String>, Failure> {
    let answer = parsed(body)?;
    let list = if id == GEMINI { "models" } else { "data" };
    let Some(list) = answer[list].as_array() else {
        return Err(unreadable());
    };
    let mut models: Vec<String> = list
        .iter()
        .filter_map(|entry| {
            let name = match id {
                GEMINI => {
                    let answers = items(&entry["supportedGenerationMethods"])
                        .any(|method| method == "generateContent");
                    let name = string(&entry["name"]).trim_start_matches("models/");
                    (answers && name.starts_with("gemini-") && writes_text(name)).then_some(name)?
                }
                OPENAI => {
                    let name = string(&entry["id"]);
                    (is_openai_chat_model(name) && writes_text(name)).then_some(name)?
                }
                _ => string(&entry["id"]),
            };
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect();
    match id {
        GEMINI => models.sort_by(|a, b| b.cmp(a)),
        CUSTOM => models.sort(),
        _ => {}
    }
    Ok(models)
}

/// The list of OpenAI says nothing about what a model is for.
fn is_openai_chat_model(id: &str) -> bool {
    let reasoning = id
        .strip_prefix('o')
        .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_digit()));
    id.starts_with("gpt-") || id.starts_with("chatgpt-") || reasoning
}

fn writes_text(id: &str) -> bool {
    const OTHER_PURPOSES: [&str; 14] = [
        "audio",
        "banana",
        "codex",
        "computer",
        "embedding",
        "image",
        "instruct",
        "live",
        "realtime",
        "research",
        "robotics",
        "search",
        "transcribe",
        "tts",
    ];
    !id.split('-').any(|part| OTHER_PURPOSES.contains(&part))
}

fn parsed(body: &str) -> Result<Value, Failure> {
    serde_json::from_str(body).map_err(|_| unreadable())
}

/// A login page of a proxy, for example.
fn unreadable() -> Failure {
    Failure::new(Kind::Unavailable, "the answer could not be read")
}

fn declined(reason: &str) -> Failure {
    Failure::new(
        Kind::EmptyResponse,
        format!("declined: {}", code_only(reason)),
    )
}

/// A code of a service without anything that could be a part of the text.
fn code_only(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(48)
        .collect()
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Whether the service refused a setting that the plain request leaves out.
pub(crate) fn refuses_a_setting(status: u16, body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    matches!(status, 400 | 422)
        && ["reasoning", "effort", "thinking", "max_tokens"]
            .iter()
            .any(|setting| body.contains(setting))
}

/// What an HTTP error means for the user.
pub(crate) fn failure_of(status: u16, body: &str) -> Failure {
    let answer: Value = serde_json::from_str(body).unwrap_or_default();
    // Some services send a list with one error.
    let error = answer.get(0).unwrap_or(&answer);
    let error = error.get("error").unwrap_or(error);
    let code = ["code", "status", "type"]
        .iter()
        .map(|field| code_only(string(&error[*field])))
        .find(|code| !code.is_empty())
        .unwrap_or_default();
    let body = body.to_ascii_lowercase();
    let mentions = |words: &[&str]| words.iter().any(|word| body.contains(word));
    let no_money = mentions(&[
        "insufficient_quota",
        "credit balance",
        "credit_balance",
        "insufficient credit",
        "insufficient balance",
        "quota_exceeded",
        // Not the bare word: OpenAI also links to its billing page when only
        // this minute is full.
        "billing_error",
        "billing_hard_limit",
        "billing_not_active",
        "enable billing",
        "spending cap",
        "spending limit",
        "spend limit",
    ]);
    let wrong_country = mentions(&[
        "unsupported_country",
        "location is not supported",
        "region is not supported",
        "country, region",
    ]);
    let kind = match status {
        401 => Kind::Credential,
        400 | 403 if mentions(&["api key not valid", "api_key_invalid", "reported as leaked"]) => {
            Kind::Credential
        }
        400 | 403 if wrong_country => Kind::Unavailable,
        402 => Kind::QuotaExhausted,
        // Google says "quota" also when only this minute is full, and then
        // tells how long to wait.
        429 if mentions(&["retrydelay"]) => Kind::RateLimited,
        400 | 403 | 429 if no_money => Kind::QuotaExhausted,
        429 => Kind::RateLimited,
        413 => Kind::UnsupportedRequest,
        400 if mentions(&[
            "context_length",
            "context length",
            "too long",
            "too many tokens",
        ]) =>
        {
            Kind::UnsupportedRequest
        }
        408 | 504 => Kind::Timeout,
        500..=599 => Kind::Unavailable,
        // An unknown model, a wrong address, a setting the model does not have.
        _ => Kind::Misconfigured,
    };
    Failure::new(kind, format!("HTTP {status} {code}").trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, model: Option<&str>) -> RewriteProviderEntry {
        RewriteProviderEntry {
            id: id.to_owned(),
            enabled: true,
            model: model.map(str::to_owned),
            endpoint: Some("https://openrouter.ai/api/v1".to_owned()),
        }
    }

    fn plan(id: &str, model: Option<&str>) -> Plan {
        let messages = [
            ("system", "rules".to_owned()),
            ("user", "spoken".to_owned()),
            ("assistant", "written".to_owned()),
            ("user", "text".to_owned()),
        ];
        plan_rewrite(&entry(id, model), "the-key", &messages).unwrap()
    }

    #[test]
    fn openai_gets_the_text_without_storing_it() {
        let plan = plan(OPENAI, None);
        assert_eq!(plan.url, "https://api.openai.com/v1/responses");
        assert_eq!(
            plan.headers,
            [("authorization", "Bearer the-key".to_owned())]
        );
        assert_eq!(
            plan.body.unwrap(),
            json!({
                "model": "gpt-6.2-sol",
                "instructions": "rules",
                "input": [
                    { "role": "user", "content": "spoken" },
                    { "role": "assistant", "content": "written" },
                    { "role": "user", "content": "text" },
                ],
                "max_output_tokens": 8_004,
                "store": false,
                "reasoning": { "effort": "low" },
            })
        );
        assert_eq!(plan.plain_body.unwrap().get("reasoning"), None);
    }

    #[test]
    fn anthropic_gets_no_setting_that_its_version_refuses() {
        let plan = plan(ANTHROPIC, Some("claude-haiku-5-5"));
        assert_eq!(plan.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(
            plan.headers,
            [
                ("x-api-key", "the-key".to_owned()),
                ("anthropic-version", "2026-10-21".to_owned())
            ]
        );
        let body = plan.body.unwrap();
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["system"], "rules");
        assert_eq!(body["output_config"], json!({ "effort": "low" }));
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert!(body.get("temperature").is_none() && body.get("thinking").is_none());
        assert_eq!(plan.plain_body.unwrap().get("output_config"), None);
    }

    #[test]
    fn gemini_gets_the_key_in_a_header_and_never_in_the_address() {
        let plan = plan(GEMINI, Some("models/gemini-helium"));
        assert_eq!(
            plan.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-helium:generateContent"
        );
        assert_eq!(plan.headers, [("x-goog-api-key", "the-key".to_owned())]);
        let body = plan.body.unwrap();
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(body["contents"][2]["parts"][0]["text"], "text");
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "LOW"
        );
        assert_eq!(
            plan.plain_body.unwrap()["generationConfig"],
            json!({ "maxOutputTokens": 8_004 })
        );
        for name in ["../files", "a?key=b", "a/b", "a:b"] {
            assert!(plan_rewrite(&entry(GEMINI, Some(name)), "k", &[]).is_err());
        }
    }

    #[test]
    fn an_own_service_gets_the_common_chat_request() {
        let plan = plan(CUSTOM, Some("vendor/model"));
        assert_eq!(plan.url, "https://openrouter.ai/api/v1/chat/completions");
        let body = plan.body.unwrap();
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"].as_array().unwrap().len(), 4);
        assert!(plan_rewrite(&entry(CUSTOM, None), "k", &[]).is_err());
        let mut unprotected = entry(CUSTOM, Some("m"));
        unprotected.endpoint = Some("http://example.com/v1".to_owned());
        assert!(plan_rewrite(&unprotected, "k", &[]).is_err());
    }

    #[test]
    fn a_plan_does_not_show_the_key_or_the_text() {
        let shown = format!("{:?}", plan(OPENAI, None));
        assert!(!shown.contains("the-key") && !shown.contains("spoken"));
    }

    #[test]
    fn every_service_gives_its_text() {
        for (id, body) in [
            (
                OPENAI,
                json!({ "status": "completed", "output": [
                    { "type": "reasoning", "summary": [] },
                    { "type": "message", "content": [{ "type": "output_text", "text": "Done." }] },
                ]}),
            ),
            (
                ANTHROPIC,
                json!({ "stop_reason": "end_turn", "content": [
                    { "type": "thinking", "thinking": "hm" },
                    { "type": "text", "text": "Done." },
                ]}),
            ),
            (
                GEMINI,
                json!({ "candidates": [{ "finishReason": "STOP", "content": { "parts": [
                    { "text": "hm", "thought": true },
                    { "text": "Done." },
                ]}}]}),
            ),
            (
                CUSTOM,
                json!({ "choices": [{ "finish_reason": "stop", "message": {
                    "content": "<think>hm</think>Done.", "refusal": null,
                }}]}),
            ),
        ] {
            assert_eq!(
                read_rewrite(id, &body.to_string()).unwrap(),
                "Done.",
                "{id}"
            );
        }
    }

    #[test]
    fn a_refusal_a_cut_and_an_empty_answer_are_not_text() {
        let kind = |id: &str, body: Value| read_rewrite(id, &body.to_string()).unwrap_err().kind;
        let part = json!([{ "type": "text", "text": "Half" }]);
        assert_eq!(
            kind(
                ANTHROPIC,
                json!({ "stop_reason": "refusal", "content": part })
            ),
            Kind::EmptyResponse
        );
        assert_eq!(
            kind(
                ANTHROPIC,
                json!({ "stop_reason": "max_tokens", "content": part })
            ),
            Kind::UnsupportedRequest
        );
        assert_eq!(
            kind(
                ANTHROPIC,
                json!({ "stop_reason": "end_turn", "content": [] })
            ),
            Kind::EmptyResponse
        );
        assert_eq!(
            kind(
                GEMINI,
                json!({ "promptFeedback": { "blockReason": "SAFETY" } })
            ),
            Kind::EmptyResponse
        );
        assert_eq!(
            kind(
                OPENAI,
                json!({ "status": "incomplete", "output": [],
                "incomplete_details": { "reason": "max_output_tokens" } })
            ),
            Kind::UnsupportedRequest
        );
        assert_eq!(
            read_rewrite(OPENAI, "<html>Sign in</html>")
                .unwrap_err()
                .kind,
            Kind::Unavailable
        );
    }

    #[test]
    fn a_list_offers_only_models_that_write_text() {
        let ids = |id: &str, body: Value| read_models(id, &body.to_string()).unwrap();
        assert_eq!(
            ids(
                OPENAI,
                json!({ "data": [
                    { "id": "gpt-6.3-astra" }, { "id": "gpt-realtime-2" }, { "id": "o3" },
                    { "id": "omni-moderation-latest" }, { "id": "text-embedding-3-large" },
                    { "id": "gpt-4o-mini-tts" }, { "id": "gpt-image-2" }, { "id": "whisper-1" },
                ]})
            ),
            ["gpt-6.3-astra", "o3"]
        );
        let model = |name: &str, method: &str| {
            json!({ "name": format!("models/{name}"),
            "supportedGenerationMethods": [method] })
        };
        assert_eq!(
            ids(
                GEMINI,
                json!({ "models": [
                    model("gemini-3.8-flash", "generateContent"),
                    model("gemini-helium", "generateContent"),
                    model("gemini-embedding-001", "embedContent"),
                    model("gemini-nano-banana-3", "generateContent"),
                ]})
            ),
            ["gemini-helium", "gemini-3.8-flash"]
        );
        assert_eq!(
            ids(ANTHROPIC, json!({ "data": [{ "id": "claude-opus-5-6" }] })),
            ["claude-opus-5-6"]
        );
        assert!(read_models(CUSTOM, "{}").is_err());
    }

    #[test]
    fn an_error_says_what_the_user_can_do() {
        for (status, body, kind) in [
            (
                401,
                r#"{"error":{"code":"invalid_api_key"}}"#,
                Kind::Credential,
            ),
            (
                400,
                r#"{"error":{"status":"INVALID_ARGUMENT","message":"API key not valid."}}"#,
                Kind::Credential,
            ),
            (
                403,
                r#"{"error":{"code":"unsupported_country_region_territory"}}"#,
                Kind::Unavailable,
            ),
            (
                404,
                r#"{"error":{"code":"model_not_found"}}"#,
                Kind::Misconfigured,
            ),
            (402, "", Kind::QuotaExhausted),
            (
                400,
                r#"{"error":{"message":"Your credit balance is too low"}}"#,
                Kind::QuotaExhausted,
            ),
            (
                429,
                r#"{"error":{"type":"insufficient_quota"}}"#,
                Kind::QuotaExhausted,
            ),
            (
                429,
                r#"{"error":{"message":"check your plan and billing","details":[{"retryDelay":"37s"}]}}"#,
                Kind::RateLimited,
            ),
            (
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"Add a payment method at https://platform.openai.com/account/billing."}}"#,
                Kind::RateLimited,
            ),
            (
                400,
                r#"{"error":{"code":"billing_hard_limit_reached"}}"#,
                Kind::QuotaExhausted,
            ),
            (429, "", Kind::RateLimited),
            (
                400,
                r#"{"error":{"code":"context_length_exceeded"}}"#,
                Kind::UnsupportedRequest,
            ),
            (
                529,
                r#"{"error":{"type":"overloaded_error"}}"#,
                Kind::Unavailable,
            ),
            (302, "", Kind::Misconfigured),
        ] {
            assert_eq!(failure_of(status, body).kind, kind, "{status} {body}");
        }
        assert_eq!(
            failure_of(
                401,
                r#"{"error":{"type":"authentication_error","message":"key sk-abc text"}}"#
            )
            .detail,
            "HTTP 401 authentication_error"
        );
    }

    #[test]
    fn only_a_refused_setting_is_worth_a_second_request() {
        assert!(refuses_a_setting(
            400,
            "Unsupported parameter: 'reasoning.effort'"
        ));
        assert!(refuses_a_setting(
            400,
            "Thinking level is not supported for this model."
        ));
        assert!(!refuses_a_setting(400, "API key not valid"));
        assert!(!refuses_a_setting(500, "reasoning"));
    }
}
