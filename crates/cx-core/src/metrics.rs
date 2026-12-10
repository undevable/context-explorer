use crate::types::{DegradedReason, ResolveStatus};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

const MAX_RECENT_EXPLORES: usize = 12;

/// In-memory observability counters (§11.4).
#[derive(Debug, Default)]
pub struct Metrics {
    inner: Mutex<MetricsInner>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExploreEvent {
    pub workspace: String,
    pub intent: String,
    pub latency_ms: u64,
    pub returned_tokens: usize,
    pub baseline_tokens: usize,
    pub full_blocks: usize,
    pub skeleton_blocks: usize,
    pub max_p_full: f32,
    pub degraded_reason: Option<String>,
    pub cache_hit: bool,
}

#[derive(Debug, Clone)]
pub struct ExploreMetricSample {
    pub workspace: String,
    pub intent: String,
    pub latency_ms: u64,
    pub degraded_reason: Option<DegradedReason>,
    pub widened: bool,
    pub budget_exhausted: bool,
    pub cache_hit: bool,
    pub returned_tokens: usize,
    pub baseline_tokens: usize,
    pub full_blocks: usize,
    pub skeleton_blocks: usize,
    pub max_p_full: f32,
    pub low_confidence: bool,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct MetricsSnapshot {
    pub explore_requests: u64,
    pub explore_degraded: u64,
    pub degraded_by_reason: HashMap<String, u64>,
    pub widened_queries: u64,
    pub budget_exhausted: u64,
    pub cache_hits: u64,
    pub resolve_requests: u64,
    pub resolve_by_status: HashMap<String, u64>,
    pub explore_latency_ms_samples: Vec<u64>,
    pub total_returned_tokens: u64,
    pub total_baseline_tokens: u64,
    pub total_full_blocks: u64,
    pub total_skeleton_blocks: u64,
    pub max_p_full_sum: f64,
    pub max_p_full_samples: u64,
    pub low_confidence_count: u64,
    pub recent_explores: Vec<ExploreEvent>,
}

#[derive(Debug, Default)]
struct MetricsInner {
    snapshot: MetricsSnapshot,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_explore(&self, sample: ExploreMetricSample) {
        let mut g = self.inner.lock().unwrap();
        g.snapshot.explore_requests += 1;

        let reason_str = sample.degraded_reason.map(|reason| {
            match reason {
                DegradedReason::ModelUnavailable => "model_unavailable",
                DegradedReason::ModelLoading => "model_loading",
                DegradedReason::QueueTimeout => "queue_timeout",
                DegradedReason::Deadline => "deadline",
                DegradedReason::IndexWarming => "index_warming",
            }
            .to_string()
        });

        if let Some(ref key) = reason_str {
            g.snapshot.explore_degraded += 1;
            *g.snapshot
                .degraded_by_reason
                .entry(key.clone())
                .or_insert(0) += 1;
        }
        if sample.widened {
            g.snapshot.widened_queries += 1;
        }
        if sample.budget_exhausted {
            g.snapshot.budget_exhausted += 1;
        }
        if sample.cache_hit {
            g.snapshot.cache_hits += 1;
        }
        if sample.low_confidence {
            g.snapshot.low_confidence_count += 1;
        }

        g.snapshot.total_returned_tokens += sample.returned_tokens as u64;
        g.snapshot.total_baseline_tokens +=
            sample.baseline_tokens.max(sample.returned_tokens) as u64;
        g.snapshot.total_full_blocks += sample.full_blocks as u64;
        g.snapshot.total_skeleton_blocks += sample.skeleton_blocks as u64;
        if sample.degraded_reason.is_none() {
            g.snapshot.max_p_full_sum += sample.max_p_full as f64;
            g.snapshot.max_p_full_samples += 1;
        }

        if g.snapshot.explore_latency_ms_samples.len() >= 1024 {
            g.snapshot.explore_latency_ms_samples.remove(0);
        }
        g.snapshot
            .explore_latency_ms_samples
            .push(sample.latency_ms);

        if g.snapshot.recent_explores.len() >= MAX_RECENT_EXPLORES {
            g.snapshot.recent_explores.remove(0);
        }
        g.snapshot.recent_explores.push(ExploreEvent {
            workspace: sample.workspace,
            intent: sample.intent,
            latency_ms: sample.latency_ms,
            returned_tokens: sample.returned_tokens,
            baseline_tokens: sample.baseline_tokens.max(sample.returned_tokens),
            full_blocks: sample.full_blocks,
            skeleton_blocks: sample.skeleton_blocks,
            max_p_full: sample.max_p_full,
            degraded_reason: reason_str,
            cache_hit: sample.cache_hit,
        });
    }

    pub fn record_resolve(&self, status: ResolveStatus) {
        let mut g = self.inner.lock().unwrap();
        g.snapshot.resolve_requests += 1;
        let key = format!("{status:?}").to_lowercase();
        *g.snapshot.resolve_by_status.entry(key).or_insert(0) += 1;
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        self.inner.lock().unwrap().snapshot.clone()
    }
}
