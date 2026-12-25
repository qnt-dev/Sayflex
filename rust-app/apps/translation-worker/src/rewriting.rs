//! The services that rewrite text, their keys, and the one request in flight.
//!
//! Kept apart from the translation services on purpose: other services, other
//! keys, and another decision of the user about what may leave the computer.

use std::{path::PathBuf, sync::Mutex, time::Duration};

use rust_app_core::{
    credentials::CredentialStore,
    rewrite_services::{CUSTOM, LOCAL, is_this_computer},
};
use rust_cloud_rewrite::{
    Attempt, Failure, Http, Outcome, Prompt, Route, Stopped, plan_models, read_models,
};
use rust_platform_windows::credentials::DpapiCipher;
use rust_protocol::{
    RewriteProviderEntry, RewriteProviderStatus, TranslationAttemptReport, TranslationFailureKind,
    TranslationFailureReport,
};
use rust_translation_engine::{TranslationInputTooLong, rewrite_from_answer, rewrite_messages};

use crate::recover_lock;

const MODEL_LIST_LIMIT: Duration = Duration::from_secs(20);

/// The name a key is stored under. The key of an own server belongs to its
/// address, so it cannot reach another one, whatever arrives in which order.
fn key_name(id: &str, endpoint: Option<&str>) -> String {
    match endpoint {
        Some(address) if id == CUSTOM => format!("{CUSTOM} {address}"),
        _ => id.to_owned(),
    }
}

pub struct RewriteServices {
    route: Route,
    credentials: CredentialStore<DpapiCipher>,
    /// `None` when no network client could be made. The local model still works.
    http: Option<Http>,
    /// Changes with every setting and key, so an old request cannot bring back
    /// what it learned about them.
    revision: u64,
}

impl RewriteServices {
    /// The keys have a file of their own.
    pub fn new(credentials_path: PathBuf) -> Self {
        Self {
            route: Route::default(),
            credentials: CredentialStore::open(credentials_path, DpapiCipher),
            http: Http::new().ok(),
            revision: 0,
        }
    }

    pub fn recovery_message(&mut self) -> Option<String> {
        self.credentials.take_recovery_message()
    }

    pub fn set_chain(&mut self, entries: &[RewriteProviderEntry]) {
        let before = self.own_address();
        self.route.set_chain(entries);
        self.revision += 1;
        // The user left that server, and Settings no longer shows its key.
        if before.is_some()
            && before != self.own_address()
            && let Err(error) = self
                .credentials
                .remove(&key_name(CUSTOM, before.as_deref()))
        {
            eprintln!("rewrite provider={CUSTOM} old_key=kept error={error}");
        }
    }

    fn own_address(&self) -> Option<String> {
        let entry = self.route.chain().iter().find(|entry| entry.id == CUSTOM)?;
        entry.endpoint.clone()
    }

    /// Stores the only key of a service, or removes it.
    pub fn set_credential(
        &mut self,
        id: &str,
        endpoint: Option<&str>,
        secret: Option<&str>,
    ) -> Result<(), String> {
        let name = key_name(id, endpoint);
        let mut result = secret.map_or(Ok(()), |secret| self.credentials.set(&name, secret));
        let others: Vec<String> = self
            .credentials
            .providers()
            .into_iter()
            .filter(|known| known.split(' ').next() == Some(id))
            .filter(|known| secret.is_none() || *known != name)
            .map(str::to_owned)
            .collect();
        for other in others {
            result = result.and_then(|()| self.credentials.remove(&other));
        }
        self.route.forget(id);
        self.revision += 1;
        result.map_err(|error| error.to_string())
    }

    pub fn statuses(&self) -> Vec<RewriteProviderStatus> {
        self.route
            .chain()
            .iter()
            .filter(|entry| entry.id != LOCAL)
            .map(|entry| (entry, key_name(&entry.id, entry.endpoint.as_deref())))
            .map(|(entry, key)| RewriteProviderStatus {
                id: entry.id.clone(),
                has_credential: self.credentials.has(&key),
                credential_hint: self.credentials.hint(&key),
                // Only what stays true until the user does something. A busy
                // service may be free again long before the next request.
                failure: self
                    .route
                    .failure(&entry.id)
                    .map(|failure| failure.kind.clone())
                    .filter(|kind| {
                        matches!(
                            kind,
                            TranslationFailureKind::Credential
                                | TranslationFailureKind::Misconfigured
                                | TranslationFailureKind::QuotaExhausted
                        )
                    }),
            })
            .collect()
    }

    /// The key for this address. Empty for a program on this computer that has
    /// none.
    fn key(&self, id: &str, endpoint: Option<&str>) -> Option<String> {
        let stored = self.credentials.secret(&key_name(id, endpoint));
        let without = id == CUSTOM && endpoint.is_some_and(is_this_computer);
        stored
            .map(str::to_owned)
            .or_else(|| without.then(String::new))
    }
}

/// Asks the services of the list for a rewrite. The lock is not held during a
/// request, so keys and settings can change meanwhile.
///
/// # Errors
/// The text is too long for one request.
pub fn rewrite(
    services: &Mutex<RewriteServices>,
    text: &str,
    is_current: &dyn Fn() -> bool,
) -> Result<Outcome, TranslationInputTooLong> {
    let (mut route, http, revision) = {
        let services = recover_lock(services);
        (
            services.route.clone(),
            services.http.clone(),
            services.revision,
        )
    };
    let messages = rewrite_messages(text)?;
    let outcome = route.rewrite(
        &Prompt {
            messages: &messages,
            characters: text.chars().count(),
            accept: &|answer| rewrite_from_answer(text, answer),
        },
        |asked| {
            // The user can switch a service off or remove its key while an
            // earlier one is asked.
            let services = recover_lock(services);
            services
                .route
                .chain()
                .iter()
                .find(|now| now.id == asked.id)
                .filter(|now| now.enabled && now.endpoint == asked.endpoint)
                .and_then(|now| services.key(&now.id, now.endpoint.as_deref()))
        },
        |plan, budget| match &http {
            Some(http) => http.send(plan, budget, &|| !is_current()),
            None => Err(Stopped::Failed(no_client())),
        },
    );
    let mut services = recover_lock(services);
    if services.revision == revision {
        services.route.adopt_failures(route);
    }
    drop(services);
    if let Outcome::Rewritten { attempts, .. }
    | Outcome::UseLocal { attempts }
    | Outcome::Exhausted { attempts } = &outcome
    {
        for Attempt {
            provider_id,
            failure,
        } in attempts
        {
            eprintln!(
                "rewrite provider={provider_id} result=not_used kind={:?} detail={}",
                failure.kind, failure.detail
            );
        }
    }
    Ok(outcome)
}

/// The models that the key can use, or `None` when nobody waits any more. The
/// answer also says whether the service takes the stored key.
pub fn list_models(
    services: &Mutex<RewriteServices>,
    id: &str,
    endpoint: Option<&str>,
    typed_key: Option<String>,
    is_current: &dyn Fn() -> bool,
) -> Option<Result<Vec<String>, TranslationFailureKind>> {
    let stored_key = typed_key.is_none();
    let (http, key, revision) = {
        let services = recover_lock(services);
        (
            services.http.clone(),
            typed_key.or_else(|| services.key(id, endpoint)),
            services.revision,
        )
    };
    let answer = key
        .ok_or_else(|| {
            Stopped::Failed(Failure {
                kind: TranslationFailureKind::Credential,
                retry_after: None,
                detail: "no key".to_owned(),
            })
        })
        .and_then(|key| {
            let http = http.ok_or_else(|| Stopped::Failed(no_client()))?;
            let plan = plan_models(id, endpoint, &key)?;
            http.send(&plan, MODEL_LIST_LIMIT, &|| !is_current())
        })
        .and_then(|body| Ok(read_models(id, &body)?));
    if stored_key {
        let mut services = recover_lock(services);
        let same_server = services
            .route
            .chain()
            .iter()
            .any(|entry| entry.id == id && entry.endpoint.as_deref() == endpoint);
        if same_server && services.revision == revision {
            match &answer {
                Ok(_) => services.route.note_key(id, None),
                Err(Stopped::Failed(failure))
                    if failure.kind == TranslationFailureKind::Credential =>
                {
                    services.route.note_key(id, Some(failure.clone()));
                }
                Err(_) => {}
            }
        }
    }
    match answer {
        Ok(models) => Some(Ok(models)),
        Err(Stopped::Cancelled) => None,
        Err(Stopped::Failed(failure)) => {
            eprintln!(
                "rewrite provider={id} models=failed kind={:?} detail={}",
                failure.kind, failure.detail
            );
            Some(Err(failure.kind))
        }
    }
}

fn no_client() -> Failure {
    Failure {
        kind: TranslationFailureKind::Unavailable,
        retry_after: None,
        detail: "no network client".to_owned(),
    }
}

/// What the desktop is told when no service gave a text.
pub fn failure_report(attempts: &[Attempt]) -> TranslationFailureReport {
    let last = attempts.last();
    let retry = |failure: &Failure| {
        failure
            .retry_after
            .map(|delay| delay.as_millis().try_into().unwrap_or(u64::MAX))
    };
    TranslationFailureReport {
        kind: last.map_or(TranslationFailureKind::NoProviderAvailable, |attempt| {
            attempt.failure.kind.clone()
        }),
        provider_id: last.map(|attempt| attempt.provider_id.clone()),
        retry_after_ms: last.and_then(|attempt| retry(&attempt.failure)),
        required_catalog_id: None,
        detail: last.map_or_else(
            || "no service for rewriting is switched on".to_owned(),
            |attempt| attempt.failure.detail.clone(),
        ),
        attempts: attempts
            .iter()
            .map(|attempt| TranslationAttemptReport {
                provider_id: attempt.provider_id.clone(),
                kind: attempt.failure.kind.clone(),
                retry_after_ms: retry(&attempt.failure),
                detail: attempt.failure.detail.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use rust_app_core::rewrite_services::{OPENAI, complete_chain};

    use super::*;

    const ONE: &str = "https://one.example/v1";
    const TWO: &str = "https://two.example/v1";
    const HERE: &str = "http://127.0.0.1:9/v1";

    fn services(address: &str) -> (tempfile::TempDir, RewriteServices) {
        let directory = tempfile::tempdir().unwrap();
        let mut services = RewriteServices::new(directory.path().join("keys.dat"));
        services.set_chain(&own_server(address));
        (directory, services)
    }

    /// Only the own server is on.
    fn own_server(address: &str) -> Vec<RewriteProviderEntry> {
        let mut chain = complete_chain(&[]);
        for entry in &mut chain {
            entry.enabled = entry.id == CUSTOM;
            if entry.id == CUSTOM {
                entry.endpoint = Some(address.to_owned());
                entry.model = Some("model".to_owned());
            }
        }
        chain
    }

    fn has_key(services: &RewriteServices, id: &str) -> bool {
        let statuses = services.statuses();
        assert!(statuses.iter().all(|status| status.id != LOCAL));
        let status = statuses.iter().find(|status| status.id == id).unwrap();
        assert_eq!(status.has_credential, status.credential_hint.is_some());
        status.has_credential
    }

    #[test]
    fn a_key_belongs_to_the_address_it_was_entered_for() {
        let (_directory, mut services) = services(ONE);
        services
            .set_credential(OPENAI, None, Some("key-0"))
            .unwrap();
        services
            .set_credential(CUSTOM, Some(ONE), Some("key-1"))
            .unwrap();
        assert_eq!(services.key(CUSTOM, Some(ONE)).as_deref(), Some("key-1"));
        assert_eq!(services.key(CUSTOM, Some(TWO)), None);

        // The key for the new address arrives before the new list does.
        services
            .set_credential(CUSTOM, Some(TWO), Some("key-2"))
            .unwrap();
        assert!(!has_key(&services, CUSTOM));
        assert_eq!(services.key(CUSTOM, Some(ONE)), None);
        services.set_chain(&own_server(TWO));
        assert!(has_key(&services, CUSTOM));

        // Another address without a key leaves nothing behind.
        services.set_chain(&own_server(HERE));
        assert_eq!(services.key(CUSTOM, Some(HERE)).as_deref(), Some(""));
        services.set_chain(&own_server(TWO));
        assert!(!has_key(&services, CUSTOM));

        services
            .set_credential(CUSTOM, Some(TWO), Some("key-3"))
            .unwrap();
        services.set_credential(CUSTOM, None, None).unwrap();
        assert!(!has_key(&services, CUSTOM));
        assert!(has_key(&services, OPENAI));
    }

    #[test]
    fn a_service_that_was_switched_off_meanwhile_is_not_asked() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let first = format!("http://{}/v1", listener.local_addr().unwrap());
        let (_directory, mut services) = services(&first);
        let mut chain = own_server(&first);
        // The own server is first and never answers well. OpenAI is next.
        chain.sort_by_key(|entry| entry.id != CUSTOM);
        for entry in &mut chain {
            entry.enabled |= entry.id == OPENAI;
        }
        services.set_chain(&chain);
        services.set_credential(OPENAI, None, Some("key")).unwrap();
        let services = Mutex::new(services);
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                let (_connection, _) = listener.accept().unwrap();
                for entry in &mut chain {
                    entry.enabled = entry.id == CUSTOM;
                }
                recover_lock(&services).set_chain(&chain);
                // Dropping the connection makes the first service fail.
            });
            rewrite(&services, "ну привет", &|| true).unwrap()
        });
        let Outcome::Exhausted { attempts } = outcome else {
            panic!("no service gave a text");
        };
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].provider_id, CUSTOM);
    }

    #[test]
    fn a_new_list_uses_no_service() {
        let directory = tempfile::tempdir().unwrap();
        let services = Mutex::new(RewriteServices::new(directory.path().join("keys.dat")));
        let outcome = rewrite(&services, "ну привет", &|| true).unwrap();
        assert_eq!(outcome, Outcome::UseLocal { attempts: vec![] });
    }
}
