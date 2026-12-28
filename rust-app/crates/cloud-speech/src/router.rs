//! Walking the user's list until something transcribes the audio.
//!
//! The router owns the rule the whole feature exists for: use the row the user
//! put first, and move to the next one only when the one before it could not
//! do the work. The local engine is a row like any other, but it is not
//! executed here — the speech worker owns the model — so reaching it ends the
//! walk and hands the recording back.

use std::time::{Duration, Instant};

use crate::{
    allowance::Allowance,
    capability::{TranscriptionRequest, capabilities},
    chain::{Chain, Ledger},
    failure::ProviderFailure,
    provider::{ProviderEntry, ProviderId},
    request::{PlanError, RequestPlan, plan_request},
};

/// Performs a prepared request. Separated so the walk can be tested without a
/// network, and so the transport can be replaced without touching the rule.
pub trait RequestExecutor {
    /// `budget` bounds one request and never exceeds the remaining time for
    /// the whole recording.
    fn execute(&self, id: &ProviderId, plan: RequestPlan, budget: Duration) -> Answer;
}

/// What came back from a service: the words or the reason there are none, and
/// how many requests the service still takes, when it says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub result: Result<String, ProviderFailure>,
    pub allowance: Option<Allowance>,
}

impl From<Result<String, ProviderFailure>> for Answer {
    fn from(result: Result<String, ProviderFailure>) -> Self {
        Self {
            result,
            allowance: None,
        }
    }
}

/// Asked between providers so a cancelled dictation stops the walk instead of
/// working its way down a list nobody is waiting for.
pub trait CancelSignal {
    fn is_cancelled(&self) -> bool;
}

impl CancelSignal for () {
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// What became of one provider during the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Never asked: it cannot serve this recording at all.
    Skipped(&'static str),
    /// Asked, and it answered with a failure.
    Failed(ProviderFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub provider: ProviderId,
    pub outcome: AttemptOutcome,
}

impl Attempt {
    #[must_use]
    pub fn reason(&self) -> String {
        match &self.outcome {
            AttemptOutcome::Skipped(reason) => (*reason).to_owned(),
            AttemptOutcome::Failed(failure) => failure.to_string(),
        }
    }

    #[must_use]
    pub const fn failure(&self) -> Option<&ProviderFailure> {
        match &self.outcome {
            AttemptOutcome::Failed(failure) => Some(failure),
            AttemptOutcome::Skipped(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    /// A service returned text.
    Transcribed {
        provider: ProviderId,
        text: String,
        attempts: Vec<Attempt>,
    },
    /// The walk reached the local engine. The caller runs the model.
    UseLocalEngine { attempts: Vec<Attempt> },
    /// The dictation was cancelled while the walk was under way.
    Cancelled { attempts: Vec<Attempt> },
    /// Every service heard silence, and the local engine was not in the list.
    NoSpeech { attempts: Vec<Attempt> },
    /// Nothing in the list could do the work.
    Exhausted { attempts: Vec<Attempt> },
}

/// Shared network budget for a short dictation, regardless of provider count.
pub const TOTAL_DEADLINE: Duration = Duration::from_secs(25);
/// Upper bound for an individual provider on a short dictation.
pub const PER_PROVIDER_LIMIT: Duration = Duration::from_secs(12);
const SHORT_AUDIO_MS: u64 = 30_000;
const MAX_EXTRA_PROVIDER_TIME: Duration = Duration::from_secs(27);

fn extra_provider_time(audio_duration_ms: u64) -> Duration {
    // Allow 100 ms per extra second of audio for upload and processing.
    let extra_ms = audio_duration_ms.saturating_sub(SHORT_AUDIO_MS) / 10;
    Duration::from_millis(extra_ms).min(MAX_EXTRA_PROVIDER_TIME)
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

    pub fn ledger_mut(&mut self) -> &mut Ledger {
        &mut self.ledger
    }

    /// Walks the list for one recording.
    ///
    /// `secret_for` hands over the key for a provider; the router keeps no
    /// copy. A provider with no key is skipped before a request is built, so a
    /// missing key never becomes a failed request against someone's quota.
    pub fn transcribe(
        &mut self,
        wav: &[u8],
        request: &TranscriptionRequest,
        started: Instant,
        secret_for: &impl Fn(&ProviderId) -> Option<String>,
        executor: &impl RequestExecutor,
        cancel: &impl CancelSignal,
    ) -> RouteOutcome {
        let candidates = self.chain.candidates(&self.ledger, started, |id| {
            !id.needs_credential() || secret_for(id).is_some()
        });
        let mut attempts = Vec::new();
        let extra = extra_provider_time(request.audio_duration_ms);
        let per_provider_limit = PER_PROVIDER_LIMIT + extra;
        // Keep room for a second full attempt while bounding the whole walk.
        let deadline = started + TOTAL_DEADLINE + extra * 2;
        let mut network_budget_exhausted = false;

        for id in candidates {
            if cancel.is_cancelled() {
                return RouteOutcome::Cancelled { attempts };
            }
            if id.is_local() {
                return RouteOutcome::UseLocalEngine { attempts };
            }
            if network_budget_exhausted {
                attempts.push(Attempt {
                    provider: id,
                    outcome: AttemptOutcome::Skipped("no time left for another service"),
                });
                continue;
            }
            if let Some(refusal) = capabilities(&id).refusal(request) {
                // Not a fault of the service and not worth remembering: the
                // next recording may well be one it can take.
                attempts.push(Attempt {
                    provider: id,
                    outcome: AttemptOutcome::Skipped(refusal),
                });
                continue;
            }
            let Some(entry) = self.entry(&id) else {
                continue;
            };
            let Some(secret) = secret_for(&id) else {
                continue;
            };
            let plan = match plan_request(&entry, &secret, wav.to_vec(), request) {
                Ok(plan) => plan,
                Err(PlanError::MissingSetting(setting)) => {
                    attempts.push(Attempt {
                        provider: id,
                        outcome: AttemptOutcome::Skipped(setting_missing(setting)),
                    });
                    continue;
                }
                Err(PlanError::InsecureEndpoint) => {
                    attempts.push(Attempt {
                        provider: id,
                        outcome: AttemptOutcome::Skipped(
                            "the endpoint is not HTTPS, so the key and audio would travel in the clear",
                        ),
                    });
                    continue;
                }
                Err(PlanError::Unsupported) => continue,
            };

            let Some(budget) =
                deadline
                    .checked_duration_since(Instant::now())
                    .filter(|remaining| {
                        // Below this there is no point starting: the request would be
                        // cut off mid-flight and the time spent buys nothing.
                        *remaining >= MINIMUM_BUDGET
                    })
            else {
                attempts.push(Attempt {
                    provider: id,
                    outcome: AttemptOutcome::Skipped("no time left for another service"),
                });
                network_budget_exhausted = true;
                continue;
            };

            let answer = executor.execute(&id, plan, budget.min(per_provider_limit));
            if let Some(allowance) = answer.allowance {
                self.ledger.record_allowance(&id, allowance, Instant::now());
            }
            match answer.result {
                Ok(text) => {
                    self.ledger.record_success(&id);
                    return RouteOutcome::Transcribed {
                        provider: id,
                        text,
                        attempts,
                    };
                }
                Err(failure) => {
                    // A cancelled dictation often surfaces as a transport
                    // failure; it must not be held against the provider.
                    if cancel.is_cancelled() {
                        return RouteOutcome::Cancelled { attempts };
                    }
                    self.ledger.record_failure(&id, &failure, Instant::now());
                    let heard_silence = matches!(failure, ProviderFailure::NoSpeech);
                    let should_continue = failure.should_fail_over();
                    attempts.push(Attempt {
                        provider: id,
                        outcome: AttemptOutcome::Failed(failure),
                    });
                    if heard_silence {
                        return RouteOutcome::NoSpeech { attempts };
                    }
                    if !should_continue {
                        break;
                    }
                }
            }
        }

        RouteOutcome::Exhausted { attempts }
    }

    fn entry(&self, id: &ProviderId) -> Option<ProviderEntry> {
        self.chain
            .entries()
            .iter()
            .find(|entry| &entry.id == id)
            .cloned()
    }
}

/// Below this a request is not worth starting.
const MINIMUM_BUDGET: Duration = Duration::from_secs(2);

const fn setting_missing(setting: &'static str) -> &'static str {
    match setting.as_bytes() {
        b"endpoint" => "no endpoint is set",
        b"account" => "no account is set",
        b"region" => "no region is set",
        b"language" => "the language is unknown",
        _ => "a required setting is missing",
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        time::{Duration, Instant},
    };

    use super::{Answer, AttemptOutcome, RequestExecutor, RouteOutcome, Router, TOTAL_DEADLINE};
    use crate::{
        audio::upload_duration_ms,
        capability::{LanguageHint, TranscriptionRequest},
        chain::Chain,
        failure::ProviderFailure,
        provider::{ProviderEntry, ProviderId},
        request::RequestPlan,
    };

    fn request() -> TranscriptionRequest {
        TranscriptionRequest {
            audio_duration_ms: 4_000,
            upload_bytes: 128_000,
            translate_to_english: false,
            language: LanguageHint::new("ru-RU"),
            vocabulary: None,
        }
    }

    /// Answers each provider with a prepared result and records who was asked.
    struct ScriptedExecutor {
        answers: Vec<(String, Result<String, ProviderFailure>)>,
        asked: RefCell<Vec<(String, Duration)>>,
    }

    impl ScriptedExecutor {
        fn new(answers: &[(&str, Result<&str, ProviderFailure>)]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|(id, result)| {
                        (
                            (*id).to_owned(),
                            result.clone().map(std::borrow::ToOwned::to_owned),
                        )
                    })
                    .collect(),
                asked: RefCell::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<String> {
            self.asked
                .borrow()
                .iter()
                .map(|(id, _)| id.clone())
                .collect()
        }

        fn budgets(&self) -> Vec<Duration> {
            self.asked
                .borrow()
                .iter()
                .map(|(_, budget)| *budget)
                .collect()
        }
    }

    impl RequestExecutor for ScriptedExecutor {
        fn execute(&self, id: &ProviderId, _: RequestPlan, budget: Duration) -> Answer {
            self.asked.borrow_mut().push((id.to_string(), budget));
            self.answers
                .iter()
                .find(|(candidate, _)| candidate == id.as_str())
                .map(|(_, result)| result.clone())
                .unwrap_or_else(|| Err(ProviderFailure::Unavailable("not scripted".to_owned())))
                .into()
        }
    }

    fn router_of(ids: &[(&str, bool)]) -> Router {
        let mut router = Router::new(Chain::new(
            ids.iter()
                .map(|(id, enabled)| {
                    let mut entry = ProviderEntry::new(id, *enabled);
                    // Fill the settings the adapters demand so the walk, not a
                    // missing field, is what these tests exercise.
                    entry.account = Some("account-or-region".to_owned());
                    entry.endpoint = Some("https://example.test/v1".to_owned());
                    entry
                })
                .collect(),
        ));
        router.ledger_mut().record_success(&ProviderId::local());
        router
    }

    fn every_key(_: &ProviderId) -> Option<String> {
        Some("key".to_owned())
    }

    #[test]
    fn the_provider_gets_extra_time_only_for_longer_recordings() {
        let mut router = router_of(&[(ProviderId::GROQ, true)]);
        let executor = ScriptedExecutor::new(&[(ProviderId::GROQ, Ok("result"))]);

        for duration_ms in [4_000, 30_000, 60_000, 300_000, u64::MAX] {
            let recording = TranscriptionRequest {
                audio_duration_ms: duration_ms,
                ..request()
            };
            router.transcribe(
                b"wav",
                &recording,
                Instant::now(),
                &every_key,
                &executor,
                &(),
            );
        }

        assert_eq!(
            executor.budgets(),
            [12, 12, 15, 39, 39].map(Duration::from_secs)
        );
    }

    #[test]
    fn a_long_recording_uses_only_the_time_left_in_its_shared_budget() {
        let mut router = router_of(&[(ProviderId::GROQ, true)]);
        let executor = ScriptedExecutor::new(&[(ProviderId::GROQ, Ok("result"))]);
        let recording = TranscriptionRequest {
            audio_duration_ms: 300_000,
            upload_bytes: 9_600_044,
            ..request()
        };
        let started = Instant::now() - Duration::from_secs(50);

        let outcome = router.transcribe(b"wav", &recording, started, &every_key, &executor, &());

        assert!(matches!(outcome, RouteOutcome::Transcribed { .. }));
        let budgets = executor.budgets();
        assert_eq!(budgets.len(), 1);
        let remaining =
            (started + Duration::from_secs(79)).saturating_duration_since(Instant::now());
        assert!((remaining..=Duration::from_secs(29)).contains(&budgets[0]));
    }

    #[test]
    fn an_expired_long_recording_budget_still_allows_local_transcription() {
        let mut router = router_of(&[(ProviderId::GROQ, true), (ProviderId::LOCAL, true)]);
        let executor = ScriptedExecutor::new(&[]);
        let recording = TranscriptionRequest {
            audio_duration_ms: 300_000,
            upload_bytes: 9_600_044,
            ..request()
        };
        let started = Instant::now() - Duration::from_secs(79);

        let outcome = router.transcribe(b"wav", &recording, started, &every_key, &executor, &());

        assert!(matches!(outcome, RouteOutcome::UseLocalEngine { .. }));
        assert!(executor.asked().is_empty());
    }

    #[test]
    fn the_first_row_transcribes_and_nothing_else_is_asked() {
        let mut router = router_of(&[
            (ProviderId::CLOUDFLARE, true),
            (ProviderId::AZURE, true),
            (ProviderId::LOCAL, true),
        ]);
        let executor = ScriptedExecutor::new(&[(ProviderId::CLOUDFLARE, Ok("first result"))]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );

        assert!(matches!(
            outcome,
            RouteOutcome::Transcribed { ref text, .. } if text == "first result"
        ));
        assert_eq!(executor.asked(), [ProviderId::CLOUDFLARE]);
    }

    #[test]
    fn a_spent_allowance_moves_the_work_to_the_next_row() {
        let mut router = router_of(&[
            (ProviderId::CLOUDFLARE, true),
            (ProviderId::AZURE, true),
            (ProviderId::LOCAL, true),
        ]);
        let executor = ScriptedExecutor::new(&[
            (
                ProviderId::CLOUDFLARE,
                Err(ProviderFailure::QuotaExhausted { retry_after: None }),
            ),
            (ProviderId::AZURE, Ok("second result")),
        ]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );

        let RouteOutcome::Transcribed {
            provider,
            text,
            attempts,
        } = outcome
        else {
            panic!("Azure should have answered");
        };
        assert_eq!(provider.as_str(), ProviderId::AZURE);
        assert_eq!(text, "second result");
        assert_eq!(attempts.len(), 1, "the failure is reported, not hidden");
        assert_eq!(
            executor.asked(),
            [ProviderId::CLOUDFLARE, ProviderId::AZURE]
        );
    }

    #[test]
    fn the_exhausted_provider_is_skipped_on_the_next_recording() {
        let mut router = router_of(&[(ProviderId::CLOUDFLARE, true), (ProviderId::AZURE, true)]);
        let executor = ScriptedExecutor::new(&[
            (
                ProviderId::CLOUDFLARE,
                Err(ProviderFailure::QuotaExhausted { retry_after: None }),
            ),
            (ProviderId::AZURE, Ok("second result")),
        ]);
        let now = Instant::now();

        router.transcribe(b"wav", &request(), now, &every_key, &executor, &());
        router.transcribe(
            b"wav",
            &request(),
            now + Duration::from_secs(1),
            &every_key,
            &executor,
            &(),
        );

        assert_eq!(
            executor.asked(),
            [ProviderId::CLOUDFLARE, ProviderId::AZURE, ProviderId::AZURE],
            "the second recording does not retry the spent allowance"
        );
    }

    #[test]
    fn reaching_the_local_row_ends_the_walk_for_the_worker_to_finish() {
        let mut router = router_of(&[(ProviderId::GROQ, true), (ProviderId::LOCAL, true)]);
        let executor = ScriptedExecutor::new(&[(
            ProviderId::GROQ,
            Err(ProviderFailure::QuotaExhausted { retry_after: None }),
        )]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );

        let RouteOutcome::UseLocalEngine { attempts } = outcome else {
            panic!("the walk must hand back to the local engine");
        };
        assert_eq!(attempts.len(), 1);
    }

    #[test]
    fn a_rejection_still_reaches_the_local_engine_further_down_the_list() {
        let mut router = router_of(&[
            (ProviderId::GROQ, true),
            (ProviderId::AZURE, true),
            (ProviderId::LOCAL, true),
        ]);
        let executor = ScriptedExecutor::new(&[
            (
                ProviderId::GROQ,
                Err(ProviderFailure::Rejected("model not found".to_owned())),
            ),
            (
                ProviderId::AZURE,
                Err(ProviderFailure::Rejected("format not accepted".to_owned())),
            ),
        ]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );

        // Providers differ in what they accept, so a refusal is not a verdict
        // on the recording, and stranding it when the local engine is right
        // there would be the worse mistake.
        assert!(matches!(outcome, RouteOutcome::UseLocalEngine { .. }));
        assert_eq!(executor.asked(), [ProviderId::GROQ, ProviderId::AZURE]);
    }

    #[test]
    fn silence_ends_the_walk_because_every_service_would_hear_the_same() {
        let mut router = router_of(&[(ProviderId::GROQ, true), (ProviderId::AZURE, true)]);
        let executor = ScriptedExecutor::new(&[(ProviderId::GROQ, Err(ProviderFailure::NoSpeech))]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );

        assert!(matches!(outcome, RouteOutcome::NoSpeech { .. }));
        assert_eq!(executor.asked(), [ProviderId::GROQ]);
    }

    #[test]
    fn azure_accepts_sixty_seconds_and_skips_one_sample_over() {
        let mut router = router_of(&[
            (ProviderId::AZURE, true),
            (ProviderId::GROQ, true),
            (ProviderId::LOCAL, true),
        ]);
        let executor = ScriptedExecutor::new(&[
            (ProviderId::AZURE, Ok("one minute of audio")),
            (
                ProviderId::GROQ,
                Err(ProviderFailure::Rejected("model unavailable".to_owned())),
            ),
        ]);
        let at_limit = TranscriptionRequest {
            audio_duration_ms: upload_duration_ms(960_000),
            upload_bytes: 1_920_044,
            ..request()
        };
        let over_limit = TranscriptionRequest {
            audio_duration_ms: upload_duration_ms(960_001),
            upload_bytes: 1_920_046,
            ..request()
        };

        let outcome = router.transcribe(
            b"wav",
            &at_limit,
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );
        assert!(matches!(
            outcome,
            RouteOutcome::Transcribed { provider, attempts, .. }
                if provider.as_str() == ProviderId::AZURE && attempts.is_empty()
        ));

        let outcome = router.transcribe(
            b"wav",
            &over_limit,
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );
        let RouteOutcome::UseLocalEngine { attempts } = outcome else {
            panic!("the walk must reach the local engine");
        };
        assert_eq!(executor.asked(), [ProviderId::AZURE, ProviderId::GROQ]);
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].provider.as_str(), ProviderId::AZURE);
        assert_eq!(
            attempts[0].outcome,
            AttemptOutcome::Skipped("recording is longer than this service accepts")
        );
        assert_eq!(attempts[1].provider.as_str(), ProviderId::GROQ);
    }

    #[test]
    fn a_skipped_service_carries_no_penalty_into_the_next_recording() {
        let mut router = router_of(&[(ProviderId::AZURE, true), (ProviderId::GROQ, true)]);
        let executor = ScriptedExecutor::new(&[
            (ProviderId::AZURE, Ok("short one")),
            (ProviderId::GROQ, Ok("long one")),
        ]);
        let now = Instant::now();

        let long = TranscriptionRequest {
            audio_duration_ms: 120_000,
            ..request()
        };
        router.transcribe(b"wav", &long, now, &every_key, &executor, &());
        router.transcribe(b"wav", &request(), now, &every_key, &executor, &());

        assert_eq!(
            executor.asked(),
            [ProviderId::GROQ, ProviderId::AZURE],
            "a clip Azure can take goes to Azure again"
        );
    }

    #[test]
    fn a_cancelled_dictation_stops_the_walk() {
        struct AlwaysCancelled;
        impl super::CancelSignal for AlwaysCancelled {
            fn is_cancelled(&self) -> bool {
                true
            }
        }

        let mut router = router_of(&[(ProviderId::GROQ, true), (ProviderId::LOCAL, true)]);
        let executor = ScriptedExecutor::new(&[(ProviderId::GROQ, Ok("never used"))]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &every_key,
            &executor,
            &AlwaysCancelled,
        );

        assert!(matches!(outcome, RouteOutcome::Cancelled { .. }));
        assert!(executor.asked().is_empty());
    }

    #[test]
    fn the_walk_stops_asking_once_the_deadline_for_the_recording_has_passed() {
        let mut router = router_of(&[
            (ProviderId::GROQ, true),
            (ProviderId::AZURE, true),
            (ProviderId::CLOUDFLARE, true),
        ]);
        let executor = ScriptedExecutor::new(&[]);
        // Started long enough ago that no budget is left for anyone.
        let started = Instant::now() - TOTAL_DEADLINE;

        let outcome = router.transcribe(b"wav", &request(), started, &every_key, &executor, &());

        assert!(matches!(outcome, RouteOutcome::Exhausted { .. }));
        assert!(
            executor.asked().is_empty(),
            "a user already past the deadline is not served by asking one more service"
        );
    }

    #[test]
    fn an_exhausted_network_budget_still_reaches_a_later_local_fallback() {
        let mut router = router_of(&[
            (ProviderId::GROQ, true),
            (ProviderId::AZURE, true),
            (ProviderId::LOCAL, true),
        ]);
        let executor = ScriptedExecutor::new(&[]);
        let started = Instant::now() - TOTAL_DEADLINE;

        let outcome = router.transcribe(b"wav", &request(), started, &every_key, &executor, &());

        assert!(matches!(outcome, RouteOutcome::UseLocalEngine { .. }));
        assert!(executor.asked().is_empty());
    }

    #[test]
    fn a_provider_without_a_key_is_never_asked() {
        let mut router = router_of(&[(ProviderId::GROQ, true), (ProviderId::AZURE, true)]);
        let executor = ScriptedExecutor::new(&[(ProviderId::AZURE, Ok("answered"))]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &|id: &ProviderId| (id.as_str() == ProviderId::AZURE).then(|| "key".to_owned()),
            &executor,
            &(),
        );

        assert!(matches!(outcome, RouteOutcome::Transcribed { .. }));
        assert_eq!(executor.asked(), [ProviderId::AZURE]);
    }

    #[test]
    fn an_empty_or_fully_spent_list_reports_that_nothing_could_be_tried() {
        let mut router = router_of(&[(ProviderId::GROQ, false), (ProviderId::LOCAL, false)]);
        let executor = ScriptedExecutor::new(&[]);

        let outcome = router.transcribe(
            b"wav",
            &request(),
            Instant::now(),
            &every_key,
            &executor,
            &(),
        );

        assert_eq!(outcome, RouteOutcome::Exhausted { attempts: vec![] });
        assert!(executor.asked().is_empty());
    }

    #[test]
    fn a_success_clears_an_earlier_failure_so_the_row_returns_to_the_front() {
        let mut router = router_of(&[(ProviderId::GROQ, true), (ProviderId::AZURE, true)]);
        let now = Instant::now();

        let failing = ScriptedExecutor::new(&[
            (
                ProviderId::GROQ,
                Err(ProviderFailure::Unavailable("timeout".to_owned())),
            ),
            (ProviderId::AZURE, Ok("second")),
        ]);
        router.transcribe(b"wav", &request(), now, &every_key, &failing, &());

        let recovered = ScriptedExecutor::new(&[(ProviderId::GROQ, Ok("first again"))]);
        let outcome = router.transcribe(
            b"wav",
            &request(),
            now + Duration::from_secs(60),
            &every_key,
            &recovered,
            &(),
        );

        assert!(matches!(
            outcome,
            RouteOutcome::Transcribed { ref provider, .. } if provider.as_str() == ProviderId::GROQ
        ));
    }
}
