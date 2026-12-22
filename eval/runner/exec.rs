//! Runs golden cases in-process through `decision_tree::engine::execute`, the same code
//! path `POST /api/run` uses (request validation and the run deadline included).
//! Every search shares one database; every ingest scenario gets a fresh copy.

use crate::data::{Case, Kb, Resolved, Variant};
use crate::score::{self, Score};
use decision_tree::AppState;
use decision_tree::decision::{DecisionClient, DecisionConfig};
use decision_tree::models::RunRequest;
use decision_tree::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Router {
    Decision,
    DecisionLlm,
}

impl Router {
    pub fn name(self) -> &'static str {
        match self {
            Router::Decision => "decision",
            Router::DecisionLlm => "decision_llm",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mock {
    Off,
    /// Scripted evaluator that walks straight to the labelled node. Tests the harness.
    Oracle,
    /// Scripted evaluator that always says "nothing fits".
    Abstain,
}

impl Mock {
    pub fn name(self) -> &'static str {
        match self {
            Mock::Off => "off",
            Mock::Oracle => "oracle",
            Mock::Abstain => "abstain",
        }
    }
}

/// A provider's public endpoint as it is, any other address as `custom`.
fn recorded_base(url: &str) -> &str {
    let host = url.split("://").last().unwrap_or(url);
    let host = host.split(['/', ':']).next().unwrap_or(host);
    match host {
        "" | "api.liquid.ai" | "api.typesafe.ai" | "api.openai.com" => url,
        _ => "custom",
    }
}

/// The command line for the run record, with absolute paths cut to their last part.
pub fn recorded_command(args: impl Iterator<Item = String>) -> String {
    args.map(|arg| {
        let (key, value) = match arg.split_once('=') {
            Some((key, value)) if key.starts_with("--") => (format!("{key}="), value),
            _ => (String::new(), arg.as_str()),
        };
        let path = Path::new(value);
        match path.file_name() {
            Some(name) if path.is_absolute() => format!("{key}{}", name.to_string_lossy()),
            _ => format!("{key}{value}"),
        }
    })
    .collect::<Vec<_>>()
    .join(" ")
}

/// Model credentials. Never written to results.
#[derive(Clone, Default)]
pub struct Credentials {
    pub decision_key: String,
    pub decision_base: String,
    pub decision_model: String,
    pub llm_base: String,
    pub llm_token: String,
    pub llm_model: String,
    /// The saved thinking level.
    pub llm_effort: String,
    pub source: String,
}

fn env_first(names: &[&str]) -> String {
    names
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

impl Credentials {
    pub fn from_env() -> Credentials {
        Credentials {
            decision_key: env_first(&[
                "DECISION_EVAL_API_KEY",
                "DECISION_TREE_INIT_API_KEY",
                "LIQUID_API_KEY",
            ]),
            decision_base: env_first(&["DECISION_EVAL_BASE_URL", "DECISION_TREE_INIT_BASE_URL"]),
            decision_model: env_first(&["DECISION_EVAL_MODEL", "DECISION_TREE_INIT_MODEL"]),
            llm_base: env_first(&[
                "DECISION_EVAL_LLM_BASE_URL",
                "DECISION_TREE_INIT_LLM_BASE_URL",
            ])
            .trim_end_matches('/')
            .to_string(),
            llm_token: env_first(&["DECISION_EVAL_LLM_TOKEN", "DECISION_TREE_INIT_LLM_TOKEN"]),
            llm_model: env_first(&["DECISION_EVAL_LLM_MODEL", "DECISION_TREE_INIT_LLM_MODEL"]),
            llm_effort: env_first(&[
                "DECISION_EVAL_LLM_EFFORT",
                "DECISION_TREE_INIT_LLM_REASONING_EFFORT",
            ])
            .to_ascii_lowercase(),
            source: "env".into(),
        }
    }

    /// Read the decision key and LLM settings a local server saved through the UI.
    /// Opens the database read-only and needs the `.decision-tree.key`/`.decision-tree.salt`
    /// files beside it (or `DECISION_TREE_SECRET_KEY*`). Call before any thread starts:
    /// decryption reads `DECISION_TREE_DB`.
    pub fn from_db(path: &Path) -> Result<Credentials, String> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let has_material = std::env::var("DECISION_TREE_SECRET_KEY_FILE").is_ok()
            || std::env::var("DECISION_TREE_SECRET_KEY").is_ok()
            || dir.join(".decision-tree.key").exists();
        if !path.exists() || !has_material || !dir.join(".decision-tree.salt").exists() {
            return Err(format!(
                "{}: database or its .decision-tree.key/.decision-tree.salt not found",
                path.display()
            ));
        }
        let connection = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        let get = |key: &str| -> String {
            connection
                .query_row("SELECT value FROM app_settings WHERE key=?", [key], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap_or_default()
        };
        // SAFETY: called from `main` before the runtime and any other thread start.
        unsafe {
            std::env::set_var("DECISION_TREE_DB", path);
        }
        let secret = |key: &str| -> Result<String, String> {
            let raw = get(key);
            if raw.is_empty() {
                Ok(String::new())
            } else {
                decision_tree::secret::decrypt(&raw).map_err(|e| format!("{key}: {e}"))
            }
        };
        let mut creds = Credentials::from_env();
        let decision_key = secret("decision.api_key")?;
        if !decision_key.is_empty() {
            creds.decision_key = decision_key;
        }
        let decision_base = get("decision.base_url");
        if !decision_base.trim().is_empty() {
            creds.decision_base = decision_base.trim().trim_end_matches('/').to_string();
        }
        let decision_model = get("decision.model");
        if !decision_model.trim().is_empty() {
            creds.decision_model = decision_model.trim().to_string();
        }
        let base = get("llm.base_url");
        let token = secret("llm.token")?;
        let model = get("llm.model");
        if !base.is_empty() && !token.is_empty() && !model.is_empty() {
            creds.llm_base = base.trim_end_matches('/').to_string();
            creds.llm_token = token;
            creds.llm_model = model;
            creds.llm_effort = get("llm.reasoning_effort").trim().to_ascii_lowercase();
        }
        creds.source = "db".into();
        Ok(creds)
    }

    pub fn llm_ready(&self) -> bool {
        !self.llm_base.is_empty() && !self.llm_token.is_empty() && !self.llm_model.is_empty()
    }

    pub fn decision_config(&self, router: Router) -> DecisionConfig {
        let llm = router == Router::DecisionLlm;
        DecisionConfig {
            key: Some(self.decision_key.clone()).filter(|key| !key.is_empty()),
            base_url: self.decision_base.clone(),
            model: self.decision_model.clone(),
            llm_base_url: if llm {
                self.llm_base.clone()
            } else {
                String::new()
            },
            llm_token: if llm {
                Some(self.llm_token.clone()).filter(|token| !token.is_empty())
            } else {
                None
            },
            llm_model: if llm {
                self.llm_model.clone()
            } else {
                String::new()
            },
            llm_reasoning_effort: if llm {
                self.llm_effort.clone()
            } else {
                String::new()
            },
        }
    }

    /// Model names for the run record, which is committed: no secrets, no private address.
    pub fn describe(&self, router: Router) -> Value {
        let (_, base, model) = self.decision_config(router).normalized();
        json!({
            "decision_model": model,
            "decision_base_url": recorded_base(&base),
            "llm_model": if router == Router::DecisionLlm { Some(self.llm_model.clone()) } else { None },
            "llm_reasoning_effort": if router == Router::DecisionLlm { Some(self.llm_effort.clone()) } else { None },
            "llm_base_url": if router == Router::DecisionLlm { Some(recorded_base(&self.llm_base)) } else { None },
            "credentials": self.source,
        })
    }
}

pub struct Settings {
    pub router: Router,
    pub mock: Mock,
    pub creds: Credentials,
    pub concurrency: usize,
    pub timeout: Duration,
    pub beam_width: Option<usize>,
    pub limit: Option<usize>,
    pub verify_draft_search: bool,
    pub repeat: usize,
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ranked {
    pub id: String,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub score: f64,
    pub relevance: f64,
    pub directness: f64,
    pub role: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchOut {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    pub leaf: Option<String>,
    pub path: Vec<String>,
    pub router: String,
    pub abstained: bool,
    pub items: Vec<Ranked>,
    pub trace_score: Option<f64>,
    /// Decision-model routing rounds (one evaluator call each).
    pub beam_rounds: usize,
    /// LLM routing calls.
    pub llm_calls: usize,
    /// Active items ranked in the landed subtree.
    pub pool: Option<usize>,
    pub ms: u64,
    pub route_ms: Option<u64>,
    /// Evaluator calls and billed input tokens, from the run's `usage` events.
    #[serde(default)]
    pub cost: Cost,
    /// What each routing step saw: its name, its pick and its best candidates
    /// with their probabilities. Lets a threshold be re-read from a recorded run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Value>,
}

/// What one run paid, read off its `usage` events. Zero on records made before
/// the engine reported usage.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Cost {
    pub decision_calls: usize,
    pub decision_in: u64,
    pub llm_calls: usize,
    pub llm_in: u64,
    pub llm_out: u64,
}

impl Cost {
    pub fn add(self, other: Cost) -> Cost {
        Cost {
            decision_calls: self.decision_calls + other.decision_calls,
            decision_in: self.decision_in + other.decision_in,
            llm_calls: self.llm_calls + other.llm_calls,
            llm_in: self.llm_in + other.llm_in,
            llm_out: self.llm_out + other.llm_out,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    pub category: Option<String>,
    pub path: Vec<String>,
    pub router: String,
    pub item_id: Option<String>,
    pub version: i64,
    pub published_id: Option<String>,
    pub updated: bool,
    pub duplicate_ids: Vec<String>,
    pub beam_rounds: usize,
    pub llm_calls: usize,
    pub ms: u64,
    #[serde(default)]
    pub cost: Cost,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestOut {
    pub draft: IngestStep,
    pub rows_before: i64,
    pub rows_after_draft: i64,
    pub draft_status: Option<String>,
    pub draft_active: Option<bool>,
    pub draft_search_leak: Option<bool>,
    pub publish: Option<IngestStep>,
    pub probe: Option<SearchOut>,
    pub ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContractOut {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    pub ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub case_id: String,
    pub kind: String,
    pub router: String,
    pub variant: String,
    pub repeat: usize,
    pub facets: BTreeMap<String, String>,
    pub text: String,
    pub expected: Resolved,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<SearchOut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingest: Option<IngestOut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<ContractOut>,
    pub score: Score,
}

pub fn facets(kb: &Kb, case: &Case, resolved: &Resolved) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let expect = match case.kind.as_str() {
        "contract" => "error",
        "ingest" if resolved.node.is_none() => "reject",
        "ingest" => "file",
        _ => match &resolved.node {
            None => "oos",
            Some(_) if resolved.dropped => "dropped",
            Some(id) if kb.manifest.empty_leaves.contains(id) => "empty_leaf",
            Some(_) if !resolved.answerable => "no_answer",
            Some(_) if resolved.level == "internal" => "internal",
            Some(_) => "leaf",
        },
    };
    map.insert("expect".into(), expect.into());
    map.insert("domain".into(), resolved.domain.clone());
    map.insert("turns".into(), case.turns().into());
    map.insert("entry".into(), case.entry().into());
    map.insert("level".into(), resolved.level.clone());
    map.insert(
        "depth".into(),
        if resolved.depth == 0 {
            "-".into()
        } else {
            format!("d{}", resolved.depth)
        },
    );
    map.insert(
        "pool".into(),
        crate::data::pool_bucket(resolved.pool).to_string(),
    );
    map.insert("split".into(), case.split());
    let tag = |value: &Option<String>| value.clone().unwrap_or_else(|| "-".into());
    map.insert("style".into(), tag(&case.tags.style));
    map.insert("ctx".into(), tag(&case.tags.ctx));
    map.insert("diff".into(), tag(&case.tags.diff));
    map
}

// ---------------------------------------------------------------------------
// Engine calls
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Events {
    beam_rounds: usize,
    llm_calls: usize,
    pool: Option<usize>,
    /// When the last answered step of the route came in.
    routed: Option<Instant>,
    cost: Cost,
}

async fn collect(mut rx: mpsc::Receiver<Value>) -> Events {
    let mut events = Events::default();
    while let Some(value) = rx.recv().await {
        match value["type"].as_str() {
            Some("descent_step") if value["status"] == "asking" => {
                // Beam rounds carry a run id; LLM routing notes do not.
                if value.get("run_id").is_some() {
                    events.beam_rounds += 1;
                } else {
                    events.llm_calls += 1;
                }
            }
            Some("retrieval_completed") => {
                events.pool = value["count"].as_u64().map(|n| n as usize);
            }
            Some("descent_step") => events.routed = Some(Instant::now()),
            Some("usage") => {
                let tokens = |key: &str| value[key].as_u64().unwrap_or(0);
                if value["source"] == "llm" {
                    events.cost.llm_calls += value["calls"].as_u64().unwrap_or(1) as usize;
                    events.cost.llm_in += tokens("input_tokens");
                    events.cost.llm_out += tokens("output_tokens");
                } else {
                    events.cost.decision_calls += 1;
                    events.cost.decision_in += tokens("input_tokens");
                }
            }
            _ => {}
        }
    }
    events
}

fn failure(error: &decision_tree::error::Error) -> Failure {
    Failure {
        code: error.code().into(),
        message: format!("{} ({error})", error.public_message()),
    }
}

/// One `execute` call with the HTTP layer's validation and deadline.
async fn call(
    state: &AppState,
    request: RunRequest,
    timeout: Duration,
) -> (Result<Value, Failure>, Events, u64, Option<u64>) {
    let started = Instant::now();
    if let Err(message) = request.validate() {
        let events = Events::default();
        return (
            Err(Failure {
                code: "invalid_request".into(),
                message,
            }),
            events,
            0,
            None,
        );
    }
    let (tx, rx) = mpsc::channel(4096);
    let collector = tokio::spawn(collect(rx));
    let outcome = tokio::time::timeout(
        timeout,
        decision_tree::engine::execute(state.clone(), request, Some(tx)),
    )
    .await;
    let events = collector.await.unwrap_or_default();
    let ms = started.elapsed().as_millis() as u64;
    let route_ms = events
        .routed
        .map(|done| done.duration_since(started).as_millis() as u64);
    let result = match outcome {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(failure(&error)),
        Err(_) => Err(Failure {
            code: "timeout".into(),
            message: format!("run passed {}s", timeout.as_secs()),
        }),
    };
    (result, events, ms, route_ms)
}

fn path_ids(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// One trace step, cut down to what a later analysis reads.
fn step_summary(step: &Value) -> Value {
    let mut candidates: Vec<(Value, f64)> = step["candidates"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| Some((row["id"].clone(), row["probability"].as_f64()?)))
                .collect()
        })
        .unwrap_or_default();
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
    let none = candidates
        .iter()
        .find(|(id, _)| id.is_null())
        .map(|(_, probability)| *probability);
    candidates.truncate(8);
    json!({
        "name": step["node_name"],
        "choice": step["choice_id"],
        "top": candidates,
        "none": none,
    })
}

async fn search(
    state: &AppState,
    variant: &Variant,
    request: RunRequest,
    timeout: Duration,
) -> SearchOut {
    let (result, events, ms, route_ms) = call(state, request, timeout).await;
    let mut out = SearchOut {
        beam_rounds: events.beam_rounds,
        llm_calls: events.llm_calls,
        pool: events.pool,
        ms,
        route_ms,
        cost: events.cost,
        ..Default::default()
    };
    match result {
        Err(error) => out.error = Some(error),
        Ok(value) => {
            out.leaf = value["leaf_id"].as_str().map(str::to_string);
            out.path = path_ids(&value["path"]);
            out.router = value["trace"]["router"].as_str().unwrap_or("").to_string();
            out.abstained = value["abstained"].as_bool().unwrap_or(false);
            out.trace_score = value["trace"]["score"].as_f64();
            out.steps = value["trace"]["steps"]
                .as_array()
                .map(|steps| steps.iter().map(step_summary).collect())
                .unwrap_or_default();
            out.items = value["items"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .map(|row| {
                            let id = row["item"]["id"].as_str().unwrap_or("").to_string();
                            Ranked {
                                key: variant.id_to_ref.get(&id).cloned(),
                                id,
                                score: row["score"].as_f64().unwrap_or(0.0),
                                relevance: row["relevance"].as_f64().unwrap_or(0.0),
                                directness: row["directness"].as_f64().unwrap_or(0.0),
                                role: row["role"].as_str().unwrap_or("").to_string(),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
    }
    out
}

async fn ingest_step(state: &AppState, request: RunRequest, timeout: Duration) -> IngestStep {
    let (result, events, ms, _) = call(state, request, timeout).await;
    let mut out = IngestStep {
        beam_rounds: events.beam_rounds,
        llm_calls: events.llm_calls,
        ms,
        cost: events.cost,
        ..Default::default()
    };
    match result {
        Err(error) => out.error = Some(error),
        Ok(value) => {
            out.category = value["category_id"].as_str().map(str::to_string);
            out.path = path_ids(&value["path"]);
            out.router = value["trace"]["router"].as_str().unwrap_or("").to_string();
            out.steps = value["trace"]["steps"]
                .as_array()
                .map(|steps| steps.iter().map(step_summary).collect())
                .unwrap_or_default();
            out.item_id = value["item_id"].as_str().map(str::to_string);
            out.version = value["version"].as_i64().unwrap_or(0);
            out.published_id = value["published_id"].as_str().map(str::to_string);
            out.updated = value["updated"].as_bool().unwrap_or(false);
            out.duplicate_ids = value["duplicate_ids"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Evaluator clients
// ---------------------------------------------------------------------------

fn oracle_script(variant: &Variant, node: Option<&str>) -> Vec<String> {
    match node {
        None => vec!["__none__".into()],
        Some(id) => {
            // Most specific first: the one-shot menu picks the first scripted id
            // it finds in the criteria, and that must be the expected node. The
            // stepped walk still works — each round takes the first id it sees.
            let mut script = variant.chain(id);
            script.reverse();
            if !variant.is_leaf(id) {
                script.push("__stop__".into());
            }
            script
        }
    }
}

struct Engine {
    store: Store,
    nodes: Arc<RwLock<Vec<decision_tree::models::Node>>>,
    shared: DecisionClient,
    recall: decision_tree::recall::Cache,
}

impl Engine {
    fn open(db: &Path, seed: &Path, settings: &Settings) -> Result<Engine, String> {
        let store = Store::open(&db.to_string_lossy(), &seed.to_string_lossy())
            .map_err(|e| format!("open {}: {e}", db.display()))?;
        let nodes = Arc::new(RwLock::new(
            store.load_taxonomy().map_err(|e| e.to_string())?,
        ));
        let shared = DecisionClient::with_config(settings.creds.decision_config(settings.router))
            .map_err(|e| e.to_string())?;
        Ok(Engine {
            store,
            nodes,
            shared,
            recall: decision_tree::recall::Cache::default(),
        })
    }

    /// Real runs share one client (connection pool). Mock runs script a fresh one.
    fn state(
        &self,
        settings: &Settings,
        variant: &Variant,
        node: Option<&str>,
        kind: &str,
    ) -> Result<AppState, String> {
        let decision = match settings.mock {
            Mock::Off => self.shared.clone(),
            mock => {
                let client = DecisionClient::with_config(DecisionConfig::default())
                    .map_err(|e| e.to_string())?;
                if kind == "contract" {
                    // Pass the key gate; contract errors happen before any evaluator call.
                    client.script_choices(vec!["__none__".into()]);
                } else if mock == Mock::Abstain {
                    client.script_choices(vec!["__none__".into(), "__stop__".into()]);
                } else {
                    client.script_choices(oracle_script(variant, node));
                }
                client
            }
        };
        Ok(AppState {
            store: self.store.clone(),
            nodes: self.nodes.clone(),
            decision,
            recall: self.recall.clone(),
            // Every case is measured, never served from an earlier one.
            results: decision_tree::cache::ResultCache::disabled(),
        })
    }
}

fn row_count(store: &Store) -> i64 {
    store
        .list_items(0, 1, None, None, false, "all")
        .map(|(_, total)| total)
        .unwrap_or(-1)
}

/// The seed loader numbers rows in file order; confirm before trusting ref -> id.
fn check_ids(store: &Store, variant: &Variant) -> Result<(), String> {
    let mut offset = 0;
    let mut seen = 0;
    loop {
        let (page, total) = store
            .list_items(offset, 100, None, None, false, "active")
            .map_err(|e| e.to_string())?;
        for item in &page {
            let expected = variant.id_to_ref.get(&item.id);
            let actual = variant
                .items
                .iter()
                .find(|candidate| candidate.question == item.question)
                .map(|candidate| &candidate.key);
            if expected.is_none() || expected != actual {
                return Err(format!(
                    "item id {} does not map to the expected ref; is the fixture seeded in order?",
                    item.id
                ));
            }
        }
        seen += page.len();
        offset += 100;
        if page.is_empty() || seen as i64 >= total {
            break;
        }
    }
    if seen != variant.items.len() {
        return Err(format!(
            "seeded {seen} items, variant has {}",
            variant.items.len()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Case runners
// ---------------------------------------------------------------------------

fn base_request(case: &Case, resolved: &Resolved, settings: &Settings) -> RunRequest {
    RunRequest {
        context: case.input.context.clone(),
        root: resolved.root_path.clone(),
        start_node: resolved.start_node.clone(),
        beam_width: settings.beam_width.or(case.input.beam_width).unwrap_or(3),
        limit: settings.limit.or(case.input.limit).unwrap_or(8),
        ..Default::default()
    }
}

async fn run_search(
    engine: &Engine,
    variant: &Variant,
    case: &Case,
    resolved: &Resolved,
    settings: &Settings,
) -> Result<SearchOut, String> {
    let state = engine.state(settings, variant, resolved.node.as_deref(), "search")?;
    let request = RunRequest {
        mode: "search".into(),
        query: case.input.query.clone(),
        ..base_request(case, resolved, settings)
    };
    Ok(search(&state, variant, request, settings.timeout).await)
}

async fn run_contract(
    engine: &Engine,
    variant: &Variant,
    case: &Case,
    resolved: &Resolved,
    settings: &Settings,
) -> Result<ContractOut, String> {
    let state = engine.state(settings, variant, None, "contract")?;
    let started = Instant::now();
    let mode = if case.input.question.is_empty() {
        "search"
    } else {
        "ingest"
    };
    let mut body = json!({
        "mode": mode,
        "query": case.input.query,
        "question": case.input.question,
        "answer": case.input.answer,
        "context": case.input.context,
        "root": resolved.root_path,
        "start_node": resolved.start_node,
    });
    if let (Some(Value::Object(raw)), Some(target)) = (&case.input.raw, body.as_object_mut()) {
        for (key, value) in raw {
            target.insert(key.clone(), value.clone());
        }
    }
    let error = match serde_json::from_value::<RunRequest>(body) {
        Err(error) => Some(Failure {
            code: "invalid_request".into(),
            message: error.to_string(),
        }),
        Ok(request) => call(&state, request, settings.timeout).await.0.err(),
    };
    Ok(ContractOut {
        error,
        ms: started.elapsed().as_millis() as u64,
    })
}

/// What every filing case starts from: the seed, a database already filled with
/// it, and that database's word index. Copying them is far cheaper than seeding
/// thousands of rows again.
struct Filled {
    seed: PathBuf,
    db: PathBuf,
    recall: decision_tree::recall::Cache,
}

async fn run_ingest(
    filled: &Filled,
    db: &Path,
    variant: &Variant,
    case: &Case,
    resolved: &Resolved,
    settings: &Settings,
) -> Result<IngestOut, String> {
    let started = Instant::now();
    std::fs::copy(&filled.db, db).map_err(|e| e.to_string())?;
    let mut engine = Engine::open(db, &filled.seed, settings)?;
    engine.recall = filled
        .recall
        .fork((engine.store.generation(), variant.nodes.len()));
    let state = engine.state(settings, variant, resolved.node.as_deref(), "ingest")?;
    let mut out = IngestOut {
        rows_before: row_count(&engine.store),
        ..Default::default()
    };
    let draft_request = RunRequest {
        mode: "ingest".into(),
        question: case.input.question.clone(),
        answer: case.input.answer.clone(),
        auto_publish: false,
        ..base_request(case, resolved, settings)
    };
    out.draft = ingest_step(&state, draft_request.clone(), settings.timeout).await;
    out.rows_after_draft = row_count(&engine.store);
    if let (Some(id), Some(category)) = (out.draft.item_id.clone(), out.draft.category.clone()) {
        let active = engine
            .store
            .active_in(std::slice::from_ref(&category))
            .map_err(|e| e.to_string())?;
        out.draft_active = Some(active.iter().any(|item| item.id == id));
        let (drafts, _) = engine
            .store
            .list_items(0, 100, None, Some(&category), false, "draft")
            .map_err(|e| e.to_string())?;
        out.draft_status = Some(if drafts.iter().any(|item| item.id == id) {
            "draft".into()
        } else if out.draft_active == Some(true) {
            "active".into()
        } else {
            "missing".into()
        });
        if settings.verify_draft_search
            && let Some(probe) = &case.probe
        {
            let request = RunRequest {
                mode: "search".into(),
                query: probe.query.clone(),
                context: probe.context.clone(),
                ..base_request(case, resolved, settings)
            };
            let before = search(&state, variant, request, settings.timeout).await;
            out.draft_search_leak = Some(before.items.iter().any(|item| item.id == id));
        }
        let publish_request = RunRequest {
            item_id: Some(id.clone()),
            expected_version: Some(out.draft.version),
            auto_publish: true,
            ..draft_request
        };
        out.publish = Some(ingest_step(&state, publish_request, settings.timeout).await);
        if let Some(probe) = &case.probe {
            let request = RunRequest {
                mode: "search".into(),
                query: probe.query.clone(),
                context: probe.context.clone(),
                ..base_request(case, resolved, settings)
            };
            out.probe = Some(search(&state, variant, request, settings.timeout).await);
        }
    }
    out.ms = started.elapsed().as_millis() as u64;
    Ok(out)
}

// ---------------------------------------------------------------------------
// One cell = one router x one variant
// ---------------------------------------------------------------------------

pub struct CellInput {
    pub kb: Arc<Kb>,
    pub variant: Arc<Variant>,
    pub settings: Arc<Settings>,
    pub cases: Vec<(Case, Resolved)>,
    pub label: String,
}

pub async fn run_cell(input: CellInput) -> Result<Vec<Record>, String> {
    let CellInput {
        kb,
        variant,
        settings,
        cases,
        label,
    } = input;
    let workdir = tempfile::Builder::new()
        .prefix("decision-eval-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let seed = workdir.path().join("seed.json");
    std::fs::write(
        &seed,
        serde_json::to_vec(&variant.seed_json()).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let engine = Arc::new(Engine::open(
        &workdir.path().join("search.db"),
        &seed,
        &settings,
    )?);
    check_ids(&engine.store, &variant)?;
    let template = workdir.path().join("template.db");
    rusqlite::Connection::open(workdir.path().join("search.db"))
        .and_then(|db| db.execute("VACUUM INTO ?1", [template.to_string_lossy().as_ref()]))
        .map_err(|e| format!("template: {e}"))?;
    let recall = decision_tree::recall::Cache::default();
    if cases.iter().any(|(case, _)| case.kind == "ingest") {
        let items = engine.store.active_items().map_err(|e| e.to_string())?;
        recall.get_or_build((0, variant.nodes.len()), || {
            Ok::<_, String>(decision_tree::recall::Index::build(&variant.nodes, &items))
        })?;
    }
    let filled = Arc::new(Filled {
        seed,
        db: template,
        recall,
    });
    let dir: Arc<PathBuf> = Arc::new(workdir.path().to_path_buf());
    let total = cases.len() * settings.repeat.max(1);
    let done = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Semaphore::new(settings.concurrency.max(1)));
    let mut tasks = tokio::task::JoinSet::new();
    for repeat in 0..settings.repeat.max(1) {
        for (case, resolved) in &cases {
            let (case, resolved) = (case.clone(), resolved.clone());
            let (kb, variant, settings, engine) = (
                kb.clone(),
                variant.clone(),
                settings.clone(),
                engine.clone(),
            );
            let (filled, dir, done, gate, label) = (
                filled.clone(),
                dir.clone(),
                done.clone(),
                gate.clone(),
                label.clone(),
            );
            tasks.spawn(async move {
                let _permit = gate.acquire_owned().await.map_err(|e| e.to_string())?;
                let mut record = Record {
                    case_id: case.id.clone(),
                    kind: case.kind.clone(),
                    router: settings.router.name().into(),
                    variant: variant.name.clone(),
                    repeat,
                    facets: facets(&kb, &case, &resolved),
                    text: if case.kind == "ingest" {
                        case.input.question.clone()
                    } else {
                        case.input.query.clone()
                    },
                    expected: resolved.clone(),
                    search: None,
                    ingest: None,
                    contract: None,
                    score: Score::default(),
                };
                match case.kind.as_str() {
                    "search" => {
                        record.search =
                            Some(run_search(&engine, &variant, &case, &resolved, &settings).await?)
                    }
                    "ingest" => {
                        let db = dir.join(format!("ingest-{}-{repeat}.db", case.id));
                        record.ingest = Some(
                            run_ingest(&filled, &db, &variant, &case, &resolved, &settings).await?,
                        );
                        for tail in ["", "-wal", "-shm"] {
                            let _ = std::fs::remove_file(format!("{}{tail}", db.display()));
                        }
                    }
                    _ => {
                        record.contract = Some(
                            run_contract(&engine, &variant, &case, &resolved, &settings).await?,
                        )
                    }
                }
                record.score = score::score(&kb, &variant, &case, &record);
                let finished = done.fetch_add(1, Ordering::SeqCst) + 1;
                eprintln!(
                    "[{label}] {finished}/{total} {} {}",
                    case.id,
                    score::one_line(&record)
                );
                Ok::<Record, String>(record)
            });
        }
    }
    let mut records = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(record)) => records.push(record),
            Ok(Err(error)) => return Err(error),
            Err(error) => return Err(format!("case task panicked: {error}")),
        }
    }
    records.sort_by(|a, b| a.case_id.cmp(&b.case_id).then(a.repeat.cmp(&b.repeat)));
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_record_names_no_private_address_or_path() {
        assert_eq!(
            recorded_base("https://api.openai.com/v1"),
            "https://api.openai.com/v1"
        );
        for private in [
            "https://llm.corp.example/v1",
            "http://127.0.0.1:9",
            "https://api.openai.com.corp.example/v1",
        ] {
            assert_eq!(recorded_base(private), "custom");
        }
        let args = ["run", "--settings-db", "/home/me/data/db.sqlite3"];
        let more = ["--out=/home/me/runs/x", "--variant", "deep,standard"];
        assert_eq!(
            recorded_command(args.iter().chain(&more).map(|s| s.to_string())),
            "run --settings-db db.sqlite3 --out=x --variant deep,standard"
        );
    }
}
