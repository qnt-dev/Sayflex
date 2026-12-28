//! How many requests a service still accepts, in the service's own numbers.
//!
//! Nothing is counted here. A count of our own would miss a key used on two
//! computers and an allowance that the service changed overnight.

use std::time::Duration;

use crate::provider::ProviderId;

/// A daily allowance of requests as the service reported it.
///
/// It fills up gradually rather than at midnight: Groq answers with the time
/// until the whole allowance is back, and that time grows with each request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowance {
    pub remaining: u64,
    pub limit: u64,
    /// Until nothing of the allowance is missing any more.
    pub full_again_in: Duration,
}

impl Allowance {
    /// Reads the headers of a reply.
    ///
    /// Only Groq documents these numbers as requests per day. Other services
    /// send headers of the same names that count a single minute, and a warning
    /// about those would come with every other dictation.
    pub fn from_headers<'a>(
        id: &ProviderId,
        header: impl Fn(&'static str) -> Option<&'a str>,
    ) -> Option<Self> {
        if id.as_str() != ProviderId::GROQ {
            return None;
        }
        let number = |name| header(name)?.trim().parse::<u64>().ok();
        let limit = number("x-ratelimit-limit-requests").filter(|limit| *limit > 0)?;
        let remaining = number("x-ratelimit-remaining-requests")?.min(limit);
        let full_again_in = header("x-ratelimit-reset-requests")
            .and_then(parse_duration)
            .unwrap_or_default()
            .min(DAY);
        Some(Self {
            remaining,
            limit,
            full_again_in,
        })
    }

    /// The same allowance after `elapsed` without a request.
    #[must_use]
    pub fn after(self, elapsed: Duration) -> Self {
        let missing = self.limit - self.remaining;
        if missing == 0 || self.full_again_in.is_zero() {
            // Without a time to go by, the reported number is all there is.
            return self;
        }
        if elapsed >= self.full_again_in {
            return Self {
                remaining: self.limit,
                full_again_in: Duration::ZERO,
                ..self
            };
        }
        let back = u128::from(missing) * elapsed.as_millis() / self.full_again_in.as_millis();
        Self {
            // Less than what was missing, so it fits.
            remaining: self.remaining + u64::try_from(back).unwrap_or(missing),
            full_again_in: self.full_again_in - elapsed,
            ..self
        }
    }

    /// How long one request takes to come back.
    #[must_use]
    pub fn next_request_in(&self) -> Option<Duration> {
        let missing = u32::try_from(self.limit - self.remaining).ok()?;
        self.full_again_in
            .checked_div(missing)
            .filter(|wait| !wait.is_zero())
    }
}

const DAY: Duration = Duration::from_secs(60 * 60 * 24);

/// Reads durations such as `2m59.56s`, `14m24s`, `1h2m3s` and `120ms`.
fn parse_duration(value: &str) -> Option<Duration> {
    let mut rest = value.trim();
    let mut total = Duration::ZERO;
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let digits =
            rest.find(|character: char| !character.is_ascii_digit() && character != '.')?;
        let (number, tail) = rest.split_at(digits);
        let number = number.parse::<f64>().ok()?;
        let letters = tail
            .find(|character: char| !character.is_ascii_alphabetic())
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(letters);
        let seconds = match unit {
            "d" => 86_400.0,
            "h" => 3_600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 0.001,
            _ => return None,
        };
        total = total.checked_add(Duration::try_from_secs_f64(number * seconds).ok()?)?;
        rest = tail;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Allowance, parse_duration};
    use crate::provider::ProviderId;

    fn read(id: &str, headers: &[(&'static str, &'static str)]) -> Option<Allowance> {
        Allowance::from_headers(&ProviderId::new(id), |name| {
            headers
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, value)| *value)
        })
    }

    #[test]
    fn groq_says_how_many_requests_of_the_day_are_left() {
        let headers = [
            ("x-ratelimit-limit-requests", "100"),
            ("x-ratelimit-remaining-requests", "9"),
            ("x-ratelimit-reset-requests", "21h50m24s"),
        ];
        let allowance = read(ProviderId::GROQ, &headers).unwrap();

        assert_eq!((allowance.remaining, allowance.limit), (9, 100));
        assert_eq!(
            allowance.next_request_in(),
            Some(Duration::from_secs(864)),
            "a day divided by a hundred requests"
        );
        assert_eq!(
            read(ProviderId::CUSTOM, &headers),
            None,
            "the same header counts a minute elsewhere"
        );
        assert_eq!(read(ProviderId::GROQ, &headers[1..]), None);
    }

    #[test]
    fn requests_come_back_one_by_one() {
        let spent = Allowance {
            remaining: 0,
            limit: 100,
            full_again_in: Duration::from_secs(86_400),
        };

        assert_eq!(spent.after(Duration::from_secs(863)).remaining, 0);
        assert_eq!(spent.after(Duration::from_secs(864)).remaining, 1);
        assert_eq!(spent.after(Duration::from_secs(43_200)).remaining, 50);
        let full = spent.after(Duration::from_secs(90_000));
        assert_eq!(full.remaining, 100);
        assert_eq!(full.next_request_in(), None);
    }

    #[test]
    fn an_allowance_without_a_time_stays_as_reported() {
        let allowance = read(
            ProviderId::GROQ,
            &[
                ("x-ratelimit-limit-requests", "100"),
                ("x-ratelimit-remaining-requests", "250"),
                ("x-ratelimit-reset-requests", "tomorrow"),
            ],
        )
        .unwrap();

        assert_eq!(allowance.remaining, 100, "never more than the limit");
        assert_eq!(allowance.after(Duration::from_secs(60)), allowance);
    }

    #[test]
    fn durations_are_read_in_the_form_the_service_writes_them() {
        for (text, milliseconds) in [
            ("2m59.56s", 179_560),
            ("14m24s", 864_000),
            ("1h2m3s", 3_723_000),
            ("120ms", 120),
            ("0s", 0),
        ] {
            assert_eq!(
                parse_duration(text),
                Some(Duration::from_millis(milliseconds)),
                "{text}"
            );
        }
        for text in ["", "12", "soon", "1w", "1e400s", ".s"] {
            assert_eq!(parse_duration(text), None, "{text}");
        }
    }
}
