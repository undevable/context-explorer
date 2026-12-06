use crate::types::{DegradedReason, ResolveStatus};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Mutex;

/// In-memory observability counters (§11.4).
#[derive(Debug, Default)]
pub struct Metrics {
    inner: Mutex<MetricsInner>,
}

#[derive(Debug, Default, Serialize, Clone)]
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
}

#[derive(Debug, Default)]
struct MetricsInner {
    snapshot: MetricsSnapshot,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_explore(
        &self,
        latency_ms: u64,
        degraded_reason: Option<DegradedReason>,
        widened: bool,
        budget_exhausted: bool,
        cache_hit: bool,
    ) {
        let mut g = self.inner.lock().unwrap();
        g.snapshot.explore_requests += 1;
        if let Some(reason) = degraded_reason {
            g.snapshot.explore_degraded += 1;
            let key = match reason {
                DegradedReason::ModelUnavailable => "model_unavailable",
                DegradedReason::ModelLoading => "model_loading",
                DegradedReason::QueueTimeout => "queue_timeout",
                DegradedReason::Deadline => "deadline",
                DegradedReason::IndexWarming => "index_warming",
            }
            .to_string();
            *g.snapshot.degraded_by_reason.entry(key).or_insert(0) += 1;
        }
        if widened {
            g.snapshot.widened_queries += 1;
        }
        if budget_exhausted {
            g.snapshot.budget_exhausted += 1;
        }
        if cache_hit {
            g.snapshot.cache_hits += 1;
        }
        if g.snapshot.explore_latency_ms_samples.len() >= 1024 {
            g.snapshot.explore_latency_ms_samples.remove(0);
        }
        g.snapshot.explore_latency_ms_samples.push(latency_ms);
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
