//! Says in the user's words why a speech service refused a dictation, and
//! warns before the requests of the day are used up.
//!
//! The worker reports a kind, a time and a number. The words belong here: its
//! own sentences are English and meant for the log.

use std::{collections::HashMap, time::Duration};

use rust_protocol::{
    TranscriptionProviderStatus, TranslationAttemptReport, TranslationFailureKind,
};

use crate::{
    localization::{UiLocale, UiText, render, text},
    settings_projection::provider_display_name_localized,
};

/// Two sentences fit into the notice. The Providers page names the others.
const NAMED_SERVICES: usize = 2;

/// Why the services gave no text. `None` when the worker named none of them.
pub(crate) fn dictation_reason(
    locale: UiLocale,
    attempts: &[TranslationAttemptReport],
) -> Option<String> {
    let sentences: Vec<String> = attempts
        .iter()
        .take(NAMED_SERVICES)
        .map(|attempt| refusal(locale, attempt))
        .collect();
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

fn refusal(locale: UiLocale, attempt: &TranslationAttemptReport) -> String {
    let provider = provider_display_name_localized(&attempt.provider_id, locale);
    let message = match attempt.kind {
        TranslationFailureKind::QuotaExhausted | TranslationFailureKind::RateLimited => {
            match attempt.retry_after_ms.map(Duration::from_millis) {
                Some(wait) if wait < SHORT_WAIT => {
                    return render(
                        locale,
                        UiText::DictationProviderWait,
                        &[
                            ("provider", &provider),
                            ("seconds", &wait.as_secs().max(1).to_string()),
                        ],
                    );
                }
                Some(wait) => {
                    if let Some(time) = clock_after(wait) {
                        return render(
                            locale,
                            UiText::DictationProviderLimitUntil,
                            &[("provider", &provider), ("time", &time)],
                        );
                    }
                }
                None => {}
            }
            if attempt.kind == TranslationFailureKind::QuotaExhausted {
                UiText::TranslationProviderQuota
            } else {
                UiText::TranslationProviderRateLimited
            }
        }
        TranslationFailureKind::Credential => UiText::TranslationProviderCredential,
        TranslationFailureKind::Misconfigured => UiText::TranslationProviderMisconfigured,
        TranslationFailureKind::Timeout => UiText::TranslationProviderTimeout,
        TranslationFailureKind::Unavailable => UiText::TranslationProviderUnavailable,
        _ => UiText::DictationProviderRefused,
    };
    render(locale, message, &[("provider", &provider)])
}

/// Below this a clock time would be over before it is read.
const SHORT_WAIT: Duration = Duration::from_secs(60);
/// From here on a time without a date could mean today or tomorrow.
const NAMELESS_DAY: Duration = Duration::from_secs(23 * 60 * 60);

/// The local time after `wait`, rounded up: a time that is shown too early
/// would send the user into the next refusal.
fn clock_after(wait: Duration) -> Option<String> {
    (wait < NAMELESS_DAY)
        .then(|| rust_platform_windows::local_time_after(wait + Duration::from_secs(59)))
        .flatten()
}

/// Whether the service rests because its limit is used up, not for a moment.
pub(crate) fn limit_is_used_up(status: &TranscriptionProviderStatus) -> bool {
    match status.failure {
        Some(TranslationFailureKind::QuotaExhausted) => true,
        Some(TranslationFailureKind::RateLimited) => status
            .retry_after_ms
            .is_some_and(|wait| Duration::from_millis(wait) >= SHORT_WAIT),
        _ => false,
    }
}

/// What a row of the Providers page says about the requests of its service.
pub(crate) fn row_note(locale: UiLocale, status: &TranscriptionProviderStatus) -> Option<String> {
    if limit_is_used_up(status) {
        let time = clock_after(Duration::from_millis(status.retry_after_ms?))?;
        return Some(render(
            locale,
            UiText::ProviderTakesAgainAt,
            &[("time", &time)],
        ));
    }
    let allowance = status.allowance?;
    Some(render(
        locale,
        UiText::ProviderRequestsLeft,
        &[
            ("remaining", &allowance.remaining.to_string()),
            ("limit", &allowance.limit.to_string()),
        ],
    ))
}

/// How close a service is to its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Low,
    Spent,
}

/// Notices when few requests are left, once per approach to the limit.
#[derive(Debug, Default)]
pub(crate) struct AllowanceWatch {
    announced: HashMap<String, Level>,
}

/// A service that soon refuses dictations, or does so from now on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunningOut {
    pub(crate) provider_id: String,
    pub(crate) remaining: u64,
    pub(crate) limit: u64,
    pub(crate) next_request: Option<Duration>,
}

/// The last tenth of the allowance, but never more than this many requests:
/// a tenth of a large allowance is still plenty.
const FEW_REQUESTS: u64 = 20;

impl AllowanceWatch {
    pub(crate) fn observe(
        &mut self,
        statuses: &[TranscriptionProviderStatus],
    ) -> Option<RunningOut> {
        let mut found = None;
        for status in statuses.iter().filter(|status| status.enabled) {
            let Some(allowance) = status.allowance else {
                self.announced.remove(&status.id);
                continue;
            };
            let few = (allowance.limit / 10).clamp(1, FEW_REQUESTS);
            if allowance.remaining > few * 2 {
                self.announced.remove(&status.id);
                continue;
            }
            let level = match allowance.remaining {
                0 => Level::Spent,
                remaining if remaining <= few => Level::Low,
                _ => continue,
            };
            if self
                .announced
                .get(&status.id)
                .is_some_and(|announced| *announced >= level)
            {
                continue;
            }
            self.announced.insert(status.id.clone(), level);
            // A refused dictation has its own notice with the same news.
            if status.failure.is_none() && found.is_none() {
                found = Some(RunningOut {
                    provider_id: status.id.clone(),
                    remaining: allowance.remaining,
                    limit: allowance.limit,
                    next_request: allowance.next_request_ms.map(Duration::from_millis),
                });
            }
        }
        found
    }

    /// The warning was not shown, so the next dictation may bring it again.
    pub(crate) fn not_shown(&mut self, provider_id: &str) {
        self.announced.remove(provider_id);
    }
}

impl RunningOut {
    /// Heading and text of the warning. `next` is the service that takes over.
    pub(crate) fn message(&self, locale: UiLocale, next: Option<&str>) -> (String, String) {
        let provider = provider_display_name_localized(&self.provider_id, locale);
        let heading = render(
            locale,
            if self.remaining == 0 {
                UiText::NoRequestsLeft
            } else {
                UiText::FewRequestsLeft
            },
            &[("provider", &provider)],
        );
        let last = (self.remaining == 0)
            .then(|| self.next_request.and_then(clock_after))
            .flatten();
        let next_name = next.unwrap_or_default();
        let body = match last {
            Some(time) => render(
                locale,
                if next.is_some() {
                    UiText::LastRequestThenNext
                } else {
                    UiText::LastRequestThenStops
                },
                &[("time", &time), ("next", next_name)],
            ),
            None => render(
                locale,
                if next.is_some() {
                    UiText::RequestsLeftThenNext
                } else {
                    UiText::RequestsLeftThenStops
                },
                &[
                    ("remaining", &self.remaining.to_string()),
                    ("limit", &self.limit.to_string()),
                    ("next", next_name),
                ],
            ),
        };
        (heading, body)
    }
}

/// The state column of a service whose limit is used up.
pub(crate) fn used_up_label(locale: UiLocale) -> &'static str {
    text(locale, UiText::ProviderLimitUsedUp)
}

#[cfg(test)]
mod tests {
    use rust_protocol::{
        RequestAllowance, TranscriptionProviderStatus, TranslationAttemptReport,
        TranslationFailureKind,
    };

    use super::{AllowanceWatch, dictation_reason, limit_is_used_up, row_note};
    use crate::localization::UiLocale;

    fn refused(
        provider_id: &str,
        kind: TranslationFailureKind,
        retry_after_ms: Option<u64>,
    ) -> TranslationAttemptReport {
        TranslationAttemptReport {
            provider_id: provider_id.to_owned(),
            kind,
            retry_after_ms,
            detail: "org_secret said no".to_owned(),
        }
    }

    fn groq(remaining: u64, limit: u64) -> TranscriptionProviderStatus {
        TranscriptionProviderStatus {
            id: "groq".to_owned(),
            position: 0,
            enabled: true,
            available: true,
            detail: String::new(),
            has_credential: true,
            credential_hint: None,
            failure: None,
            retry_after_ms: None,
            allowance: Some(RequestAllowance {
                remaining,
                limit,
                next_request_ms: Some(864_000),
            }),
        }
    }

    #[test]
    fn the_reason_names_the_service_and_the_time() {
        let reason = dictation_reason(
            UiLocale::English,
            &[refused(
                "groq",
                TranslationFailureKind::QuotaExhausted,
                Some(864_000),
            )],
        )
        .unwrap();

        assert!(
            reason.starts_with("Groq: the limit of your account is used up until about "),
            "{reason}"
        );
        assert!(
            reason.chars().filter(char::is_ascii_digit).count() >= 3,
            "{reason}"
        );
        assert!(!reason.contains("org_secret"), "{reason}");
    }

    #[test]
    fn a_wait_of_seconds_is_said_in_seconds() {
        let reason = |retry| {
            dictation_reason(
                UiLocale::English,
                &[refused("groq", TranslationFailureKind::RateLimited, retry)],
            )
            .unwrap()
        };

        assert_eq!(reason(Some(6_000)), "Groq asks to wait 6 s.");
        assert_eq!(reason(None), "Groq is temporarily rate limited.");
        // A day has no clock time of its own.
        assert_eq!(
            reason(Some(26 * 3_600_000)),
            "Groq is temporarily rate limited."
        );
    }

    #[test]
    fn at_most_two_services_are_named() {
        let reason = dictation_reason(
            UiLocale::English,
            &[
                refused("groq", TranslationFailureKind::Unavailable, None),
                refused("deepgram", TranslationFailureKind::Rejected, None),
                refused("cloudflare", TranslationFailureKind::Unavailable, None),
            ],
        )
        .unwrap();

        assert_eq!(
            reason,
            "Groq is unavailable. Deepgram did not take this recording."
        );
        assert_eq!(dictation_reason(UiLocale::English, &[]), None);
    }

    #[test]
    fn a_row_says_what_is_left_or_when_it_comes_back() {
        assert_eq!(
            row_note(UiLocale::English, &groq(57, 100)).unwrap(),
            "Requests left: 57 of 100"
        );
        let mut resting = groq(0, 100);
        resting.failure = Some(TranslationFailureKind::RateLimited);
        resting.retry_after_ms = Some(864_000);
        assert!(limit_is_used_up(&resting));
        assert!(
            row_note(UiLocale::English, &resting)
                .unwrap()
                .starts_with("Takes dictations again at about ")
        );
        resting.retry_after_ms = Some(5_000);
        assert!(!limit_is_used_up(&resting));
    }

    #[test]
    fn a_warning_comes_once_when_few_are_left_and_once_at_the_end() {
        let mut watch = AllowanceWatch::default();
        let mut warned = |remaining| watch.observe(&[groq(remaining, 100)]).is_some();

        assert!(!warned(50));
        assert!(!warned(11));
        assert!(warned(10));
        assert!(!warned(9));
        // One comes back, one is used: that is not a new approach.
        assert!(!warned(10));
        assert!(warned(0));
        assert!(!warned(1));
        assert!(!warned(0));
        // The allowance recovered over night.
        assert!(!warned(90));
        assert!(warned(10));
    }

    #[test]
    fn a_large_allowance_does_not_warn_early() {
        let mut watch = AllowanceWatch::default();

        assert_eq!(watch.observe(&[groq(150, 2_000)]), None);
        assert!(watch.observe(&[groq(20, 2_000)]).is_some());
    }

    #[test]
    fn a_refused_dictation_needs_no_second_notice() {
        let mut watch = AllowanceWatch::default();
        let mut status = groq(0, 100);
        status.failure = Some(TranslationFailureKind::QuotaExhausted);

        assert_eq!(watch.observe(&[status]), None);
        // The one request that came back was just used. The user knows.
        assert_eq!(watch.observe(&[groq(0, 100)]), None);
    }

    #[test]
    fn a_warning_that_was_not_shown_comes_again() {
        let mut watch = AllowanceWatch::default();
        assert!(watch.observe(&[groq(8, 100)]).is_some());

        watch.not_shown("groq");

        assert!(watch.observe(&[groq(7, 100)]).is_some());
    }

    #[test]
    fn a_service_that_is_switched_off_or_says_nothing_brings_no_warning() {
        let mut watch = AllowanceWatch::default();
        let mut off = groq(3, 100);
        off.enabled = false;
        let mut silent = groq(3, 100);
        silent.allowance = None;

        assert_eq!(watch.observe(&[off, silent]), None);
    }

    #[test]
    fn the_warning_says_what_happens_next() {
        let mut watch = AllowanceWatch::default();
        let low = watch.observe(&[groq(9, 100)]).unwrap();
        let (heading, body) = low.message(UiLocale::English, None);
        assert_eq!(heading, "Few requests to Groq left");
        assert!(body.starts_with("Requests left: 9 of 100. "), "{body}");
        assert!(body.contains("dictation stops"), "{body}");
        let (_, body) = low.message(UiLocale::English, Some("Deepgram"));
        assert!(body.ends_with("Next in the order: Deepgram."), "{body}");

        let last = watch.observe(&[groq(0, 100)]).unwrap();
        let (heading, body) = last.message(UiLocale::English, None);
        assert_eq!(heading, "No more requests to Groq");
        assert!(body.contains("possible at about "), "{body}");
        assert!(!body.contains('{'), "{body}");
    }
}
