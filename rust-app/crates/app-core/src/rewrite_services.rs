//! The services that can rewrite text, as Settings and the worker both see them.

use std::time::Duration;

use rust_protocol::RewriteProviderEntry;
use url::{Host, Url};

pub const LOCAL: &str = "local";
pub const OPENAI: &str = "openai";
pub const ANTHROPIC: &str = "anthropic";
pub const GEMINI: &str = "gemini";
pub const CUSTOM: &str = "custom";

/// The order of a list that nobody has arranged. The local model comes last, so
/// a service that is switched on is asked first and the model stays in reserve.
const ORDER: [&str; 5] = [OPENAI, ANTHROPIC, GEMINI, CUSTOM, LOCAL];

/// The model of a service when the user chose none. Empty when the service has
/// no obvious one.
#[must_use]
pub fn default_model(id: &str) -> &'static str {
    match id {
        OPENAI => "gpt-6.2-sol",
        ANTHROPIC => "claude-opus-5-6",
        GEMINI => "gemini-flash-latest",
        _ => "",
    }
}

#[must_use]
pub fn model_of(entry: &RewriteProviderEntry) -> &str {
    entry
        .model
        .as_deref()
        .unwrap_or_else(|| default_model(&entry.id))
}

/// The stored list without repeats and with every service of this version. A
/// service the list has never seen is added at the end, switched off.
#[must_use]
pub fn complete_chain(stored: &[RewriteProviderEntry]) -> Vec<RewriteProviderEntry> {
    let mut chain: Vec<RewriteProviderEntry> = Vec::new();
    for entry in stored {
        if !chain.iter().any(|known| known.id == entry.id) {
            chain.push(entry.clone());
        }
    }
    for id in ORDER {
        if !chain.iter().any(|known| known.id == id) {
            chain.push(RewriteProviderEntry {
                id: id.to_owned(),
                enabled: stored.is_empty() && id == LOCAL,
                model: None,
                endpoint: None,
            });
        }
    }
    chain
}

/// Whether the row can be asked only with a key. A program on this computer,
/// such as Ollama, usually wants none.
#[must_use]
pub fn needs_key(entry: &RewriteProviderEntry) -> bool {
    entry.id != LOCAL
        && !(entry.id == CUSTOM && entry.endpoint.as_deref().is_some_and(is_this_computer))
}

/// Whether a request can be made for this row at all.
#[must_use]
pub fn is_usable(entry: &RewriteProviderEntry, has_key: impl Fn(&str) -> bool) -> bool {
    entry.enabled
        && ORDER.contains(&entry.id.as_str())
        && (!needs_key(entry) || has_key(&entry.id))
        && (entry.id == LOCAL
            || (!model_of(entry).is_empty() && (entry.id != CUSTOM || entry.endpoint.is_some())))
}

const SHORT_TEXT_CHARACTERS: usize = 2_000;
const EXTRA_MS_PER_CHARACTER: u64 = 5;

/// What a long text gets on top of the time for a short one.
#[must_use]
pub fn extra_time(characters: usize) -> Duration {
    Duration::from_millis(
        characters.saturating_sub(SHORT_TEXT_CHARACTERS) as u64 * EXTRA_MS_PER_CHARACTER,
    )
}

/// All services together. The local model has its own time after them.
#[must_use]
pub fn services_limit(characters: usize) -> Duration {
    Duration::from_secs(90) + extra_time(characters)
}

/// How long a finished walk over the services waits for the local model, which
/// a download can hold for much longer.
pub const LOCAL_MODEL_WAIT: Duration = Duration::from_secs(20);

/// The row that is asked first.
#[must_use]
pub fn first_usable(
    chain: &[RewriteProviderEntry],
    has_key: impl Fn(&str) -> bool,
) -> Option<usize> {
    chain.iter().position(|entry| is_usable(entry, &has_key))
}

/// The base address of an OpenAI-compatible service, or `None` when the text
/// is not an address that may carry a key. Plain HTTP is only for a program on
/// this computer.
#[must_use]
pub fn service_address(typed: &str) -> Option<String> {
    let address = Url::parse(typed.trim()).ok()?;
    let secure =
        address.scheme() == "https" || (address.scheme() == "http" && is_loopback(&address));
    if !secure
        || address.host().is_none()
        || !address.username().is_empty()
        || address.password().is_some()
        || address.query().is_some()
        || address.fragment().is_some()
    {
        return None;
    }
    let address = address.as_str().trim_end_matches('/');
    let address = address.strip_suffix("/chat/completions").unwrap_or(address);
    // Without a path the address names only the server.
    let only_server = address
        .split_once("://")
        .is_some_and(|(_, rest)| !rest.contains('/'));
    Some(if only_server {
        format!("{address}/v1")
    } else {
        address.to_owned()
    })
}

/// Whether the address leads to a program on this computer.
#[must_use]
pub fn is_this_computer(address: &str) -> bool {
    Url::parse(address).is_ok_and(|address| is_loopback(&address))
}

/// The server of an address, as the interface names it.
#[must_use]
pub fn server_name(address: &str) -> Option<String> {
    Url::parse(address)
        .ok()
        .and_then(|address| address.host_str().map(str::to_owned))
}

fn is_loopback(address: &Url) -> bool {
    match address.host() {
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, enabled: bool) -> RewriteProviderEntry {
        RewriteProviderEntry {
            id: id.to_owned(),
            enabled,
            model: None,
            endpoint: None,
        }
    }

    #[test]
    fn nothing_leaves_the_computer_until_a_service_is_switched_on() {
        let chain = complete_chain(&[]);
        assert_eq!(chain.iter().filter(|entry| entry.enabled).count(), 1);
        let first = first_usable(&chain, |_| true).unwrap();
        assert_eq!(chain[first].id, LOCAL);
    }

    #[test]
    fn a_stored_list_keeps_its_order_and_gets_the_missing_services() {
        let chain = complete_chain(&[
            entry(GEMINI, true),
            entry(LOCAL, false),
            entry(GEMINI, false),
            entry("later", true),
        ]);
        let ids: Vec<_> = chain.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, [GEMINI, LOCAL, "later", OPENAI, ANTHROPIC, CUSTOM]);
        assert!(chain[0].enabled);
        assert!(chain[3..].iter().all(|entry| !entry.enabled));
        // A service of another version is kept and never asked.
        assert!(!is_usable(&chain[2], |_| true));
    }

    #[test]
    fn a_service_needs_a_key_and_an_own_server_also_an_address_and_a_model() {
        assert!(is_usable(&entry(OPENAI, true), |_| true));
        assert!(!is_usable(&entry(OPENAI, true), |_| false));
        assert!(!is_usable(&entry(OPENAI, false), |_| true));
        let mut custom = entry(CUSTOM, true);
        assert!(!is_usable(&custom, |_| true));
        custom.endpoint = Some("https://example.com/v1".to_owned());
        assert!(!is_usable(&custom, |_| true));
        custom.model = Some("model".to_owned());
        assert!(is_usable(&custom, |_| true));
    }

    #[test]
    fn a_key_never_goes_to_an_unprotected_address() {
        for (typed, expected) in [
            (
                " https://openrouter.ai/api/v1/ ",
                Some("https://openrouter.ai/api/v1"),
            ),
            (
                "https://openrouter.ai/api/v1/chat/completions",
                Some("https://openrouter.ai/api/v1"),
            ),
            ("https://example.com", Some("https://example.com/v1")),
            ("http://localhost:11434", Some("http://localhost:11434/v1")),
            ("http://127.0.0.1:1234/v1", Some("http://127.0.0.1:1234/v1")),
            ("http://[::1]:1234/v1", Some("http://[::1]:1234/v1")),
            ("http://example.com/v1", None),
            ("http://localhost.example.com/v1", None),
            ("https://user:secret@example.com/v1", None),
            ("https://example.com/v1?key=secret", None),
            ("ftp://example.com", None),
            ("openrouter.ai", None),
            ("", None),
        ] {
            assert_eq!(service_address(typed).as_deref(), expected, "{typed}");
        }
        assert!(is_this_computer("http://localhost:11434/v1"));
        assert!(!is_this_computer("https://openrouter.ai/api/v1"));
        assert_eq!(
            server_name("https://openrouter.ai/api/v1").as_deref(),
            Some("openrouter.ai")
        );
    }
}
