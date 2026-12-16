//! Optional, call-scoped measurements across the core model traits.
//! No global session registry, prompts, images, credentials or verdict text.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};

#[derive(Default)]
pub(crate) struct Trace {
    pub adapter: Option<&'static str>,
    pub model: Option<String>,
    pub server_latency_ms: Option<f64>,
    pub handshake: Option<Duration>,
    pub steps: Vec<Step>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) struct Cache {
    pub global_hit: bool,
    pub fovea_hit: bool,
    pub frame_hits: Option<u64>,
    pub frame_misses: Option<u64>,
}

pub(crate) struct Step {
    pub observation_id: u64,
    pub old_frame_id: Option<u64>,
    pub frame_id: u64,
    pub first_frame_id: u64,
    pub elapsed: Duration,
    pub inference_ms: f64,
    pub cache: Option<Cache>,
    pub status: &'static str,
}

tokio::task_local! {
    static TRACE: Arc<Mutex<Trace>>;
}

pub(crate) async fn measure<T>(work: impl Future<Output = T>) -> (T, Trace) {
    let data = Arc::new(Mutex::new(Trace::default()));
    let result = TRACE.scope(data.clone(), work).await;
    let trace = std::mem::take(&mut *data.lock().unwrap());
    (result, trace)
}

pub(in crate::models) fn record(update: impl FnOnce(&mut Trace)) {
    let _ = TRACE.try_with(|data| update(&mut data.lock().unwrap()));
}

/// Propagate this call's recorder into its WebSocket driver only.
pub(super) fn spawn(worker: impl Future<Output = ()> + Send + 'static) {
    if let Ok(data) = TRACE.try_with(Arc::clone) {
        tokio::spawn(TRACE.scope(data, worker));
    } else {
        tokio::spawn(worker);
    }
}
