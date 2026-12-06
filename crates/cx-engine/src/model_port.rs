use async_trait::async_trait;
use cx_core::config::{ModelBackend, ModelConfig};
use cx_core::types::DegradedReason;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Typed question for `cx` decision model (§4.1, §9.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    Noul {
        instructions: String,
    },
    Score {
        instructions: String,
        levels: Vec<String>,
    },
}

/// Model answer carrying per-option probabilities and confidence (§9.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    pub probabilities: HashMap<String, f32>,
    pub confidence: f32,
}

impl Answer {
    pub fn prob(&self, option: &str) -> f32 {
        self.probabilities.get(option).copied().unwrap_or(0.0)
    }
}

/// Capabilities reported by a decision model runtime (§9.3).
#[derive(Debug, Clone)]
pub struct ModelCapabilities {
    pub supports_score: bool,
    pub max_questions: usize,
    pub context_window: usize,
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("model runtime unreachable: {0}")]
    Unavailable(String),
    #[error("model is still loading: {0}")]
    Loading(String),
    #[error("model request timed out")]
    Timeout,
}

impl ModelError {
    pub fn to_degraded_reason(&self) -> DegradedReason {
        match self {
            ModelError::Unavailable(_) => DegradedReason::ModelUnavailable,
            ModelError::Loading(_) => DegradedReason::ModelLoading,
            ModelError::Timeout => DegradedReason::Deadline,
        }
    }
}

/// Backend-neutral port to the local decision model (§9.3).
#[async_trait]
pub trait DecisionModelPort: Send + Sync {
    fn capabilities(&self) -> ModelCapabilities;

    async fn score(
        &self,
        state: &str,
        questions: &BTreeMap<String, Question>,
        deadline: Instant,
    ) -> Result<HashMap<String, Answer>, ModelError>;

    /// Optional warm-up ping when a session connects (§8.5, §10).
    async fn warmup(&self) -> Result<(), ModelError> {
        Ok(())
    }
}

/// Build the configured decision model adapter (§9.3, §10).
pub fn build_model_adapter(cfg: &ModelConfig) -> Arc<dyn DecisionModelPort> {
    let api_key = cfg.resolve_api_key();
    match cfg.backend {
        ModelBackend::Ollama => Arc::new(OllamaAdapter::with_api_key(
            cfg.url.clone(),
            cfg.model.clone(),
            api_key,
        )),
        ModelBackend::Cloudflare => Arc::new(CloudflareWorkersAiAdapter::new(
            cfg.url.clone(),
            cfg.model.clone(),
            cfg.resolve_account_id(),
            api_key,
        )),
        ModelBackend::Remote => Arc::new(OpenAiCompatScoreAdapter::with_options(
            cfg.url.clone(),
            cfg.model.clone(),
            "/v1/systemone",
            true,
            api_key,
            true,
        )),
        ModelBackend::Sglang => Arc::new(OpenAiCompatScoreAdapter::with_options(
            cfg.url.clone(),
            cfg.model.clone(),
            "/v1/systemone",
            true,
            api_key,
            false,
        )),
        ModelBackend::Vllm => Arc::new(OpenAiCompatScoreAdapter::with_options(
            cfg.url.clone(),
            cfg.model.clone(),
            "/v1/systemone",
            true,
            api_key,
            false,
        )),
        ModelBackend::Mock => Arc::new(MockDecisionModel::default()),
    }
}

/// Ollama `/v1/systemone` adapter (§9.3).
pub struct OllamaAdapter {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: Option<String>,
}

impl OllamaAdapter {
    pub fn new(base_url: String, model: String) -> Self {
        Self::with_api_key(base_url, model, None)
    }

    pub fn with_api_key(base_url: String, model: String, api_key: Option<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            api_key,
        }
    }
}

#[async_trait]
impl DecisionModelPort for OllamaAdapter {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_score: true,
            max_questions: 64,
            context_window: 65_536,
        }
    }

    async fn score(
        &self,
        state: &str,
        questions: &BTreeMap<String, Question>,
        deadline: Instant,
    ) -> Result<HashMap<String, Answer>, ModelError> {
        let now = Instant::now();
        if deadline <= now {
            return Err(ModelError::Timeout);
        }
        let timeout = deadline.duration_since(now);
        let url = format!("{}/v1/systemone", self.base_url);

        let q_json: serde_json::Map<String, serde_json::Value> = questions
            .iter()
            .map(|(k, q)| (k.clone(), question_to_wire(q)))
            .collect();

        let body = json!({
            "model": self.model,
            "state": state,
            "questions": q_json,
        });

        let mut req = self.client.post(&url).timeout(timeout).json(&body);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    ModelError::Timeout
                } else {
                    ModelError::Unavailable(e.to_string())
                }
            })?;

        let status = resp.status();
        if status.as_u16() == 503 {
            return Err(ModelError::Loading("runtime returned 503".to_string()));
        }
        if !status.is_success() {
            return Err(ModelError::Unavailable(format!("HTTP {status}")));
        }

        let val: serde_json::Value = resp.json().await.map_err(|e| {
            if e.is_timeout() {
                ModelError::Timeout
            } else {
                ModelError::Unavailable(e.to_string())
            }
        })?;
        parse_answers(&val)
    }

    async fn warmup(&self) -> Result<(), ModelError> {
        let mut qs = BTreeMap::new();
        qs.insert(
            "w".to_string(),
            Question::Noul {
                instructions: "Is this a warmup check?".to_string(),
            },
        );
        let _ = self
            .score("warmup", &qs, Instant::now() + Duration::from_secs(5))
            .await?;
        Ok(())
    }
}

/// Adapter for remote `/v1/systemone` gateways, SGLang, or vLLM endpoints (§9.3).
pub struct OpenAiCompatScoreAdapter {
    client: reqwest::Client,
    base_url: String,
    model: String,
    endpoint: &'static str,
    supports_score: bool,
    api_key: Option<String>,
    is_remote: bool,
}

impl OpenAiCompatScoreAdapter {
    pub fn new(
        base_url: String,
        model: String,
        endpoint: &'static str,
        supports_score: bool,
    ) -> Self {
        Self::with_options(base_url, model, endpoint, supports_score, None, false)
    }

    pub fn with_options(
        base_url: String,
        model: String,
        endpoint: &'static str,
        supports_score: bool,
        api_key: Option<String>,
        is_remote: bool,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            endpoint,
            supports_score,
            api_key,
            is_remote,
        }
    }

    fn resolve_url(&self) -> String {
        if self.is_remote && self.base_url.ends_with(self.endpoint) {
            self.base_url.clone()
        } else {
            format!("{}{}", self.base_url, self.endpoint)
        }
    }
}

#[async_trait]
impl DecisionModelPort for OpenAiCompatScoreAdapter {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_score: self.supports_score,
            max_questions: 64,
            context_window: 65_536,
        }
    }

    async fn score(
        &self,
        state: &str,
        questions: &BTreeMap<String, Question>,
        deadline: Instant,
    ) -> Result<HashMap<String, Answer>, ModelError> {
        let now = Instant::now();
        if deadline <= now {
            return Err(ModelError::Timeout);
        }
        let timeout = deadline.duration_since(now);
        let url = self.resolve_url();

        let q_json: serde_json::Map<String, serde_json::Value> = questions
            .iter()
            .map(|(k, q)| (k.clone(), question_to_wire(q)))
            .collect();

        let body = json!({
            "model": self.model,
            "state": state,
            "questions": q_json,
        });

        let mut req = self.client.post(&url).timeout(timeout).json(&body);
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    ModelError::Timeout
                } else {
                    ModelError::Unavailable(e.to_string())
                }
            })?;

        let status = resp.status();
        if status.as_u16() == 503 {
            return Err(ModelError::Loading("runtime returned 503".to_string()));
        }
        if !status.is_success() {
            return Err(ModelError::Unavailable(format!("HTTP {status}")));
        }

        let val: serde_json::Value = resp.json().await.map_err(|e| {
            if e.is_timeout() {
                ModelError::Timeout
            } else {
                ModelError::Unavailable(e.to_string())
            }
        })?;
        parse_answers(&val)
    }

    async fn warmup(&self) -> Result<(), ModelError> {
        if self.is_remote {
            return Ok(());
        }
        let mut qs = BTreeMap::new();
        qs.insert(
            "w".to_string(),
            Question::Noul {
                instructions: "Is this a warmup check?".to_string(),
            },
        );
        let _ = self
            .score("warmup", &qs, Instant::now() + Duration::from_secs(5))
            .await?;
        Ok(())
    }
}

/// Cloudflare Workers AI adapter for `@cf/cloudflare/clef-flash` (§9.3).
pub struct CloudflareWorkersAiAdapter {
    client: reqwest::Client,
    url: String,
    model: String,
    account_id: Option<String>,
    api_key: Option<String>,
}

impl CloudflareWorkersAiAdapter {
    pub fn new(
        url: String,
        model: String,
        account_id: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        let resolved_model = if model == "clef-flash:latest" || model.trim().is_empty() {
            "@cf/cloudflare/clef-flash".to_string()
        } else {
            model
        };
        Self {
            client: reqwest::Client::new(),
            url: url.trim_end_matches('/').to_string(),
            model: resolved_model,
            account_id,
            api_key,
        }
    }

    fn endpoint_url(&self) -> Result<String, ModelError> {
        if self.url != "http://127.0.0.1:11434" && !self.url.is_empty() {
            if self.url.contains("/ai/run/") {
                return Ok(self.url.clone());
            }
            if let Some(acct) = &self.account_id {
                return Ok(format!(
                    "{}/client/v4/accounts/{}/ai/run/{}",
                    self.url, acct, self.model
                ));
            }
            return Ok(self.url.clone());
        }
        let acct = self.account_id.as_deref().ok_or_else(|| {
            ModelError::Unavailable(
                "missing Cloudflare account_id (set CLOUDFLARE_ACCOUNT_ID or model.account_id)"
                    .to_string(),
            )
        })?;
        Ok(format!(
            "https://api.cloudflare.com/client/v4/accounts/{}/ai/run/{}",
            acct, self.model
        ))
    }
}

#[async_trait]
impl DecisionModelPort for CloudflareWorkersAiAdapter {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_score: true,
            max_questions: 64,
            context_window: 65_536,
        }
    }

    async fn score(
        &self,
        state: &str,
        questions: &BTreeMap<String, Question>,
        deadline: Instant,
    ) -> Result<HashMap<String, Answer>, ModelError> {
        let now = Instant::now();
        if deadline <= now {
            return Err(ModelError::Timeout);
        }
        let api_key = self.api_key.as_deref().ok_or_else(|| {
            ModelError::Unavailable(
                "missing API key (set CLOUDFLARE_API_TOKEN, CX_API_KEY, or model.api_key)"
                    .to_string(),
            )
        })?;
        let url = self.endpoint_url()?;
        let timeout = deadline.duration_since(now);

        let q_json: serde_json::Map<String, serde_json::Value> = questions
            .iter()
            .map(|(k, q)| (k.clone(), question_to_wire(q)))
            .collect();

        let body = json!({
            "state": state,
            "questions": q_json,
        });

        let resp = self
            .client
            .post(&url)
            .bearer_auth(api_key)
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    ModelError::Timeout
                } else {
                    ModelError::Unavailable(e.to_string())
                }
            })?;

        let status = resp.status();
        if status.as_u16() == 503 {
            return Err(ModelError::Loading("runtime returned 503".to_string()));
        }
        if !status.is_success() {
            return Err(ModelError::Unavailable(format!("HTTP {status}")));
        }

        let val: serde_json::Value = resp.json().await.map_err(|e| {
            if e.is_timeout() {
                ModelError::Timeout
            } else {
                ModelError::Unavailable(e.to_string())
            }
        })?;
        parse_answers(&val)
    }
}

fn question_to_wire(q: &Question) -> serde_json::Value {
    match q {
        Question::Noul { instructions } => json!({
            "type": "noul",
            "instructions": instructions,
        }),
        Question::Score {
            instructions,
            levels,
        } => json!({
            "type": "score",
            "instructions": instructions,
            "criteria": levels,
        }),
    }
}

fn parse_answers(val: &serde_json::Value) -> Result<HashMap<String, Answer>, ModelError> {
    let root = val
        .get("answers")
        .or_else(|| val.get("results"))
        .or_else(|| {
            val.get("result")
                .and_then(|r| r.get("answers").or_else(|| r.get("results")))
        })
        .ok_or_else(|| {
            ModelError::Unavailable(
                "missing 'answers' or 'results' field in model response".to_string(),
            )
        })?;
    let obj = root
        .as_object()
        .ok_or_else(|| ModelError::Unavailable("invalid model response shape".to_string()))?;

    let mut out = HashMap::new();
    for (qid, entry) in obj {
        let mut probs = HashMap::new();
        if let Some(p_obj) = entry.get("probabilities").and_then(|v| v.as_object()) {
            let legend = entry.get("legend").and_then(|v| v.as_object());
            for (opt, pv) in p_obj {
                if let Some(f) = pv.as_f64() {
                    let val = f as f32;
                    if let Some(label) = legend
                        .and_then(|lg| lg.get(opt))
                        .and_then(|v| v.as_str())
                    {
                        probs.insert(label.to_string(), val);
                    }
                    probs.entry(opt.clone()).or_insert(val);
                }
            }
        } else if let Some(noul_p) = entry.get("noul").and_then(|v| v.as_f64()) {
            let y = (noul_p as f32).clamp(0.0, 1.0);
            probs.insert("yes".to_string(), y);
            probs.insert("no".to_string(), (1.0 - y).clamp(0.0, 1.0));
        } else if let Some(yes_p) = entry.get("probability").and_then(|v| v.as_f64()) {
            let y = (yes_p as f32).clamp(0.0, 1.0);
            probs.insert("yes".to_string(), y);
            probs.insert("no".to_string(), (1.0 - y).clamp(0.0, 1.0));
        }
        if probs.is_empty() {
            return Err(ModelError::Unavailable(format!(
                "missing probabilities for question '{qid}'"
            )));
        }
        let confidence = entry
            .get("confidence")
            .and_then(|v| v.as_f64())
            .map(|f| f as f32)
            .unwrap_or_else(|| probs.values().copied().fold(0.0_f32, f32::max));
        out.insert(
            qid.clone(),
            Answer {
                probabilities: probs,
                confidence,
            },
        );
    }
    Ok(out)
}

/// Deterministic in-process mock decision model for testing and offline development.
#[derive(Debug, Clone)]
pub struct MockDecisionModel {
    pub supports_score: bool,
    pub simulated_latency: Duration,
    pub fail_with: Option<DegradedReason>,
}

impl Default for MockDecisionModel {
    fn default() -> Self {
        Self {
            supports_score: true,
            simulated_latency: Duration::from_millis(0),
            fail_with: None,
        }
    }
}

#[async_trait]
impl DecisionModelPort for MockDecisionModel {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_score: self.supports_score,
            max_questions: 64,
            context_window: 65_536,
        }
    }

    async fn score(
        &self,
        state: &str,
        questions: &BTreeMap<String, Question>,
        deadline: Instant,
    ) -> Result<HashMap<String, Answer>, ModelError> {
        if let Some(reason) = self.fail_with {
            return Err(match reason {
                DegradedReason::ModelLoading => ModelError::Loading("mock loading".into()),
                DegradedReason::Deadline => ModelError::Timeout,
                _ => ModelError::Unavailable("mock unavailable".into()),
            });
        }
        if deadline <= Instant::now() {
            return Err(ModelError::Timeout);
        }
        if !self.simulated_latency.is_zero() {
            if Instant::now() + self.simulated_latency > deadline {
                return Err(ModelError::Timeout);
            }
            tokio::time::sleep(self.simulated_latency).await;
        }

        // Extract query line and delimited blocks `[B00]...[/B00]` from state.
        let query_line = state
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches("Task:")
            .to_ascii_lowercase();
        let q_terms: Vec<&str> = query_line
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| {
                w.len() >= 3
                    && !matches!(
                        *w,
                        "the" | "and" | "for" | "with" | "fix" | "inspect" | "find" | "how"
                    )
            })
            .collect();

        let mut out = HashMap::new();
        for (qid, q) in questions {
            // Find the matching `[Bxx]` block in state.
            let tag = qid.split(':').next().unwrap_or(qid);
            let open = format!("[{tag}]");
            let close = format!("[/{tag}]");
            let block_text = state
                .find(&open)
                .and_then(|s| {
                    let rest = &state[s + open.len()..];
                    rest.find(&close).map(|e| &rest[..e])
                })
                .unwrap_or("")
                .to_ascii_lowercase();

            let hits = q_terms
                .iter()
                .filter(|&&t| block_text.contains(t))
                .count();
            let ratio = if q_terms.is_empty() {
                0.5
            } else {
                (hits as f32 / q_terms.len() as f32).clamp(0.0, 1.0)
            };

            let mut probs = HashMap::new();
            match q {
                Question::Noul { .. } => {
                    let yes = (0.15 + 0.8 * ratio).clamp(0.05, 0.98);
                    probs.insert("yes".to_string(), yes);
                    probs.insert("no".to_string(), 1.0 - yes);
                }
                Question::Score { .. } => {
                    let p_full = (0.1 + 0.8 * ratio).clamp(0.02, 0.92);
                    let p_skel = ((1.0 - p_full) * 0.65).clamp(0.04, 0.6);
                    let p_drop = (1.0 - p_full - p_skel).max(0.02);
                    probs.insert("full".to_string(), p_full);
                    probs.insert("skeleton".to_string(), p_skel);
                    probs.insert("drop".to_string(), p_drop);
                }
            }
            let conf = probs.values().copied().fold(0.0_f32, f32::max);
            out.insert(
                qid.clone(),
                Answer {
                    probabilities: probs,
                    confidence: conf,
                },
            );
        }

        Ok(out)
    }
}
