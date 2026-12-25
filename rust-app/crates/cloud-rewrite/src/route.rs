//! Asking the services in the order of the list.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use rust_app_core::rewrite_services::{
    LOCAL, complete_chain, extra_time, is_usable, services_limit,
};
use rust_protocol::{RewriteProviderEntry, TranslationFailureKind as Kind};

use crate::{
    Failure,
    http::Stopped,
    request::{Plan, plan_rewrite, read_rewrite},
};

/// One service gets this long for a short text. The user sees that the text is
/// on its way and can stop the request.
const SERVICE_LIMIT: Duration = Duration::from_secs(45);
const LEAST_USEFUL_TIME: Duration = Duration::from_secs(2);

/// The request, and the check that turns an answer into the finished text.
pub struct Prompt<'a> {
    pub messages: &'a [(&'static str, String)],
    pub characters: usize,
    pub accept: &'a dyn Fn(&str) -> Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub provider_id: String,
    pub failure: Failure,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Rewritten {
        provider_id: String,
        text: String,
        attempts: Vec<Attempt>,
    },
    /// The local model is next. The worker owns it.
    UseLocal {
        attempts: Vec<Attempt>,
    },
    Cancelled,
    /// No service gave a text, and the local model is switched off.
    Exhausted {
        attempts: Vec<Attempt>,
    },
}

/// The list of the user and what the last request to each service failed with.
///
/// A failure is only shown. The user pressed the shortcut, so every request
/// asks the first service again, and a new key or a free minute works at once.
#[derive(Clone)]
pub struct Route {
    chain: Vec<RewriteProviderEntry>,
    failures: HashMap<String, Failure>,
}

impl Default for Route {
    fn default() -> Self {
        Self {
            chain: complete_chain(&[]),
            failures: HashMap::new(),
        }
    }
}

impl Route {
    /// A service with a new model or address starts with a clean record.
    pub fn set_chain(&mut self, entries: &[RewriteProviderEntry]) {
        let chain = complete_chain(entries);
        let same_settings = |id: &str| {
            let find = |chain: &[RewriteProviderEntry]| {
                chain
                    .iter()
                    .find(|entry| entry.id == id)
                    .map(|entry| (entry.model.clone(), entry.endpoint.clone()))
            };
            find(&self.chain) == find(&chain)
        };
        self.failures.retain(|id, _| same_settings(id));
        self.chain = chain;
    }

    #[must_use]
    pub fn chain(&self) -> &[RewriteProviderEntry] {
        &self.chain
    }

    #[must_use]
    pub fn failure(&self, id: &str) -> Option<&Failure> {
        self.failures.get(id)
    }

    /// A new key says nothing about the old failures.
    pub fn forget(&mut self, id: &str) {
        self.failures.remove(id);
    }

    /// Keeps what a request outside the walk said about the key.
    pub fn note_key(&mut self, id: &str, refused: Option<Failure>) {
        match refused {
            Some(failure) => {
                self.failures.insert(id.to_owned(), failure);
            }
            None if self
                .failure(id)
                .is_some_and(|failure| failure.kind == Kind::Credential) =>
            {
                self.failures.remove(id);
            }
            None => {}
        }
    }

    /// Takes over what the requests of `other` found out.
    pub fn adopt_failures(&mut self, other: Self) {
        self.failures = other.failures;
    }

    /// Asks one service after another. `secret_for` is called right before a
    /// service is asked and gives its key, or `None` when the service must not
    /// be asked. `send` returns the body of an answer.
    pub fn rewrite(
        &mut self,
        prompt: &Prompt<'_>,
        secret_for: impl Fn(&RewriteProviderEntry) -> Option<String>,
        send: impl Fn(&Plan, Duration) -> Result<String, Stopped>,
    ) -> Outcome {
        let service_limit = SERVICE_LIMIT + extra_time(prompt.characters);
        let deadline = Instant::now() + services_limit(prompt.characters);
        let mut attempts = Vec::new();
        for entry in self.chain.clone() {
            if !is_usable(&entry, |_| true) {
                continue;
            }
            if entry.id == LOCAL {
                return Outcome::UseLocal { attempts };
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left < LEAST_USEFUL_TIME {
                continue;
            }
            let Some(secret) = secret_for(&entry) else {
                continue;
            };
            let answer = plan_rewrite(&entry, &secret, prompt.messages)
                .map_err(Stopped::Failed)
                .and_then(|plan| send(&plan, left.min(service_limit)))
                .and_then(|body| Ok(read_rewrite(&entry.id, &body)?))
                .and_then(|answer| {
                    (prompt.accept)(&answer).ok_or_else(|| {
                        Failure::new(Kind::Rejected, "the answer is not a rewrite").into()
                    })
                });
            match answer {
                Ok(text) => {
                    self.failures.remove(&entry.id);
                    return Outcome::Rewritten {
                        provider_id: entry.id,
                        text,
                        attempts,
                    };
                }
                Err(Stopped::Cancelled) => return Outcome::Cancelled,
                Err(Stopped::Failed(failure)) => {
                    self.failures.insert(entry.id.clone(), failure.clone());
                    attempts.push(Attempt {
                        provider_id: entry.id,
                        failure,
                    });
                }
            }
        }
        Outcome::Exhausted { attempts }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use rust_app_core::rewrite_services::{ANTHROPIC, GEMINI, OPENAI};
    use serde_json::json;

    use super::*;

    fn route(enabled: &[&str]) -> Route {
        let mut route = Route::default();
        let entries: Vec<_> = enabled
            .iter()
            .map(|id| RewriteProviderEntry {
                id: (*id).to_owned(),
                enabled: true,
                model: None,
                endpoint: None,
            })
            .collect();
        route.set_chain(&entries);
        route
    }

    fn openai(text: &str) -> String {
        json!({ "status": "completed", "output": [{ "type": "message",
            "content": [{ "type": "output_text", "text": text }] }] })
        .to_string()
    }

    /// Runs one request and returns the services that were really asked.
    fn run(
        route: &mut Route,
        answer: impl Fn(&str) -> Result<String, Stopped>,
    ) -> (Outcome, Vec<String>) {
        let asked = RefCell::new(Vec::new());
        let messages = [("system", String::new()), ("user", "text".to_owned())];
        let outcome = route.rewrite(
            &Prompt {
                messages: &messages,
                characters: 4,
                accept: &|answer| (answer != "nonsense").then(|| answer.to_owned()),
            },
            |entry| (entry.id != GEMINI).then(|| "key".to_owned()),
            |plan, budget| {
                assert!(budget <= SERVICE_LIMIT);
                let host = plan.url.split('/').nth(2).unwrap().to_owned();
                asked.borrow_mut().push(host.clone());
                answer(&host)
            },
        );
        (outcome, asked.into_inner())
    }

    fn failed(kind: Kind) -> Result<String, Stopped> {
        Err(Failure::new(kind, "").into())
    }

    #[test]
    fn a_list_nobody_changed_asks_no_service() {
        let (outcome, asked) = run(&mut Route::default(), |_| unreachable!());
        assert_eq!(outcome, Outcome::UseLocal { attempts: vec![] });
        assert!(asked.is_empty());
    }

    #[test]
    fn nothing_below_the_local_model_is_asked() {
        let (outcome, asked) = run(&mut route(&[LOCAL, OPENAI]), |_| unreachable!());
        assert_eq!(outcome, Outcome::UseLocal { attempts: vec![] });
        assert!(asked.is_empty());
    }

    #[test]
    fn a_service_without_a_key_is_passed_over_and_the_first_text_ends_the_walk() {
        let (outcome, asked) = run(&mut route(&[GEMINI, OPENAI, ANTHROPIC, LOCAL]), |_| {
            Ok(openai("Done."))
        });
        assert_eq!(asked, ["api.openai.com"]);
        assert_eq!(
            outcome,
            Outcome::Rewritten {
                provider_id: OPENAI.to_owned(),
                text: "Done.".to_owned(),
                attempts: vec![],
            }
        );
    }

    #[test]
    fn a_failed_service_hands_over_to_the_next_row() {
        let mut route = route(&[OPENAI, ANTHROPIC, LOCAL]);
        let (outcome, asked) = run(&mut route, |_| failed(Kind::Credential));
        assert_eq!(asked.len(), 2);
        let Outcome::UseLocal { attempts } = outcome else {
            panic!("the local model is the reserve");
        };
        assert_eq!(attempts.len(), 2);
        assert_eq!(route.failure(OPENAI).unwrap().kind, Kind::Credential);
        // The next press asks again, and an answer clears the record.
        assert_eq!(run(&mut route, |_| Ok(openai("Done."))).1.len(), 1);
        assert_eq!(route.failure(OPENAI), None);
    }

    #[test]
    fn an_answer_that_is_no_rewrite_is_refused() {
        let (outcome, _) = run(&mut route(&[OPENAI]), |_| Ok(openai("nonsense")));
        assert!(matches!(outcome, Outcome::Exhausted { attempts }
            if attempts[0].failure.kind == Kind::Rejected));
    }

    #[test]
    fn a_cancelled_walk_ends_and_new_settings_clear_the_record() {
        let mut route = route(&[OPENAI, ANTHROPIC]);
        assert_eq!(
            run(&mut route, |_| Err(Stopped::Cancelled)),
            (Outcome::Cancelled, vec!["api.openai.com".to_owned()])
        );
        run(&mut route, |_| failed(Kind::Misconfigured));
        let mut chain = route.chain().to_vec();
        chain[0].model = Some("another".to_owned());
        route.set_chain(&chain);
        assert_eq!(route.failure(OPENAI), None);
        assert!(route.failure(ANTHROPIC).is_some());
    }
}
