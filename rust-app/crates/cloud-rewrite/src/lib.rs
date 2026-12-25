//! Rewriting text with a language model of a cloud service.
//!
//! The user arranges the services and the local model in one ordered list. This
//! crate asks the services in that order and stops at the local model, which
//! belongs to the worker. A request is data until [`Http`] sends it, so a test
//! can read exactly what would leave the computer.

mod http;
mod request;
mod route;

pub use http::{Http, Stopped};
pub use request::{Plan, plan_models, plan_rewrite, read_models, read_rewrite};
pub use route::{Attempt, Outcome, Prompt, Route};

use std::time::Duration;

use rust_protocol::TranslationFailureKind;

/// Why a service gave no usable text. `detail` is for the diagnostics: it holds
/// our own words and the error code of the service, never the text or the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: TranslationFailureKind,
    pub retry_after: Option<Duration>,
    pub detail: String,
}

impl Failure {
    pub(crate) fn new(kind: TranslationFailureKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            retry_after: None,
            detail: detail.into(),
        }
    }
}
