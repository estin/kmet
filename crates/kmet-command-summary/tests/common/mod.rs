#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use kmet_command_summary::SummaryError;
use kmet_command_summary::service::{Engine, InferenceRequest};

/// Deterministic engine for tests. It counts calls and can block on a gate.
pub struct MockEngine {
    pub calls: Arc<AtomicUsize>,
    pub delay_ms: u64,
    pub fail_first: usize,
    pub gate: Option<Arc<AtomicBool>>,
    pub fixed: Option<String>,
}

impl MockEngine {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            delay_ms: 0,
            fail_first: 0,
            gate: None,
            fixed: None,
        })
    }

    pub fn with_delay(delay_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            delay_ms,
            fail_first: 0,
            gate: None,
            fixed: None,
        })
    }

    pub fn with_fixed(text: &str) -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            delay_ms: 0,
            fail_first: 0,
            gate: None,
            fixed: Some(text.to_owned()),
        })
    }

    pub fn with_gate() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            delay_ms: 0,
            fail_first: 0,
            gate: Some(Arc::new(AtomicBool::new(false))),
            fixed: None,
        })
    }

    pub fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Engine for MockEngine {
    fn infer(&self, request: &InferenceRequest) -> Result<String, SummaryError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call <= self.fail_first {
            return Err(SummaryError::Inference("mock failure".to_owned()));
        }
        if let Some(gate) = &self.gate {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !gate.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if self.delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.delay_ms));
        }
        if let Some(fixed) = &self.fixed {
            return Ok(fixed.clone());
        }
        if request.command.contains("failing") {
            return Err(SummaryError::Inference("command failed".to_owned()));
        }
        let first = request
            .command
            .split_whitespace()
            .next()
            .unwrap_or("command");
        Ok(format!("Run {first}"))
    }
}

pub async fn wait_for_socket(path: &std::path::Path) {
    for _ in 0..200 {
        if kmet_command_summary::socket::socket_is_live(path) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("socket never became live: {}", path.display());
}
