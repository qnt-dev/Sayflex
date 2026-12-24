//! Walking the list until something translates.
//!
//! The walk has a deadline. A translation the user is waiting for is worth a
//! few seconds, not a few minutes: past that the local engine — which is
//! usually somewhere in the same list — will have finished anyway, and a
//! preview that arrives after the user has moved on is worse than one that
//! never came.

use std::time::{Duration, Instant};

use crate::{
    ProviderEntry, ProviderId,
    chain::{Chain, Ledger},
    failure::{ProviderFailure, redact_secret},
    request::{PlanError, RequestPlan, plan_batch_request},
};

/// The whole walk for a short text, however many providers it touches.
pub const TOTAL_DEADLINE: Duration = Duration::from_secs(12);
/// No single service holds up the rest of the list for longer than this on a
/// short text.
pub const PER_PROVIDER_LIMIT: Duration = Duration::from_secs(6);
/// Texts up to this length keep the limits above.
const SHORT_TEXT_CHARACTERS: usize = 2_000;
const MAX_EXTRA_PROVIDER_TIME: Duration = Duration::from_secs(20);
/// Below this there is no point starting another request; the answer would
/// arrive after the deadline it was meant to beat.
const MINIMUM_BUDGET: Duration = Duration::from_millis(700);

/// Time that a service needs beyond the short-text limit.
fn extra_provider_time(characters: usize) -> Duration {
    // Allow half a second per thousand extra characters.
    let extra_ms = characters.saturating_sub(SHORT_TEXT_CHARACTERS) as u64 / 2;
    Duration::from_millis(extra_ms).min(MAX_EXTRA_PROVIDER_TIME)
}

/// Somewhere to ask whether the user has given up waiting.
pub trait CancelSignal {
    fn is_cancelled(&self) -> bool;
}

impl<F: Fn() -> bool> CancelSignal for F {
    fn is_cancelled(&self) -> bool {
        self()
    }
}

/// What a plan turns into when it is actually sent.
pub trait RequestExecutor {
    /// Returns the translated text, or why this provider did not produce one.
    fn execute(&self, plan: &RequestPlan, budget: Duration) -> Result<String, ProviderFailure>;

    /// Executes one provider-native batch. The outer error belongs to the
    /// request, while each inner result belongs to one fixed input position.
    fn execute_batch(
        &self,
        plan: &RequestPlan,
        budget: Duration,
        expected: usize,
    ) -> Result<Vec<Result<String, ProviderFailure>>, ProviderFailure> {
        if expected == 1 {
            Ok(vec![self.execute(plan, budget)])
        } else {
            Err(ProviderFailure::Unsupported(
                "this transport does not support batch translation".into(),
            ))
        }
    }
}

/// What one provider did when it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Never asked, and why.
    Skipped(String),
    Failed(ProviderFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub provider: ProviderId,
    pub outcome: AttemptOutcome,
}

/// How the walk ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    Translated {
        provider: ProviderId,
        text: String,
        attempts: Vec<Attempt>,
    },
    /// The walk reached the local engine. It is not asked from here — the
    /// worker owns it — so the walk stops and hands back.
    UseLocalEngine { attempts: Vec<Attempt> },
    /// The user stopped waiting.
    Cancelled { attempts: Vec<Attempt> },
    /// Everyone was asked and nobody answered.
    Exhausted { attempts: Vec<Attempt> },
}

/// The translation being asked for.
///
/// The three of these travel together through every provider in the walk, and
/// naming them once is clearer than repeating a text, an optional source and a
/// target down the call chain.
#[derive(Debug, Clone, Copy)]
pub struct Translation<'a> {
    pub text: &'a str,
    /// `None` asks the service to detect it, which both providers can do.
    pub source: Option<&'a str>,
    pub target: &'a str,
}

#[derive(Clone)]
pub struct Router {
    chain: Chain,
    ledger: Ledger,
}

impl Router {
    #[must_use]
    pub fn new(chain: Chain) -> Self {
        Self {
            chain,
            ledger: Ledger::default(),
        }
    }

    #[must_use]
    pub fn chain(&self) -> &Chain {
        &self.chain
    }

    pub fn chain_mut(&mut self) -> &mut Chain {
        &mut self.chain
    }

    #[must_use]
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    pub fn replace_ledger(&mut self, ledger: Ledger) {
        self.ledger = ledger;
    }

    #[must_use]
    pub fn into_ledger(self) -> Ledger {
        self.ledger
    }

    pub fn forget(&mut self, id: &ProviderId) {
        self.ledger.forget(id);
    }

    /// Asks each provider in turn until one answers.
    ///
    /// A provider with no key is skipped before a request is built, so a
    /// missing key never becomes a failed request against somebody's quota.
    pub fn translate(
        &mut self,
        asked: Translation<'_>,
        started: Instant,
        secret_for: &impl Fn(&ProviderId) -> Option<String>,
        executor: &impl RequestExecutor,
        cancel: &impl CancelSignal,
    ) -> RouteOutcome {
        self.translate_batch(
            &[asked.text],
            asked.source,
            asked.target,
            started,
            secret_for,
            executor,
            cancel,
        )
        .remove(0)
    }

    /// Walks the configured providers once per batch. A later provider sees
    /// only inputs the earlier ones could not translate.
    #[allow(clippy::too_many_arguments)]
    pub fn translate_batch(
        &mut self,
        texts: &[&str],
        source: Option<&str>,
        target: &str,
        started: Instant,
        secret_for: &impl Fn(&ProviderId) -> Option<String>,
        executor: &impl RequestExecutor,
        cancel: &impl CancelSignal,
    ) -> Vec<RouteOutcome> {
        self.translate_batch_checked(
            texts,
            source,
            target,
            started,
            secret_for,
            executor,
            cancel,
            &|_, _| Ok(()),
        )
    }

    /// Checks each answer before removing its input from the fallback queue.
    #[allow(clippy::too_many_arguments)]
    pub fn translate_batch_checked(
        &mut self,
        texts: &[&str],
        source: Option<&str>,
        target: &str,
        started: Instant,
        secret_for: &impl Fn(&ProviderId) -> Option<String>,
        executor: &impl RequestExecutor,
        cancel: &impl CancelSignal,
        validate: &impl Fn(&str, &str) -> Result<(), ProviderFailure>,
    ) -> Vec<RouteOutcome> {
        let candidates = self.chain.candidates(&self.ledger, started, |id| {
            !id.needs_credential() || secret_for(id).is_some()
        });
        let mut results = vec![None; texts.len()];
        let mut pending = (0..texts.len()).collect::<Vec<_>>();
        let mut attempts = vec![Vec::new(); texts.len()];
        let extra = extra_provider_time(texts.iter().map(|text| text.chars().count()).sum());
        let per_provider_limit = PER_PROVIDER_LIMIT + extra;
        // Keep room for a second full attempt while bounding the whole walk.
        let deadline = started + TOTAL_DEADLINE + extra * 2;
        let mut use_local = false;

        for id in candidates {
            if pending.is_empty() || cancel.is_cancelled() {
                break;
            }
            if id.is_local() {
                use_local = true;
                break;
            }
            let Some(entry) = self.chain.entry(&id).cloned() else {
                continue;
            };
            let Some(secret) = secret_for(&id) else {
                continue;
            };
            let inputs = pending
                .iter()
                .map(|&index| texts[index])
                .collect::<Vec<_>>();
            let plan = match plan_batch_request(&entry, &secret, &inputs, source, target) {
                Ok(plan) => plan,
                Err(error) => {
                    let failure = plan_failure(&entry, &error);
                    self.ledger.record_failure(&id, &failure, Instant::now());
                    for &index in &pending {
                        attempts[index].push(Attempt {
                            provider: id.clone(),
                            outcome: AttemptOutcome::Failed(failure.clone()),
                        });
                    }
                    continue;
                }
            };

            let Some(budget) = remaining_budget(Instant::now(), deadline, per_provider_limit)
            else {
                for &index in &pending {
                    attempts[index].push(Attempt {
                        provider: id.clone(),
                        outcome: AttemptOutcome::Skipped(
                            "not enough time left before the deadline".to_owned(),
                        ),
                    });
                }
                continue;
            };

            let response = executor.execute_batch(&plan, budget, pending.len());
            if cancel.is_cancelled() {
                break;
            }
            let answers = match response {
                Ok(answers) if answers.len() == pending.len() => answers,
                Ok(_) => vec![
                    Err(ProviderFailure::Unavailable(
                        "the transport returned an unexpected number of translations".into()
                    ));
                    pending.len()
                ],
                Err(failure) => vec![Err(failure); pending.len()],
            };
            let (mut answered, mut first_failure) = (false, None);
            let mut unresolved = Vec::new();
            for (index, answer) in pending.into_iter().zip(answers) {
                match answer.and_then(|text| validate(texts[index], &text).map(|()| text)) {
                    Ok(text) => {
                        answered = true;
                        results[index] = Some(RouteOutcome::Translated {
                            provider: id.clone(),
                            text,
                            attempts: std::mem::take(&mut attempts[index]),
                        });
                    }
                    Err(failure) => {
                        let failure = redact(failure, &secret);
                        let can_fail_over = failure.should_fail_over();
                        first_failure.get_or_insert_with(|| failure.clone());
                        attempts[index].push(Attempt {
                            provider: id.clone(),
                            outcome: AttemptOutcome::Failed(failure),
                        });
                        if can_fail_over {
                            unresolved.push(index);
                        } else {
                            results[index] = Some(RouteOutcome::Exhausted {
                                attempts: std::mem::take(&mut attempts[index]),
                            });
                        }
                    }
                }
            }
            if answered {
                self.ledger.record_success(&id);
            } else if let Some(failure) = first_failure {
                self.ledger.record_failure(&id, &failure, Instant::now());
            }
            pending = unresolved;
        }
        let cancelled = cancel.is_cancelled();
        results
            .into_iter()
            .zip(attempts)
            .map(|(result, attempts)| {
                result.unwrap_or({
                    if cancelled {
                        RouteOutcome::Cancelled { attempts }
                    } else if use_local {
                        RouteOutcome::UseLocalEngine { attempts }
                    } else {
                        RouteOutcome::Exhausted { attempts }
                    }
                })
            })
            .collect()
    }
}

fn plan_failure(entry: &ProviderEntry, error: &PlanError) -> ProviderFailure {
    match error {
        PlanError::MissingSetting(_) => ProviderFailure::Misconfigured(error.to_string()),
        PlanError::Unsupported(_) => ProviderFailure::Unsupported(error.to_string()),
        PlanError::RequestTooLarge => ProviderFailure::Rejected(error.to_string()),
        PlanError::NoTargetLanguage => {
            ProviderFailure::Rejected(format!("{} was asked for no language", entry.id.as_str()))
        }
    }
}

fn redact(failure: ProviderFailure, secret: &str) -> ProviderFailure {
    match failure {
        ProviderFailure::Credential(detail) => {
            ProviderFailure::Credential(redact_secret(&detail, secret))
        }
        ProviderFailure::Misconfigured(detail) => {
            ProviderFailure::Misconfigured(redact_secret(&detail, secret))
        }
        ProviderFailure::Unavailable(detail) => {
            ProviderFailure::Unavailable(redact_secret(&detail, secret))
        }
        ProviderFailure::Timeout(detail) => {
            ProviderFailure::Timeout(redact_secret(&detail, secret))
        }
        ProviderFailure::Unsupported(detail) => {
            ProviderFailure::Unsupported(redact_secret(&detail, secret))
        }
        ProviderFailure::Rejected(detail) => {
            ProviderFailure::Rejected(redact_secret(&detail, secret))
        }
        other => other,
    }
}

fn remaining_budget(
    now: Instant,
    deadline: Instant,
    per_provider_limit: Duration,
) -> Option<Duration> {
    let left = deadline.checked_duration_since(now)?;
    (left >= MINIMUM_BUDGET).then(|| left.min(per_provider_limit))
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use super::{Attempt, AttemptOutcome, RequestExecutor, RouteOutcome, Router, Translation};
    use crate::{
        ProviderEntry, ProviderId,
        chain::Chain,
        failure::{ProviderFailure, classify_response},
        request::RequestPlan,
    };

    struct Scripted {
        answers: RefCell<Vec<Result<String, ProviderFailure>>>,
        seen: RefCell<Vec<String>>,
        /// The bodies that would have left the machine, in order. A test that
        /// only counts requests cannot tell a correct one from a wrong one.
        bodies: RefCell<Vec<String>>,
    }

    impl Scripted {
        fn new(answers: Vec<Result<String, ProviderFailure>>) -> Self {
            Self {
                answers: RefCell::new(answers),
                seen: RefCell::new(Vec::new()),
                bodies: RefCell::new(Vec::new()),
            }
        }
    }

    impl RequestExecutor for Scripted {
        fn execute(
            &self,
            plan: &RequestPlan,
            _budget: Duration,
        ) -> Result<String, ProviderFailure> {
            self.seen.borrow_mut().push(plan.url.clone());
            self.bodies.borrow_mut().push(plan.body.clone());
            if self.answers.borrow().is_empty() {
                return Err(ProviderFailure::Unavailable("no answer scripted".into()));
            }
            self.answers.borrow_mut().remove(0)
        }
    }

    #[test]
    fn batch_failover_asks_the_next_provider_only_for_unresolved_slots() {
        #[derive(Default)]
        struct BatchFixture {
            bodies: RefCell<Vec<serde_json::Value>>,
        }
        impl RequestExecutor for BatchFixture {
            fn execute(&self, _: &RequestPlan, _: Duration) -> Result<String, ProviderFailure> {
                panic!("a native batch must use the batch transport")
            }

            fn execute_batch(
                &self,
                plan: &RequestPlan,
                _: Duration,
                expected: usize,
            ) -> Result<Vec<Result<String, ProviderFailure>>, ProviderFailure> {
                self.bodies
                    .borrow_mut()
                    .push(serde_json::from_str(&plan.body).unwrap());
                match plan.provider.as_str() {
                    ProviderId::DEEPL => {
                        assert_eq!(expected, 4);
                        Ok(vec![
                            Ok("один".into()),
                            Err(ProviderFailure::Empty),
                            Ok("три".into()),
                            Ok("урон 26".into()),
                        ])
                    }
                    ProviderId::AZURE => {
                        assert_eq!(expected, 2);
                        Ok(vec![Ok("два".into()), Ok("урон 25".into())])
                    }
                    other => panic!("unexpected provider {other}"),
                }
            }
        }
        let executor = BatchFixture::default();
        let mut router = Router::new(chain(&[
            ProviderId::DEEPL,
            ProviderId::AZURE,
            ProviderId::LOCAL,
        ]));
        let output = router.translate_batch_checked(
            &["one", "two", "three", "damage 25"],
            Some("en"),
            "ru",
            Instant::now(),
            &|_| Some("example-key".into()),
            &executor,
            &|| false,
            &|source, translated| {
                if source == "damage 25" && !translated.ends_with("25") {
                    return Err(ProviderFailure::ProtectedValuesChanged);
                }
                Ok(())
            },
        );
        assert_eq!(output.len(), 4);
        assert!(
            matches!(&output[0], RouteOutcome::Translated { provider, text, attempts }
            if provider.as_str() == ProviderId::DEEPL && text == "один" && attempts.is_empty())
        );
        assert!(
            matches!(&output[1], RouteOutcome::Translated { provider, text, attempts }
            if provider.as_str() == ProviderId::AZURE && text == "два" && attempts.len() == 1)
        );
        assert!(
            matches!(&output[2], RouteOutcome::Translated { provider, text, attempts }
            if provider.as_str() == ProviderId::DEEPL && text == "три" && attempts.is_empty())
        );
        assert!(
            matches!(&output[3], RouteOutcome::Translated { provider, text, attempts }
            if provider.as_str() == ProviderId::AZURE && text == "урон 25"
                && matches!(attempts.as_slice(), [Attempt { outcome: AttemptOutcome::Failed(ProviderFailure::ProtectedValuesChanged), .. }]))
        );
        let bodies = executor.bodies.borrow();
        assert_eq!(
            bodies[0]["text"],
            serde_json::json!(["one", "two", "three", "damage 25"])
        );
        assert_eq!(
            bodies[1],
            serde_json::json!([{ "Text": "two" }, { "Text": "damage 25" }])
        );
    }

    struct CancelsBeforeReturning {
        cancelled: Arc<AtomicBool>,
    }

    impl RequestExecutor for CancelsBeforeReturning {
        fn execute(
            &self,
            _plan: &RequestPlan,
            _budget: Duration,
        ) -> Result<String, ProviderFailure> {
            self.cancelled.store(true, Ordering::Release);
            Ok("stale answer".to_owned())
        }
    }

    fn chain(ids: &[&str]) -> Chain {
        Chain::new(
            ids.iter()
                .map(|id| ProviderEntry {
                    id: ProviderId::new(id),
                    enabled: true,
                    region: Some("westeurope".to_owned()),
                })
                .collect(),
        )
    }

    fn key(_id: &ProviderId) -> Option<String> {
        Some("279a2e9d-83b3-c416-7e2d-f721593e42a0:fx".to_owned())
    }

    #[test]
    fn a_request_cancelled_during_http_cannot_publish_or_change_the_ledger() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let executor = CancelsBeforeReturning {
            cancelled: Arc::clone(&cancelled),
        };
        let mut router = Router::new(chain(&[ProviderId::DEEPL, ProviderId::LOCAL]));

        let outcome = router.translate(
            Translation {
                text: "newer work now owns the popup",
                source: Some("en"),
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| cancelled.load(Ordering::Acquire),
        );

        assert!(matches!(outcome, RouteOutcome::Cancelled { .. }));
    }

    #[test]
    fn the_walk_sends_the_direction_it_was_given_and_no_other() {
        // Through the router itself, not around it. The desktop names neither
        // language for any selection; the worker resolves the pair and hands it
        // here, and this is what the service then receives. It used to receive
        // a request to translate English into English.
        for (text, source, target, expect_source, expect_target) in [
            (
                "The quick brown fox",
                "en",
                "ru",
                "\"source_lang\":\"EN\"",
                "\"target_lang\":\"RU\"",
            ),
            (
                "Проверка связи",
                "ru",
                "en",
                "\"source_lang\":\"RU\"",
                "\"target_lang\":\"EN-GB\"",
            ),
        ] {
            let mut router = Router::new(chain(&[ProviderId::DEEPL, ProviderId::LOCAL]));
            let executor = Scripted::new(vec![Ok("answered".to_owned())]);

            let outcome = router.translate(
                Translation {
                    text,
                    source: Some(source),
                    target,
                },
                Instant::now(),
                &key,
                &executor,
                &|| false,
            );

            assert!(matches!(outcome, RouteOutcome::Translated { .. }));
            let bodies = executor.bodies.borrow();
            let body = bodies.first().expect("one request went out");
            assert!(body.contains(expect_source), "{text}: {body}");
            assert!(body.contains(expect_target), "{text}: {body}");
        }
    }

    #[test]
    fn the_first_service_that_answers_ends_the_walk() {
        let mut router = Router::new(chain(&[
            ProviderId::DEEPL,
            ProviderId::AZURE,
            ProviderId::LOCAL,
        ]));
        let executor = Scripted::new(vec![Ok("привет".to_owned())]);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: Some("en"),
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| false,
        );

        match outcome {
            RouteOutcome::Translated {
                provider,
                text,
                attempts,
            } => {
                assert_eq!(provider.as_str(), ProviderId::DEEPL);
                assert_eq!(text, "привет");
                assert!(attempts.is_empty());
            }
            other => panic!("expected a translation, got {other:?}"),
        }
        assert_eq!(executor.seen.borrow().len(), 1, "nobody else was asked");
    }

    #[test]
    fn a_spent_allowance_moves_on_to_the_next_service() {
        let mut router = Router::new(chain(&[
            ProviderId::DEEPL,
            ProviderId::AZURE,
            ProviderId::LOCAL,
        ]));
        let executor = Scripted::new(vec![
            Err(ProviderFailure::QuotaExhausted { retry_after: None }),
            Ok("привет".to_owned()),
        ]);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: Some("en"),
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| false,
        );

        match outcome {
            RouteOutcome::Translated {
                provider, attempts, ..
            } => {
                assert_eq!(provider.as_str(), ProviderId::AZURE);
                assert_eq!(attempts.len(), 1);
            }
            other => panic!("expected the second service to answer, got {other:?}"),
        }
    }

    #[test]
    fn deepls_real_quota_response_reaches_the_next_configured_provider() {
        let mut router = Router::new(chain(&[
            ProviderId::DEEPL,
            ProviderId::AZURE,
            ProviderId::LOCAL,
        ]));
        let deepl_456 = classify_response(
            ProviderId::DEEPL,
            456,
            None,
            r#"{"message":"Quota exceeded"}"#,
        );
        let executor = Scripted::new(vec![Err(deepl_456), Ok("привет".to_owned())]);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: Some("en"),
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| false,
        );

        match outcome {
            RouteOutcome::Translated {
                provider, attempts, ..
            } => {
                assert_eq!(provider.as_str(), ProviderId::AZURE);
                assert!(matches!(
                    attempts.as_slice(),
                    [super::Attempt {
                        outcome: AttemptOutcome::Failed(ProviderFailure::QuotaExhausted { .. }),
                        ..
                    }]
                ));
            }
            other => panic!("DeepL quota should fall through, got {other:?}"),
        }
        assert_eq!(executor.seen.borrow().len(), 2);
    }

    #[test]
    fn the_walk_stops_at_the_local_engine_and_hands_back() {
        // Everything below the local engine is unreachable, which is what the
        // interface has to say about those rows.
        let mut router = Router::new(chain(&[ProviderId::LOCAL, ProviderId::DEEPL]));
        let executor = Scripted::new(vec![Ok("never asked".to_owned())]);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: None,
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| false,
        );

        assert!(matches!(outcome, RouteOutcome::UseLocalEngine { .. }));
        assert!(executor.seen.borrow().is_empty());
    }

    #[test]
    fn an_empty_answer_is_one_service_failing_and_the_next_is_asked() {
        // This asserted the opposite, on the reasoning that the same nothing
        // would come back from everyone. It would not: these three do not have
        // the same languages, and the local engine is usually last in the list.
        let mut router = Router::new(chain(&[
            ProviderId::DEEPL,
            ProviderId::AZURE,
            ProviderId::LOCAL,
        ]));
        let executor = Scripted::new(vec![Err(ProviderFailure::Empty), Ok("привет".to_owned())]);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: None,
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| false,
        );

        match outcome {
            RouteOutcome::Translated { provider, .. } => {
                assert_eq!(provider.as_str(), ProviderId::AZURE);
            }
            other => panic!("expected the next service to answer, got {other:?}"),
        }
        assert_eq!(executor.seen.borrow().len(), 2);
    }

    #[test]
    fn a_setting_the_service_needs_and_has_not_got_takes_it_out_without_a_request() {
        // Azure's region is no longer one of these — a global resource has
        // none — so this exercises the rule with a provider this build does not
        // know, which is the other way a plan cannot be built.
        let mut router = Router::new(chain(&[
            "mystery-service",
            ProviderId::AZURE,
            ProviderId::LOCAL,
        ]));
        let executor = Scripted::new(vec![Ok("привет".to_owned())]);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: None,
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| false,
        );

        match outcome {
            RouteOutcome::Translated {
                provider, attempts, ..
            } => {
                assert_eq!(provider.as_str(), ProviderId::AZURE);
                assert!(
                    attempts.is_empty(),
                    "a row this build does not know is never a candidate: {attempts:?}"
                );
            }
            other => panic!("expected Azure to answer, got {other:?}"),
        }
        assert_eq!(
            executor.seen.borrow().len(),
            1,
            "only the service that could be addressed was asked"
        );
    }

    #[test]
    fn giving_up_waiting_stops_the_walk() {
        let mut router = Router::new(chain(&[ProviderId::DEEPL, ProviderId::LOCAL]));
        let executor = Scripted::new(vec![Ok("never asked".to_owned())]);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: None,
                target: "ru",
            },
            Instant::now(),
            &key,
            &executor,
            &|| true,
        );

        assert!(matches!(outcome, RouteOutcome::Cancelled { .. }));
        assert!(executor.seen.borrow().is_empty());
    }

    #[test]
    fn only_a_long_text_gives_a_provider_more_time() {
        struct Budgets(RefCell<Vec<Duration>>);
        impl RequestExecutor for Budgets {
            fn execute(
                &self,
                _: &RequestPlan,
                budget: Duration,
            ) -> Result<String, ProviderFailure> {
                self.0.borrow_mut().push(budget);
                Err(ProviderFailure::Timeout("fixture".into()))
            }
        }

        let budgets = |characters: usize, elapsed: Duration| {
            let executor = Budgets(RefCell::default());
            Router::new(chain(&[ProviderId::DEEPL, ProviderId::AZURE])).translate(
                Translation {
                    text: &"я".repeat(characters),
                    source: None,
                    target: "en",
                },
                Instant::now() - elapsed,
                &key,
                &executor,
                &|| false,
            );
            executor.0.into_inner()
        };

        let short = super::PER_PROVIDER_LIMIT;
        assert_eq!(budgets(10, Duration::ZERO), [short; 2]);
        assert_eq!(budgets(2_000, Duration::ZERO), [short; 2]);
        assert!(budgets(2_000, super::TOTAL_DEADLINE).is_empty());

        let long = Duration::from_secs(21);
        assert_eq!(budgets(32_000, Duration::ZERO), [long; 2]);
        assert_eq!(budgets(32_000, super::TOTAL_DEADLINE), [long; 2]);
        assert!(budgets(32_000, super::TOTAL_DEADLINE + Duration::from_secs(30)).is_empty());
        assert_eq!(
            super::extra_provider_time(usize::MAX),
            super::MAX_EXTRA_PROVIDER_TIME
        );
    }

    #[test]
    fn a_deadline_already_past_asks_nobody_and_falls_back_to_the_local_engine() {
        // The local engine is always in the list, even when the stored order
        // does not mention it, so a walk with no time left does not end in
        // nothing — it ends where it would have ended anyway, one step sooner.
        let mut router = Router::new(chain(&[ProviderId::DEEPL, ProviderId::AZURE]));
        let executor = Scripted::new(vec![Ok("too late".to_owned())]);
        let long_ago = Instant::now() - super::TOTAL_DEADLINE - Duration::from_secs(1);

        let outcome = router.translate(
            Translation {
                text: "hello",
                source: None,
                target: "ru",
            },
            long_ago,
            &key,
            &executor,
            &|| false,
        );

        match outcome {
            RouteOutcome::UseLocalEngine { attempts } => {
                assert!(
                    attempts
                        .iter()
                        .all(|attempt| matches!(attempt.outcome, AttemptOutcome::Skipped(_))),
                    "every service was skipped rather than asked: {attempts:?}"
                );
            }
            other => panic!("expected the walk to hand back to the local engine, got {other:?}"),
        }
        assert!(executor.seen.borrow().is_empty());
    }
}
