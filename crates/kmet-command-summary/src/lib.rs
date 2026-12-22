//! Local Bash command summaries with an optional shared inference daemon.
//!
//! The crate hides ONNX Runtime and tokenizer types behind an optional
//! `inference` feature. Without it, the crate still provides validation, the
//! bounded cache, the daemon protocol, and the daemon server for mock engines.

pub mod cache;
pub mod client;
pub mod config;
pub mod daemon;
pub mod error;
pub mod prompt;
pub mod protocol;
pub mod service;
pub mod socket;

#[cfg(feature = "inference")]
pub mod engine;
#[cfg(feature = "model-fetch")]
pub mod fetch;

pub use client::{CommandSummarizer, SummarizerConfig};
pub use config::{CacheConfig, Limits, ModelPreset, SummaryConfig, SummaryMode, default_model_dir};
pub use error::SummaryError;
pub use prompt::PromptTemplate;
pub use service::SummaryService;
