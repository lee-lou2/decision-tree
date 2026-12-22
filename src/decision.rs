use crate::models::{Answer, Judgment, Question};
use reqwest::{Client, header};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DecisionError {
    #[error("decision model transport failed")]
    Transport(#[from] reqwest::Error),
    #[error("decision model returned HTTP {0}")]
    Status(u16),
    #[error("decision model returned invalid response: {0}")]
    Invalid(String),
    #[error("decision API key is required")]
    Unconfigured,
}

/// Default System One decision endpoint (Liquid AI).
pub const DEFAULT_BASE_URL: &str = "https://api.liquid.ai/decisions";

/// Default decision model id.
pub const DEFAULT_MODEL: &str = "d1.3-ultra";

/// Calls one evaluator request makes: the first try and two retries.
const DECISION_ATTEMPTS: u32 = 3;

/// First wait between attempts; doubled each time.
const RETRY_BASE: Duration = Duration::from_millis(250);

/// Longest wait between attempts, whatever the server asks for: the caller is
/// a person or an agent waiting on one search.
const RETRY_MAX: Duration = Duration::from_secs(5);

/// A status worth another attempt: the request itself was fine. Everything
/// else (400, 401, 402, 403, 404, 413, 422) would fail the same way again.
fn retryable(status: u16) -> bool {
    status == 408 || status == 429 || (500..=599).contains(&status)
}

/// How long to wait before attempt `attempt + 1`: what the server asked for
/// (`retry-after-ms`, or `retry-after` in seconds) when it said, else
/// exponential backoff. A quarter of the wait is randomised away so calls that
/// failed together do not come back together.
fn retry_wait(attempt: u32, headers: Option<&header::HeaderMap>) -> Duration {
    // A header is whatever the server sent: a date, a negative number, `inf`.
    // Only a finite number of seconds counts, and never more than the cap.
    let asked = |name: &str, per_second: f64| -> Option<Duration> {
        let value: f64 = headers?.get(name)?.to_str().ok()?.trim().parse().ok()?;
        value.is_finite().then(|| {
            Duration::from_secs_f64((value / per_second).clamp(0.0, RETRY_MAX.as_secs_f64()))
        })
    };
    let wait = asked("retry-after-ms", 1000.0)
        .or_else(|| asked("retry-after", 1.0))
        .unwrap_or(RETRY_BASE * 2u32.pow(attempt.min(8)))
        .min(RETRY_MAX);
    wait.mul_f64(1.0 - 0.25 * rand::random::<f64>())
}

/// Resolved decision-model connection: key/base/model come from DB settings,
/// falling back to [`DEFAULT_BASE_URL`] and [`DEFAULT_MODEL`].
#[derive(Clone, Debug, Default)]
pub struct DecisionConfig {
    pub key: Option<String>,
    pub base_url: String,
    pub model: String,
    /// The saved LLM settings, carried and not used: no call goes to an LLM.
    pub llm_base_url: String,
    pub llm_token: Option<String>,
    pub llm_model: String,
    pub llm_reasoning_effort: String,
}

impl DecisionConfig {
    /// Layer DB settings on top of defaults. The DB is the only source;
    /// env only seeds empty slots at boot (see `seed_settings_from_env`).
    pub fn with_db(&mut self, settings: &crate::models::AppSettings) {
        if !settings.decision_api_key.trim().is_empty() {
            self.key = Some(settings.decision_api_key.clone());
        }
        if !settings.decision_base_url.trim().is_empty() {
            self.base_url = settings
                .decision_base_url
                .trim()
                .trim_end_matches('/')
                .to_string();
        }
        if !settings.decision_model.trim().is_empty() {
            self.model = settings.decision_model.trim().to_string();
        }
        self.llm_base_url = settings
            .llm_base_url
            .trim()
            .trim_end_matches('/')
            .to_string();
        self.llm_token = Some(settings.llm_token.clone()).filter(|token| !token.trim().is_empty());
        self.llm_model = settings.llm_model.trim().to_string();
        self.llm_reasoning_effort = settings.llm_reasoning_effort.trim().to_ascii_lowercase();
    }

    pub fn normalized(&self) -> (Option<String>, String, String) {
        (
            self.key.clone().filter(|k| !k.trim().is_empty()),
            if self.base_url.trim().is_empty() {
                DEFAULT_BASE_URL.into()
            } else {
                self.base_url.trim().trim_end_matches('/').to_string()
            },
            if self.model.trim().is_empty() {
                DEFAULT_MODEL.into()
            } else {
                self.model.trim().to_string()
            },
        )
    }
}

#[derive(Clone)]
pub struct DecisionClient {
    client: Client,
    config: Arc<RwLock<DecisionConfig>>,
    /// Test-only preferred Choice ids. Empty in production. Compiled in for the
    /// `eval` example's mock router; never reachable over HTTP.
    script: Arc<Mutex<Vec<String>>>,
    /// Moves on every settings change or script, so cached results made under
    /// other settings are never served.
    generation: Arc<AtomicU64>,
}

impl DecisionClient {
    pub fn with_config(config: DecisionConfig) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("decision-tree/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            config: Arc::new(RwLock::new(config)),
            script: Arc::new(Mutex::new(Vec::new())),
            generation: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn script_choices(&self, ids: Vec<String>) {
        if let Ok(mut guard) = self.script.lock() {
            *guard = ids;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Changes whenever the settings (or a test script) change.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn choice_scripted(&self) -> bool {
        self.script
            .lock()
            .map(|guard| !guard.is_empty())
            .unwrap_or(false)
    }

    /// Hot-swap key/base/model after a settings change (no restart).
    pub fn reconfigure(&self, config: DecisionConfig) {
        if let Ok(mut guard) = self.config.write() {
            *guard = config;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn snapshot(&self) -> (Option<String>, String, String) {
        self.config.read().map(|c| c.normalized()).unwrap_or((
            None,
            DEFAULT_BASE_URL.into(),
            DEFAULT_MODEL.into(),
        ))
    }

    pub fn key_set(&self) -> bool {
        self.snapshot().0.is_some()
    }

    pub fn label(&self) -> &'static str {
        if self.key_set() {
            "decision"
        } else {
            "unconfigured"
        }
    }

    /// Probe `{base}/v1/models` then `{base}/models`, unless `base` already ends
    /// in `/v1` (then `{base}/models` only). Does not fall back to the decision key.
    /// Returns `(models, used_base)` on success.
    pub async fn list_models(
        &self,
        base_url: Option<&str>,
        token: Option<&str>,
    ) -> Result<(Vec<crate::models::ModelInfo>, String), DecisionError> {
        let base = base_url
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .ok_or_else(|| DecisionError::Invalid("LLM base URL is required".into()))?;
        let token = token
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| DecisionError::Invalid("LLM token is required".into()))?;
        let mut last_status = None;
        let mut body: Option<Value> = None;
        for url in model_list_urls(&base) {
            let response = self.client.get(&url).bearer_auth(&token).send().await?;
            let status = response.status();
            if status.is_success() {
                body = Some(response.json().await.map_err(|e| {
                    DecisionError::Invalid(format!("model list parse failed: {e}"))
                })?);
                break;
            }
            last_status = Some(status.as_u16());
            if status.as_u16() != 404 && status.as_u16() != 405 {
                return Err(DecisionError::Status(status.as_u16()));
            }
        }
        let body = body.ok_or(DecisionError::Status(last_status.unwrap_or(404)))?;
        Ok((parse_model_list(&body), base))
    }

    pub async fn evaluate(
        &self,
        state: Value,
        questions: BTreeMap<String, Question>,
    ) -> Result<Judgment, DecisionError> {
        let script = self
            .script
            .lock()
            .map(|ids| ids.clone())
            .unwrap_or_default();
        if !script.is_empty() {
            return scripted_call(&state, &questions, &script).await;
        }
        let (key, base_url, model) = self.snapshot();
        let Some(key) = key else {
            return Err(DecisionError::Unconfigured);
        };
        let body = json!({"state": state, "model": model, "questions": questions});
        let url = systemone_url(&base_url);
        let mut attempt = 0;
        loop {
            // One attempt: the request and its whole body.
            let outcome: Result<Judgment, (DecisionError, Option<Duration>)> = async {
                let response = self
                    .client
                    .post(&url)
                    .bearer_auth(&key)
                    .header(header::CONTENT_TYPE, "application/json")
                    .json(&body)
                    .send()
                    .await
                    .map_err(|error| {
                        (
                            DecisionError::Transport(error),
                            Some(retry_wait(attempt, None)),
                        )
                    })?;
                let status = response.status();
                if !status.is_success() {
                    let wait = retryable(status.as_u16())
                        .then(|| retry_wait(attempt, Some(response.headers())));
                    return Err((DecisionError::Status(status.as_u16()), wait));
                }
                // A body that breaks off is worth another attempt. A whole body
                // that does not read as a judgment is not: the same request
                // would get the same reply.
                let bytes = response.bytes().await.map_err(|error| {
                    (
                        DecisionError::Transport(error),
                        Some(retry_wait(attempt, None)),
                    )
                })?;
                serde_json::from_slice::<Judgment>(&bytes).map_err(|error| {
                    (
                        DecisionError::Invalid(format!("unreadable reply: {error}")),
                        None,
                    )
                })
            }
            .await;
            match outcome {
                Ok(result) => {
                    // A reply that does not answer what was asked is not worth
                    // asking again: the same request would get the same reply.
                    validate(&result, &questions)?;
                    return Ok(result);
                }
                Err((error, Some(wait))) if attempt + 1 < DECISION_ATTEMPTS => {
                    tracing::debug!(attempt, %error, "evaluator call failed; retrying");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                Err((error, _)) => return Err(error),
            }
        }
    }
}

fn systemone_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/systemone")
    } else {
        format!("{base}/v1/systemone")
    }
}

/// Most bytes of text one evaluator request may carry (HTTP 422 past it).
const REQUEST_LIMIT_BYTES: usize = 250_000;

/// One call to a scripted evaluator. `fail:name` fails every request that asks
/// question `name` and `hang:name` never answers it. A request the real
/// evaluator would refuse for its size is refused here too.
async fn scripted_call(
    state: &Value,
    questions: &BTreeMap<String, Question>,
    script: &[String],
) -> Result<Judgment, DecisionError> {
    let marked = |mark: &str| {
        script
            .iter()
            .filter_map(|entry| entry.strip_prefix(mark))
            .any(|name| questions.contains_key(name))
    };
    if marked("hang:") {
        std::future::pending::<()>().await;
    }
    if marked("fail:") {
        return Err(DecisionError::Status(502));
    }
    if json!([state, questions]).to_string().len() > REQUEST_LIMIT_BYTES {
        return Err(DecisionError::Status(422));
    }
    Ok(scripted(questions, script))
}

fn scripted(questions: &BTreeMap<String, Question>, preferred: &[String]) -> Judgment {
    let refuses = preferred
        .first()
        .is_some_and(|first| first.trim_start_matches('~').split('@').next() == Some("__none__"));
    // `question=value` answers one question by name, or a family of them (`ans`
    // for `ans_A`, `ans_B`, …): a probability, or the option to pick.
    let named = |id: &str| {
        preferred.iter().find_map(|entry| {
            let (name, value) = entry.split_once('=')?;
            let rest = id.strip_prefix(name)?;
            (rest.is_empty() || rest.starts_with('_')).then_some(value)
        })
    };
    let mut answers = BTreeMap::new();
    for (id, question) in questions {
        let value = named(id);
        let preferred = match value {
            Some(option) if question.kind == "choice" => &[option.to_string()][..],
            _ => preferred,
        };
        let answer = match question.kind.as_str() {
            "choice" => {
                let criteria = question
                    .criteria
                    .as_ref()
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                // The first scripted id on the menu is the pick. `id` picks at
                // 0.95, `~id` at 0.5 (an unsure pick) and `id@p` at `p`; later
                // `id@p` entries give other options their own probability, and
                // whatever is left is spread over the rest. That is how tests
                // reach the paths a doubtful route takes.
                let scripted: Vec<(String, f64, bool)> = preferred
                    .iter()
                    .filter_map(|entry| {
                        let (id, p, explicit) =
                            match (entry.strip_prefix('~'), entry.split_once('@')) {
                                (Some(id), _) => (id, 0.5, false),
                                (None, Some((id, p))) => (id, p.parse().ok()?, true),
                                (None, None) => (entry.as_str(), 0.95, false),
                            };
                        criteria
                            .contains_key(id)
                            .then(|| (id.to_string(), p, explicit))
                    })
                    .collect();
                // No scripted id on this menu: "nothing fits" when the menu
                // offers it, else the first option.
                let (choice, chosen) = scripted
                    .first()
                    .map(|(id, p, _)| (id.clone(), *p))
                    .or_else(|| {
                        criteria
                            .contains_key("__none__")
                            .then(|| ("__none__".to_string(), 0.95))
                    })
                    .or_else(|| criteria.keys().next().map(|id| (id.clone(), 0.95)))
                    .unwrap_or_default();
                let mut named = BTreeMap::from([(choice.clone(), chosen)]);
                for (id, p, explicit) in scripted.iter().skip(1) {
                    if *explicit {
                        named.entry(id.clone()).or_insert(*p);
                    }
                }
                let unnamed = criteria.len().saturating_sub(named.len());
                let rest = if unnamed > 0 {
                    (1.0 - named.values().sum::<f64>()).max(0.0) / unnamed as f64
                } else {
                    0.0
                };
                let probabilities: BTreeMap<String, f64> = criteria
                    .keys()
                    .map(|key| (key.clone(), named.get(key).copied().unwrap_or(rest)))
                    .collect();
                Answer::Choice {
                    choice,
                    probabilities,
                    confidence: 0.9,
                }
            }
            // A script that says "nothing fits" also says no item answers:
            // an oracle for an out-of-scope request has to hold all the way.
            "noul" => Answer::Noul {
                noul: value
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(if refuses { 0.1 } else { 0.9 }),
            },
            _ => Answer::Score {
                score: if refuses { 0.2 } else { 1.8 },
                confidence: 0.9,
            },
        };
        answers.insert(id.clone(), answer);
    }
    Judgment {
        answers,
        _model: "script".into(),
        usage: Default::default(),
    }
}

/// Candidate model-list URLs. A base that already ends with `/v1` is used as-is;
/// otherwise we try `{base}/v1/models` then `{base}/models` (OpenAI-compatible).
fn model_list_urls(base: &str) -> Vec<String> {
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1") {
        vec![format!("{base}/models")]
    } else {
        vec![format!("{base}/v1/models"), format!("{base}/models")]
    }
}

fn model_name(entry: &Value) -> Option<String> {
    entry
        .get("id")
        .or_else(|| entry.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_model_list(body: &Value) -> Vec<crate::models::ModelInfo> {
    let rows = body
        .get("data")
        .or_else(|| body.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for entry in rows {
        let Some(name) = model_name(&entry) else {
            continue;
        };
        if !seen.insert(name.clone()) {
            continue;
        }
        models.push(crate::models::ModelInfo {
            name,
            description: entry
                .get("description")
                .or_else(|| entry.get("owned_by"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            release_date: entry
                .get("release_date")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    entry.get("created").and_then(|v| match v {
                        Value::Number(n) => Some(n.to_string()),
                        Value::String(s) => Some(s.clone()),
                        _ => None,
                    })
                })
                .unwrap_or_default(),
        });
    }
    models
}

/// Characters of a node's description a menu shows.
pub const MENU_DESCRIPTION_CHARS: usize = 240;

fn validate(
    result: &Judgment,
    questions: &BTreeMap<String, Question>,
) -> Result<(), DecisionError> {
    for (id, question) in questions {
        let answer = result
            .answers
            .get(id)
            .ok_or_else(|| DecisionError::Invalid(format!("missing answer {id}")))?;
        match (question.kind.as_str(), answer) {
            (
                "choice",
                Answer::Choice {
                    choice,
                    probabilities,
                    ..
                },
            ) => {
                let criteria = question
                    .criteria
                    .as_ref()
                    .and_then(Value::as_object)
                    .ok_or_else(|| DecisionError::Invalid("choice criteria missing".into()))?;
                if !criteria.contains_key(choice)
                    || criteria.keys().any(|id| !probabilities.contains_key(id))
                    || probabilities
                        .values()
                        .any(|p| !p.is_finite() || !(0.0..=1.0).contains(p))
                {
                    return Err(DecisionError::Invalid(format!("invalid choice {id}")));
                }
            }
            ("noul", Answer::Noul { noul }) if noul.is_finite() && (0.0..=1.0).contains(noul) => (),
            ("score", Answer::Score { score, .. })
                if score.is_finite() && (0.0..=2.0).contains(score) => {}
            _ => {
                return Err(DecisionError::Invalid(format!(
                    "wrong answer type/range {id}"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// DB settings are the source of truth; a config built from env is overwritten by them.
    #[test]
    fn db_settings_override_the_config() {
        let mut config = DecisionConfig {
            key: Some("env-key".into()),
            base_url: DEFAULT_BASE_URL.into(),
            model: DEFAULT_MODEL.into(),
            ..DecisionConfig::default()
        };
        config.with_db(&crate::models::AppSettings {
            decision_api_key: "db-key".into(),
            decision_base_url: "https://decisions.example/custom/".into(),
            decision_model: "d1.2-ultra".into(),
            llm_base_url: "https://api.openai.com/v1".into(),
            llm_model: "gpt-4o-mini".into(),
            ..Default::default()
        });
        let (key, base, model) = config.normalized();
        assert_eq!(key.as_deref(), Some("db-key"));
        assert_eq!(base, "https://decisions.example/custom");
        assert_eq!(model, "d1.2-ultra");
        assert_eq!(config.llm_model, "gpt-4o-mini");
        assert_eq!(config.llm_base_url, "https://api.openai.com/v1");
        assert_eq!(config.llm_reasoning_effort, "");
    }

    #[test]
    fn default_config_targets_liquid_d1_3_ultra() {
        let config = DecisionConfig::default();
        let (key, base, model) = config.normalized();
        assert!(key.is_none());
        assert_eq!(base, "https://api.liquid.ai/decisions");
        assert_eq!(model, "d1.3-ultra");
        assert_eq!(
            systemone_url(&base),
            "https://api.liquid.ai/decisions/v1/systemone"
        );
        assert_eq!(
            systemone_url("https://api.liquid.ai/decisions/v1"),
            "https://api.liquid.ai/decisions/v1/systemone"
        );
    }

    #[test]
    fn a_retry_waits_what_the_server_asks_within_the_cap() {
        let with = |name: &'static str, value: &'static str| {
            let mut headers = header::HeaderMap::new();
            headers.insert(name, header::HeaderValue::from_static(value));
            headers
        };
        let wait = |headers: &header::HeaderMap| retry_wait(0, Some(headers));
        // Up to a quarter of the wait is randomised away.
        let asked = wait(&with("retry-after", "2"));
        assert!(asked <= Duration::from_secs(2) && asked >= Duration::from_millis(1500));
        let ms = wait(&with("retry-after-ms", "400"));
        assert!(ms <= Duration::from_millis(400) && ms >= Duration::from_millis(300));
        // Never longer than the cap, whatever is asked.
        assert!(wait(&with("retry-after", "3600")) <= RETRY_MAX);
        assert!(wait(&with("retry-after", "1e300")) <= RETRY_MAX);
        // A value that is not a finite number of seconds falls back to backoff
        // instead of panicking: a date, `inf`, `nan`, a negative.
        for odd in ["Wed, 21 Oct 2026 07:28:00 GMT", "inf", "nan", "-inf"] {
            assert!(wait(&with("retry-after", odd)) <= RETRY_BASE, "{odd}");
        }
        assert_eq!(wait(&with("retry-after", "-5")), Duration::ZERO);
        // Backoff doubles and stays under the cap however many attempts.
        assert!(retry_wait(1, None) <= RETRY_BASE * 2);
        assert!(retry_wait(30, None) <= RETRY_MAX);
        // What is worth another attempt.
        for status in [408, 429, 500, 502, 503, 504, 529] {
            assert!(retryable(status), "{status}");
        }
        for status in [400, 401, 402, 403, 404, 413, 422] {
            assert!(!retryable(status), "{status}");
        }
    }

    #[test]
    fn urls_for_openai_style_v1_base() {
        assert_eq!(
            model_list_urls("https://api.openai.com/v1"),
            vec!["https://api.openai.com/v1/models".to_string()]
        );
    }

    #[test]
    fn urls_for_bare_host_try_v1_then_root() {
        assert_eq!(
            model_list_urls("https://proxy.example"),
            vec![
                "https://proxy.example/v1/models".to_string(),
                "https://proxy.example/models".to_string(),
            ]
        );
    }

    #[test]
    fn parse_openai_data_id() {
        let models = parse_model_list(&json!({
            "object": "list",
            "data": [
                {"id": "gpt-4o-mini", "owned_by": "openai"},
                {"id": "gpt-4o", "owned_by": "openai"},
                {"id": "gpt-4o"}
            ]
        }));
        assert_eq!(
            models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            vec!["gpt-4o-mini", "gpt-4o"]
        );
        assert_eq!(models[0].description, "openai");
    }

    #[test]
    fn parse_systemone_models_name() {
        let models = parse_model_list(&json!({
            "models": [{"name": "d1.3-ultra", "description": "decision", "release_date": "2026-01-01"}]
        }));
        assert_eq!(models[0].name, "d1.3-ultra");
        assert_eq!(models[0].description, "decision");
        assert_eq!(models[0].release_date, "2026-01-01");
    }

    #[test]
    fn parse_empty_or_unknown_shape_is_empty() {
        assert!(parse_model_list(&json!({"object": "list"})).is_empty());
        assert!(parse_model_list(&json!([])).is_empty());
    }
}
