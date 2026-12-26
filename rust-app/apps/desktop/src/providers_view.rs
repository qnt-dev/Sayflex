//! The three provider lists in Settings.
//!
//! Turning the arranged order into rows the interface can draw, and turning
//! what the user does to those rows back into a list the worker is told about.
//! The key itself never passes through here in either direction: it goes
//! straight to the worker, and comes back only as a masked tail.

use std::{cell::RefCell, rc::Rc, time::Duration};

use rust_app_core::{
    provider_drafts::{ProviderDraftKey, ProviderKind as DraftProviderKind},
    rewrite_services::{default_model, model_of},
    worker_stream::SendError,
};
use rust_protocol::{
    RequestId, SpeechWorkerCommand, TranscriptionProviderEntry, TranslationProviderEntry,
    TranslationWorkerCommand,
};
use slint::{Model, ModelRc, VecModel};

use crate::{
    AppState, PendingCredential, ProviderRow, SettingsWindow,
    localization::{UiLocale, UiText, active_locale, render, text},
    rewriting_view, set_indicator_status,
    settings_document::save_settings,
    settings_projection::{
        chain_positions, departure_badge_localized, departures, privacy_claim_localized,
        provider_row_localized, translation_provider_row_localized,
    },
    settings_view::set_status_problem,
    worker_supervisor::Workers,
};

pub(crate) fn provider_display_name(id: &str) -> String {
    match id {
        "local" => "This computer".to_owned(),
        "groq" => "Groq".to_owned(),
        "cloudflare" => "Cloudflare Workers AI".to_owned(),
        "azure" => "Microsoft Azure Speech".to_owned(),
        "deepgram" => "Deepgram".to_owned(),
        "custom" => "Custom endpoint".to_owned(),
        other => other.to_owned(),
    }
}

/// The one extra field a service needs beyond its key, if any.
pub(crate) const fn provider_field_label(id: &str) -> &'static str {
    match id.as_bytes() {
        b"cloudflare" => "Account",
        b"azure" => "Region",
        b"custom" => "Endpoint",
        _ => "",
    }
}

pub(crate) fn provider_field_value(entry: &TranscriptionProviderEntry) -> String {
    match entry.id.as_str() {
        "custom" => entry.endpoint.clone().unwrap_or_default(),
        "cloudflare" | "azure" => entry.account.clone().unwrap_or_default(),
        _ => String::new(),
    }
}

pub(crate) fn set_provider_field_value(entry: &mut TranscriptionProviderEntry, value: String) {
    let value = value.trim().to_owned();
    let value = (!value.is_empty()).then_some(value);
    match entry.id.as_str() {
        "custom" => entry.endpoint = value,
        "cloudflare" | "azure" => entry.account = value,
        _ => {}
    }
}

/// Why a provider's configuration was refused.
///
/// Every rule lives here rather than in the markup: a rule enforced only where
/// the form is drawn stops applying the moment anything else calls the same
/// callback, and it cannot be tested without a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SaveRefused {
    KeyRequired,
    FieldRequired(String),
    InsecureEndpoint,
    InvalidAddress,
    KeyForNewAddress,
}

/// Checks one provider's configuration before any of it is stored.
///
/// Returns the values as they should be written. Nothing is written on a
/// refusal — the previous save called two callbacks in a row, so an endpoint
/// this function rejects still had its key stored, and the form closed as
/// though it had worked.
pub(crate) fn check_provider_configuration(
    provider_id: &str,
    secret: &str,
    extra: &str,
) -> Result<(String, Option<String>), SaveRefused> {
    let secret = secret.trim();

    // A key of nothing but spaces used to pass the form's own emptiness check,
    // reach here, and delete a stored key without being asked — beside a Remove
    // key button that does ask.
    if secret.is_empty() {
        return Err(SaveRefused::KeyRequired);
    }

    Ok((
        secret.to_owned(),
        check_provider_extra(Kind::Speech, provider_id, extra)?,
    ))
}

pub(crate) fn check_provider_extra(
    kind: Kind,
    provider_id: &str,
    extra: &str,
) -> Result<Option<String>, SaveRefused> {
    let extra = extra.trim();
    if kind == Kind::Text {
        return Ok((!extra.is_empty()).then(|| extra.to_owned()));
    }
    let label = provider_field_label(provider_id);
    if !label.is_empty() && extra.is_empty() {
        return Err(SaveRefused::FieldRequired(label.to_owned()));
    }

    // A custom endpoint carries the key and the audio in the same request.
    if provider_id == "custom" && !extra.is_empty() && !extra.starts_with("https://") {
        return Err(SaveRefused::InsecureEndpoint);
    }

    Ok((!extra.is_empty()).then(|| extra.to_owned()))
}

/// Checks one translation provider's configuration before any of it is stored.
///
/// The same contract as the transcription form and deliberately its own
/// function: the two lists ask for different things. Nothing here takes an
/// endpoint, so there is no address to insist is HTTPS.
///
/// Azure's region is offered and not demanded. A global Translator resource
/// does not have one and works without it; a regional or multi-service resource
/// does and fails without it. Which of the two a key belongs to is not
/// something this window can see, so refusing an empty region locked out every
/// person holding a global key.
pub(crate) fn check_translation_provider_configuration(
    provider_id: &str,
    secret: &str,
    extra: &str,
) -> Result<(String, Option<String>), SaveRefused> {
    let secret = secret.trim();

    if secret.is_empty() {
        return Err(SaveRefused::KeyRequired);
    }

    Ok((
        secret.to_owned(),
        check_provider_extra(Kind::Text, provider_id, extra)?,
    ))
}

/// How long a key save waits for the worker to say what happened to it.
///
/// The write is DPAPI, in another process, and normally answers in
/// milliseconds. A worker that dies mid-write answers nothing at all, and a
/// form left waiting on that is a form holding a key that will never be
/// stored, with no way for the user to know.
const CREDENTIAL_ACK_DEADLINE: Duration = Duration::from_secs(10);

/// Ends key saves that will never be answered.
///
/// Called when a worker is seen to have died or restarted, and on a timer, so
/// that a form waiting on a dead worker is released with a reason rather than
/// left holding what the user typed.
pub(crate) fn expire_pending_credentials(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    reason: &str,
) {
    let expired: Vec<PendingCredential> = {
        let mut app = state.borrow_mut();
        let overdue: Vec<RequestId> = app
            .pending_credentials
            .iter()
            .filter(|(_, pending)| pending.sent.elapsed() >= CREDENTIAL_ACK_DEADLINE)
            .map(|(id, _)| *id)
            .collect();
        overdue
            .into_iter()
            .filter_map(|id| app.pending_credentials.remove(&id))
            .collect()
    };
    if expired.is_empty() {
        // This function is called by a two-second watchdog. Polling both
        // workers on every idle tick made each reply replace the Slint row
        // model, which reset the list's scroll position and destroyed an
        // unsaved password field. Reconciliation is needed only after a real
        // timeout left the stored state unknown.
        return;
    }
    sync_provider_draft_busy(settings, state);
    for pending in expired {
        if let Some((kind, provider_id)) = split_row_id(&pending.row_id) {
            state
                .borrow_mut()
                .provider_drafts
                .cancel_save(&draft_key(kind, provider_id), pending.operation_id);
        }
        rust_app_core::diagnostics::log_line(&format!(
            "credential_store operation=unknown provider={} reason={reason}",
            pending.display_name
        ));
        if let Some(settings) = settings.upgrade()
            && settings.get_provider_editing().as_str() == pending.row_id.as_str()
        {
            // Deliberately not "the key was not stored". Silence does not say
            // that: the worker may have written it and then died, or simply be
            // late. The row reports what is actually in the store as soon as the
            // worker is heard from, and that is the thing to point at.
            settings.set_provider_problem(
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::CredentialOutcomeUnknown,
                )
                .into(),
            );
            settings.set_provider_problem_for(pending.row_id.clone().into());
        }
        set_status_problem(
            settings,
            &render(
                active_locale(state.borrow().ui_locale),
                UiText::ProviderDidNotConfirm,
                &[("provider", &pending.display_name)],
            ),
        );
    }
    // Ask both stores what they actually hold, so the row settles the question
    // the silence left open.
    let _ = workers
        .speech
        .send(&SpeechWorkerCommand::GetTranscriptionProviders);
    let _ = workers
        .translation
        .send(&TranslationWorkerCommand::GetTranslationProviders);
    rewriting_view::send_chain(settings, state, workers);
}

/// Ends the key saves one worker owed an answer to.
///
/// A restarted worker has forgotten the operation, so its answer is never
/// coming.
pub(crate) fn abandon_pending_credentials(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    kind: Kind,
    reason: &str,
) {
    // Text and rewriting keys belong to the same worker.
    let from_speech = |owner: Kind| owner == Kind::Speech;
    // Only the operations this worker owed. Draining the whole map meant a
    // speech worker falling over cancelled a translation key the user was in
    // the middle of storing, and the other way round.
    let abandoned: Vec<PendingCredential> = {
        let mut app = state.borrow_mut();
        let theirs: Vec<RequestId> = app
            .pending_credentials
            .iter()
            .filter(|(_, pending)| {
                split_row_id(&pending.row_id)
                    .is_some_and(|(owner, _)| from_speech(owner) == from_speech(kind))
            })
            .map(|(id, _)| *id)
            .collect();
        theirs
            .into_iter()
            .filter_map(|id| app.pending_credentials.remove(&id))
            .collect()
    };
    if !abandoned.is_empty() {
        sync_provider_draft_busy(settings, state);
    }
    for pending in abandoned {
        if let Some((kind, provider_id)) = split_row_id(&pending.row_id) {
            state
                .borrow_mut()
                .provider_drafts
                .cancel_save(&draft_key(kind, provider_id), pending.operation_id);
        }
        rust_app_core::diagnostics::log_line(&format!(
            "credential_store operation=abandoned provider={} reason={reason}",
            pending.display_name
        ));
        if let Some(settings) = settings.upgrade()
            && settings.get_provider_editing().as_str() == pending.row_id.as_str()
        {
            // Not "the key was not stored": the worker may have written it and
            // then died. The row reports what is really in the store once it is
            // back, and that is what to point at.
            settings.set_provider_problem(
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::CredentialWorkerStopped,
                )
                .into(),
            );
            settings.set_provider_problem_for(pending.row_id.into());
        }
    }
}

/// Settles the worker's credential write before saving the provider's other settings.
pub(crate) fn settle_credential(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    operation_id: RequestId,
    provider_id: &str,
    error: &str,
) {
    let (pending, kind) = {
        let mut app = state.borrow_mut();
        let Some((kind, expected_provider)) = app
            .pending_credentials
            .get(&operation_id)
            .and_then(|pending| split_row_id(&pending.row_id))
        else {
            return;
        };
        if provider_id != expected_provider {
            return;
        }
        let pending = app
            .pending_credentials
            .remove(&operation_id)
            .expect("the matching operation was just checked");
        (pending, kind)
    };
    sync_provider_draft_busy(settings, state);
    let key = draft_key(kind, provider_id);

    if !error.is_empty() {
        state
            .borrow_mut()
            .provider_drafts
            .acknowledge(&key, operation_id, false);
        // The form stays open, holding what was typed, with the store's own
        // words under it.
        if let Some(settings) = settings.upgrade()
            && settings.get_provider_editing().as_str() == pending.row_id.as_str()
        {
            let locale = active_locale(state.borrow().ui_locale);
            settings.set_provider_problem(
                render(locale, UiText::KeyNotStored, &[("error", error)]).into(),
            );
            settings.set_provider_problem_for(pending.row_id.into());
        }
        set_status_problem(
            settings,
            &render(
                active_locale(state.borrow().ui_locale),
                UiText::ProviderDidNotAccept,
                &[("provider", &pending.display_name)],
            ),
        );
        return;
    }

    if pending.forget {
        state.borrow_mut().provider_drafts.discard(&key);
        clear_provider_form(settings, &pending.row_id);
        set_indicator_status(
            settings,
            &render(
                active_locale(state.borrow().ui_locale),
                UiText::ProviderKeyRemoved,
                &[("provider", &pending.display_name)],
            ),
        );
        apply_chain(kind, settings, state, workers);
        return;
    }

    state
        .borrow_mut()
        .provider_drafts
        .retain_extra_after_key_save(&key, operation_id);
    if let Some(settings) = settings.upgrade()
        && settings.get_provider_editing().as_str() == pending.row_id.as_str()
    {
        settings.set_provider_draft_secret("".into());
    }
    save_provider_configuration(
        settings,
        state,
        workers,
        &pending.row_id,
        pending.extra,
        pending.model,
    );
}

pub(crate) fn provider_credential_pending(state: &AppState, row_id: &str) -> bool {
    state
        .pending_credentials
        .values()
        .any(|pending| pending.row_id == row_id)
}

pub(crate) fn sync_provider_draft_busy(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    if let Some(settings) = settings.upgrade() {
        let row_id = settings.get_provider_editing();
        settings.set_provider_draft_busy(provider_credential_pending(
            &state.borrow(),
            row_id.as_str(),
        ));
    }
}

pub(crate) fn provider_extra_retry_allowed(
    state: &AppState,
    kind: Kind,
    provider_id: &str,
) -> bool {
    state
        .provider_drafts
        .get(&draft_key(kind, provider_id))
        .is_some_and(|draft| draft.key_stored && draft.pending_operation.is_none())
}

pub(crate) fn save_provider_configuration(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    row_id: &str,
    extra: Option<String>,
    model: Option<String>,
) {
    let Some((kind, provider_id)) = split_row_id(row_id) else {
        return;
    };
    {
        let mut app = state.borrow_mut();
        match kind {
            Kind::Speech => {
                if let Some(entry) = app
                    .transcription_chain
                    .iter_mut()
                    .find(|entry| entry.id == provider_id)
                {
                    set_provider_field_value(entry, extra.unwrap_or_default());
                }
            }
            Kind::Text => {
                if let Some(entry) = app
                    .translation_chain
                    .iter_mut()
                    .find(|entry| entry.id == provider_id)
                {
                    entry.region = extra;
                }
            }
            Kind::Rewrite => {
                if let Some(entry) = app
                    .rewrite_chain
                    .iter_mut()
                    .find(|entry| entry.id == provider_id)
                {
                    entry.endpoint = extra;
                    entry.model = model;
                }
            }
        }
    }
    let applied = match kind {
        Kind::Speech => send_provider_chain(settings, state, workers),
        Kind::Text => send_translation_chain(settings, state, workers),
        Kind::Rewrite => rewriting_view::send_chain(settings, state, workers),
    };
    let saved = save_settings(&state.borrow()).is_ok();
    if applied {
        sync_providers(settings, state);
    }

    let locale = active_locale(state.borrow().ui_locale);
    let status = provider_key_stored(locale, kind, provider_id);
    if saved {
        state
            .borrow_mut()
            .provider_drafts
            .discard(&draft_key(kind, provider_id));
        clear_provider_form(settings, row_id);
        if applied {
            let status = match kind {
                Kind::Rewrite => rewrite_service_saved(&state.borrow(), locale, provider_id),
                Kind::Speech | Kind::Text => status,
            };
            set_indicator_status(settings, &status);
            // Asking for the models shows at once whether the key works.
            rewriting_view::request_models(settings, state, workers, row_id);
        }
    } else {
        let message = provider_settings_unsaved(locale, &status);
        if let Some(settings) = settings.upgrade()
            && settings.get_provider_editing().as_str() == row_id
        {
            settings.set_provider_problem(message.clone().into());
            settings.set_provider_problem_for(row_id.into());
        }
        set_status_problem(settings, &message);
    }
}

fn provider_key_stored(locale: UiLocale, kind: Kind, provider_id: &str) -> String {
    render(
        locale,
        UiText::ProviderKeyStored,
        &[(
            "provider",
            &row_display_name_localized(kind, provider_id, locale),
        )],
    )
}

fn rewrite_service_saved(state: &AppState, locale: UiLocale, provider_id: &str) -> String {
    let enabled = state
        .rewrite_chain
        .iter()
        .any(|entry| entry.id == provider_id && entry.enabled);
    render(
        locale,
        if enabled {
            UiText::RewriteServiceReady
        } else {
            UiText::RewriteServiceNeedsSwitch
        },
        &[(
            "provider",
            &row_display_name_localized(Kind::Rewrite, provider_id, locale),
        )],
    )
}

/// Saving a service that is off asks to switch it on. That must not stay in the
/// status line after the user has done it.
pub(crate) fn show_rewrite_service_status(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    position: usize,
) {
    let status = {
        let state = state.borrow();
        state
            .rewrite_chain
            .get(position)
            .filter(|entry| entry.id != "local" && has_key(&state, Kind::Rewrite, &entry.id))
            .map(|entry| rewrite_service_saved(&state, active_locale(state.ui_locale), &entry.id))
    };
    if let Some(status) = status {
        set_indicator_status(settings, &status);
    }
}

fn provider_settings_unsaved(locale: UiLocale, key_status: &str) -> String {
    format!("{key_status} {}", text(locale, UiText::SettingsSaveFailed))
}

fn clear_provider_form(settings: &slint::Weak<SettingsWindow>, row_id: &str) {
    if let Some(settings) = settings.upgrade()
        && (settings.get_provider_editing().is_empty()
            || settings.get_provider_editing().as_str() == row_id)
    {
        settings.set_provider_draft_secret("".into());
        settings.set_provider_draft_extra("".into());
        settings.set_provider_draft_model("".into());
        settings.set_provider_problem("".into());
        settings.set_provider_problem_for("".into());
        settings.set_provider_editing("".into());
    }
}

/// Which of the three lists a row belongs to.
///
/// The lists share a row for Azure and a row for this computer, and these are
/// different services with different keys and different allowances. Every
/// callback the interface raises carries this so nothing acts on the wrong one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Speech,
    Text,
    Rewrite,
}

/// Whether the key of a row is stored, or the row needs none.
pub(crate) fn has_key(state: &AppState, kind: Kind, id: &str) -> bool {
    match kind {
        Kind::Speech => state
            .transcription_providers
            .iter()
            .any(|status| status.id == id && status.has_credential),
        Kind::Text => state
            .translation_providers
            .iter()
            .any(|status| status.id == id && status.has_credential),
        Kind::Rewrite => {
            state
                .rewrite_providers
                .iter()
                .any(|status| status.id == id && status.has_credential)
                || state.rewrite_chain.iter().any(|entry| {
                    entry.id == id && !rust_app_core::rewrite_services::needs_key(entry)
                })
        }
    }
}

/// Whether the worker would send the next recording to this service: it has a
/// key that was not refused and can do what is asked. A list where no service
/// can is shown as it stands.
pub(crate) fn takes_recordings(state: &AppState, id: &str) -> bool {
    let ready = |id: &str| {
        (id == "local" || has_key(state, Kind::Speech, id))
            && !state
                .transcription_providers
                .iter()
                .any(|status| status.id == id && status.enabled && !status.available)
    };
    ready(id)
        && (state.speech_service_serves(id)
            || !state.transcription_chain.iter().any(|entry| {
                entry.enabled && ready(&entry.id) && state.speech_service_serves(&entry.id)
            }))
}

/// Stores or removes a key. The worker answers with `CredentialSaved`.
/// `address` is the server that the key of a rewriting service is for.
pub(crate) fn send_credential(
    workers: &Workers,
    kind: Kind,
    operation_id: RequestId,
    provider_id: String,
    address: Option<String>,
    secret: Option<String>,
) -> Result<(), SendError> {
    match kind {
        Kind::Speech => workers
            .speech
            .send(&SpeechWorkerCommand::SetProviderCredential {
                operation_id,
                provider_id,
                secret,
            }),
        Kind::Text => workers.translation.send(
            &TranslationWorkerCommand::SetTranslationProviderCredential {
                operation_id,
                provider_id,
                secret,
            },
        ),
        Kind::Rewrite => {
            workers
                .translation
                .send(&TranslationWorkerCommand::SetRewriteProviderCredential {
                    operation_id,
                    provider_id,
                    endpoint: address,
                    secret,
                })
        }
    }
}

pub(crate) fn draft_key(kind: Kind, provider_id: &str) -> ProviderDraftKey {
    ProviderDraftKey::new(
        match kind {
            Kind::Speech => DraftProviderKind::Speech,
            Kind::Text => DraftProviderKind::Translation,
            Kind::Rewrite => DraftProviderKind::Rewrite,
        },
        provider_id,
    )
}

pub(crate) fn edit_provider_draft(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    row_id: &str,
) {
    let Some((kind, provider_id)) = split_row_id(row_id) else {
        return;
    };
    let key = draft_key(kind, provider_id);
    let (extra, model) = {
        let app = state.borrow();
        match kind {
            Kind::Speech => app
                .transcription_chain
                .iter()
                .find(|entry| entry.id == provider_id)
                .map(|entry| (provider_field_value(entry), String::new())),
            Kind::Text => app
                .translation_chain
                .iter()
                .find(|entry| entry.id == provider_id)
                .map(|entry| (entry.region.clone().unwrap_or_default(), String::new())),
            Kind::Rewrite => app
                .rewrite_chain
                .iter()
                .find(|entry| entry.id == provider_id)
                .map(|entry| {
                    (
                        entry.endpoint.clone().unwrap_or_default(),
                        model_of(entry).to_owned(),
                    )
                }),
        }
        .unwrap_or_default()
    };
    let (secret, extra, model, key_stored, locale) = {
        let mut app = state.borrow_mut();
        // A form reopened while the save is pending must still receive
        // that save's acknowledgement, even if its first draft was closed.
        let pending_save = app
            .pending_credentials
            .values()
            .find(|pending| pending.row_id == row_id && !pending.forget)
            .map(|pending| {
                (
                    pending.operation_id,
                    pending.extra.clone().unwrap_or_default(),
                    pending
                        .model
                        .clone()
                        .unwrap_or_else(|| default_model(provider_id).to_owned()),
                )
            });
        if let Some((operation_id, pending_extra, pending_model)) = pending_save {
            app.provider_drafts
                .ensure(key.clone(), pending_extra, pending_model);
            app.provider_drafts.begin_save(key.clone(), operation_id);
        } else {
            app.provider_drafts.ensure(key.clone(), extra, model);
        }
        let draft = app
            .provider_drafts
            .get(&key)
            .expect("the draft was just ensured");
        (
            draft.secret.clone(),
            draft.extra.clone(),
            draft.model.clone(),
            draft.key_stored,
            active_locale(app.ui_locale),
        )
    };
    if let Some(settings) = settings.upgrade() {
        settings.set_provider_draft_secret(secret.into());
        settings.set_provider_draft_extra(extra.into());
        settings.set_provider_draft_model(model.into());
        if key_stored {
            let status = provider_key_stored(locale, kind, provider_id);
            let message = provider_settings_unsaved(locale, &status);
            settings.set_provider_problem(message.into());
            settings.set_provider_problem_for(row_id.into());
        } else {
            settings.set_provider_problem("".into());
            settings.set_provider_problem_for("".into());
        }
        settings.set_provider_draft_busy(provider_credential_pending(&state.borrow(), row_id));
        settings.set_provider_editing(row_id.into());
    }
    rewriting_view::show_models(settings, state);
}

pub(crate) fn update_provider_draft(
    state: &Rc<RefCell<AppState>>,
    row_id: &str,
    secret: &str,
    extra: &str,
) {
    let Some((kind, provider_id)) = split_row_id(row_id) else {
        return;
    };
    state.borrow_mut().provider_drafts.edit(
        draft_key(kind, provider_id),
        secret.to_owned(),
        extra.to_owned(),
    );
}

pub(crate) fn begin_provider_draft_save(
    state: &Rc<RefCell<AppState>>,
    row_id: &str,
    operation_id: RequestId,
) {
    let Some((kind, provider_id)) = split_row_id(row_id) else {
        return;
    };
    state
        .borrow_mut()
        .provider_drafts
        .begin_save(draft_key(kind, provider_id), operation_id);
}

pub(crate) fn cancel_provider_draft_save(
    state: &Rc<RefCell<AppState>>,
    row_id: &str,
    operation_id: RequestId,
) {
    let Some((kind, provider_id)) = split_row_id(row_id) else {
        return;
    };
    state
        .borrow_mut()
        .provider_drafts
        .cancel_save(&draft_key(kind, provider_id), operation_id);
}

pub(crate) fn discard_provider_draft(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    row_id: &str,
) {
    let Some((kind, provider_id)) = split_row_id(row_id) else {
        return;
    };
    state
        .borrow_mut()
        .provider_drafts
        .discard(&draft_key(kind, provider_id));
    if let Some(settings) = settings.upgrade() {
        settings.set_provider_draft_secret("".into());
        settings.set_provider_draft_extra("".into());
        settings.set_provider_draft_model("".into());
        settings.set_provider_draft_busy(false);
        settings.set_provider_editing("".into());
    }
}

/// Reads back the prefix the projection put on a row id.
pub(crate) fn split_row_id(id: &str) -> Option<(Kind, &str)> {
    match id.split_once(':') {
        Some(("speech", rest)) => Some((Kind::Speech, rest)),
        Some(("text", rest)) => Some((Kind::Text, rest)),
        Some(("rewrite", rest)) => Some((Kind::Rewrite, rest)),
        _ => None,
    }
}

/// Which list a position in the drawn list falls in, and where in that list.
///
/// The three are drawn as one list so they scroll together, so the index a row
/// reports is an index into all of them.
pub(crate) fn locate(state: &AppState, index: usize) -> Option<(Kind, usize)> {
    let speech = state.transcription_chain.len();
    if index < speech {
        return Some((Kind::Speech, index));
    }
    let text = index - speech;
    if text < state.translation_chain.len() {
        return Some((Kind::Text, text));
    }
    let rewrite = text - state.translation_chain.len();
    (rewrite < state.rewrite_chain.len()).then_some((Kind::Rewrite, rewrite))
}

/// What to call a row in a message to the user.
///
/// The two lists both have Azure, and they are not the same Azure.
pub(crate) fn row_display_name_localized(
    kind: Kind,
    id: &str,
    locale: crate::localization::UiLocale,
) -> String {
    match kind {
        Kind::Speech => crate::settings_projection::provider_display_name_localized(id, locale),
        Kind::Text => {
            crate::settings_projection::translation_provider_display_name_localized(id, locale)
        }
        Kind::Rewrite => rewriting_view::display_name(id, locale),
    }
}

thread_local! {
    /// One model for the lifetime of the settings window.
    ///
    /// Provider status replies may arrive while a person is typing a key. A
    /// fresh `ModelRc<VecModel<_>>` makes Slint rebuild every repeated row,
    /// which destroys the live password field (and resets the list position).
    /// Keeping the model identity stable lets unchanged rows keep their local
    /// control state while their status text is updated.
    static PROVIDER_ROWS: RefCell<Option<Rc<VecModel<ProviderRow>>>> = const { RefCell::new(None) };
}

fn provider_rows_model(settings: &SettingsWindow) -> Rc<VecModel<ProviderRow>> {
    PROVIDER_ROWS.with(|model| {
        let mut model = model.borrow_mut();
        if let Some(existing) = model.as_ref() {
            return Rc::clone(existing);
        }
        let created = Rc::new(VecModel::<ProviderRow>::default());
        settings.set_provider_rows(ModelRc::from(Rc::clone(&created)));
        *model = Some(Rc::clone(&created));
        created
    })
}

fn update_provider_rows(settings: &SettingsWindow, rows: Vec<ProviderRow>) {
    let model = provider_rows_model(settings);
    let same_order = model.row_count() == rows.len()
        && rows.iter().enumerate().all(|(index, row)| {
            model
                .row_data(index)
                .is_some_and(|current| current.id == row.id && current.section == row.section)
        });
    if same_order {
        // `row_changed` updates bindings in the existing repeated component;
        // it does not tear down the Field that owns the unsaved key.
        for (index, row) in rows.into_iter().enumerate() {
            model.set_row_data(index, row);
        }
    } else {
        // A real reorder or a schema change must reset the repeater. Those are
        // explicit user/configuration changes, not background status traffic.
        model.set_vec(rows);
    }
}

pub(crate) fn sync_providers(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let state = state.borrow();
    let locale = active_locale(state.ui_locale);
    let has_credential = |id: &str| takes_recordings(&state, id);
    let has_text_credential = |id: &str| has_key(&state, Kind::Text, id);
    // Where the walk starts and where it stops, worked out once for the whole
    // list: a row cannot say "in use" while another row says the same.
    let (first_local, first_usable) = chain_positions(&state.transcription_chain, has_credential);

    let mut rows: Vec<ProviderRow> = state
        .transcription_chain
        .iter()
        .enumerate()
        .map(|(position, entry)| {
            let status = state
                .transcription_providers
                .iter()
                .find(|status| status.id == entry.id);
            provider_row_localized(entry, status, position, first_local, first_usable, locale)
        })
        .collect();

    let (text_local, text_usable) =
        text_chain_positions(&state.translation_chain, has_text_credential);
    rows.extend(
        state
            .translation_chain
            .iter()
            .enumerate()
            .map(|(position, entry)| {
                let status = state
                    .translation_providers
                    .iter()
                    .find(|status| status.id == entry.id);
                translation_provider_row_localized(
                    entry,
                    status,
                    position,
                    text_local,
                    text_usable,
                    locale,
                )
            }),
    );
    rows.extend(rewriting_view::rows(
        &state.rewrite_chain,
        &state.rewrite_providers,
        locale,
    ));

    let leaving = departures(
        &state.transcription_chain,
        has_credential,
        &state.translation_chain,
        has_text_credential,
    )
    .with_rewriting(&state.rewrite_chain, |id| {
        has_key(&state, Kind::Rewrite, id)
    });
    settings.set_audio_leaves_device(leaving.audio_leaves());
    settings.set_text_leaves_device(leaving.text_leaves());
    settings.set_departure_badge(departure_badge_localized(&leaving, locale).into());
    settings.set_provider_claim(privacy_claim_localized(&leaving, locale).into());
    settings.set_app_version(env!("CARGO_PKG_VERSION").into());
    update_provider_rows(&settings, rows);
}

/// Where the translation walk starts and where it stops.
///
/// The same question `chain_positions` answers for transcription, asked of the
/// other list. Its own function rather than a generic one: the two lists hold
/// different entry types and share nothing but the shape of the answer.
fn text_chain_positions(
    chain: &[TranslationProviderEntry],
    has_credential: impl Fn(&str) -> bool,
) -> (Option<usize>, Option<usize>) {
    let mut first_local = None;
    let mut first_usable = None;
    for (position, entry) in chain.iter().enumerate() {
        if !entry.enabled {
            continue;
        }
        if entry.id == "local" {
            first_local.get_or_insert(position);
            first_usable.get_or_insert(position);
            break;
        }
        if has_credential(&entry.id) {
            first_usable.get_or_insert(position);
        }
    }
    (first_local, first_usable)
}

/// Sends one arranged list to its worker and writes it to settings.
pub(crate) fn apply_chain(
    kind: Kind,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) {
    match kind {
        Kind::Speech => apply_provider_chain(settings, state, workers),
        Kind::Text => apply_translation_chain(settings, state, workers),
        Kind::Rewrite => {
            if rewriting_view::send_chain(settings, state, workers) {
                let _ = save_settings(&state.borrow());
                sync_providers(settings, state);
            }
        }
    }
}

/// Sends the arranged list to the worker and writes it to settings.
pub(crate) fn apply_provider_chain(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) {
    if send_provider_chain(settings, state, workers) {
        let _ = save_settings(&state.borrow());
        sync_providers(settings, state);
    }
}

fn send_provider_chain(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) -> bool {
    let providers = state.borrow().transcription_chain.clone();
    let local_enabled = providers
        .iter()
        .any(|provider| provider.id == "local" && provider.enabled);
    if !local_enabled {
        // The worker releases the model for this same configuration change;
        // do not retain a stale "local ready" fact in the desktop.
        state.borrow_mut().speech_ready = false;
    }
    let reset_output_mode = {
        let mut state = state.borrow_mut();
        if state.output_mode == rust_protocol::SpeechOutputMode::TranslateToEnglish
            && !state.speech_translation_supported()
        {
            state.output_mode = rust_protocol::SpeechOutputMode::OriginalLanguage;
            true
        } else {
            false
        }
    };
    if let Err(error) = workers
        .speech
        .send(&SpeechWorkerCommand::SetTranscriptionProviders { providers })
    {
        set_indicator_status(
            settings,
            &render(
                active_locale(state.borrow().ui_locale),
                UiText::TranscriptionOrderFailed,
                &[("error", &error.to_string())],
            ),
        );
        return false;
    }
    if reset_output_mode {
        let _ = workers.speech.send(&SpeechWorkerCommand::SetOutputMode {
            output_mode: rust_protocol::SpeechOutputMode::OriginalLanguage,
        });
        crate::settings_view::sync_output_mode(settings, state);
        set_indicator_status(
            settings,
            text(
                active_locale(state.borrow().ui_locale),
                UiText::SpeechTranslationDisabled,
            ),
        );
    }
    true
}

/// Sends the arranged translation list to the worker and writes it to settings.
pub(crate) fn apply_translation_chain(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) {
    if send_translation_chain(settings, state, workers) {
        let _ = save_settings(&state.borrow());
        sync_providers(settings, state);
    }
}

fn send_translation_chain(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) -> bool {
    let providers = state.borrow().translation_chain.clone();
    let local_enabled = providers
        .iter()
        .any(|provider| provider.id == "local" && provider.enabled);
    if !local_enabled {
        state.borrow_mut().translation_ready = false;
    }
    if let Err(error) = workers
        .translation
        .send(&TranslationWorkerCommand::SetTranslationProviders { providers })
    {
        set_indicator_status(
            settings,
            &render(
                active_locale(state.borrow().ui_locale),
                UiText::TranslationOrderFailed,
                &[("error", &error.to_string())],
            ),
        );
        return false;
    }
    true
}

#[cfg(test)]
mod translation_provider_tests {
    use rust_protocol::TranslationProviderEntry;

    use super::{
        Kind, SaveRefused, check_translation_provider_configuration, split_row_id,
        text_chain_positions,
    };
    use crate::settings_projection::departures;

    fn entry(id: &str, enabled: bool) -> TranslationProviderEntry {
        TranslationProviderEntry {
            id: id.to_owned(),
            enabled,
            region: None,
        }
    }

    #[test]
    fn a_row_id_says_which_list_it_came_from() {
        // Both lists have an azure and a local. Without the prefix, storing a
        // DeepL-page key for Azure would reach the speech service instead.
        assert_eq!(split_row_id("speech:azure"), Some((Kind::Speech, "azure")));
        assert_eq!(split_row_id("text:azure"), Some((Kind::Text, "azure")));
        assert_eq!(
            split_row_id("rewrite:local"),
            Some((Kind::Rewrite, "local"))
        );
        assert_eq!(split_row_id("azure"), None);
        assert_eq!(split_row_id("other:azure"), None);
    }

    #[test]
    fn text_leaves_the_machine_only_when_a_keyed_service_is_reached_first() {
        let keyed = |id: &str| id != "unkeyed";

        let leaves =
            |chain: &[TranslationProviderEntry]| departures(&[], |_| false, chain, keyed).text_to;

        assert_eq!(
            leaves(&[entry("deepl", true), entry("local", true)]),
            Some("DeepL".to_owned())
        );
        assert_eq!(
            leaves(&[entry("local", true), entry("deepl", true)]),
            None,
            "the walk stops at the local engine, so nothing under it is asked"
        );
        assert_eq!(
            leaves(&[entry("unkeyed", true), entry("local", true)]),
            None,
            "a service with no key is never asked, so it sends nothing"
        );
        assert_eq!(
            leaves(&[entry("deepl", false)]),
            None,
            "a row that is switched off sends nothing"
        );
    }

    #[test]
    fn the_first_row_that_can_run_is_the_one_marked_in_use() {
        let keyed = |id: &str| id != "unkeyed";
        let (local, usable) = text_chain_positions(
            &[
                entry("unkeyed", true),
                entry("deepl", true),
                entry("local", true),
            ],
            keyed,
        );

        assert_eq!(
            usable,
            Some(1),
            "the keyed service above the engine is used"
        );
        assert_eq!(local, Some(2));
    }

    #[test]
    fn a_key_of_nothing_but_spaces_is_refused_rather_than_treated_as_a_deletion() {
        assert_eq!(
            check_translation_provider_configuration("deepl", "   ", ""),
            Err(SaveRefused::KeyRequired)
        );
    }

    #[test]
    fn azures_region_is_offered_and_not_demanded() {
        // A global Translator resource has no region and works without one.
        // Demanding it locked out everyone holding a global key.
        assert_eq!(
            check_translation_provider_configuration("azure", "key", ""),
            Ok(("key".to_owned(), None))
        );
        assert_eq!(
            check_translation_provider_configuration("azure", " key ", " westeurope "),
            Ok(("key".to_owned(), Some("westeurope".to_owned())))
        );
        assert_eq!(
            check_translation_provider_configuration("deepl", "key", ""),
            Ok(("key".to_owned(), None))
        );
    }
}

#[cfg(test)]
mod transcription_provider_tests {
    use rust_protocol::TranscriptionProviderEntry;

    use crate::settings_projection::departures;

    /// Which service a recording would reach, if any. The one function that
    /// answers this now also names it, so the tests read the name.
    fn audio_departure(
        chain: &[TranscriptionProviderEntry],
        keyed: impl Fn(&str) -> bool,
    ) -> Option<String> {
        departures(chain, keyed, &[], |_| false).audio_to
    }

    use super::{
        SaveRefused, check_provider_configuration, provider_display_name, provider_field_label,
        provider_field_value, set_provider_field_value,
    };

    fn entry(id: &str) -> TranscriptionProviderEntry {
        TranscriptionProviderEntry {
            id: id.to_owned(),
            enabled: true,
            endpoint: None,
            model: None,
            account: None,
        }
    }

    #[test]
    fn each_service_asks_for_the_one_extra_thing_it_needs() {
        assert_eq!(provider_field_label("cloudflare"), "Account");
        assert_eq!(provider_field_label("azure"), "Region");
        assert_eq!(provider_field_label("custom"), "Endpoint");
        assert_eq!(provider_field_label("groq"), "");
        assert_eq!(provider_field_label("local"), "");
    }

    #[test]
    fn the_extra_field_is_written_to_the_place_that_service_reads() {
        let mut cloudflare = entry("cloudflare");
        set_provider_field_value(&mut cloudflare, " abc123 ".to_owned());
        assert_eq!(cloudflare.account.as_deref(), Some("abc123"));
        assert_eq!(provider_field_value(&cloudflare), "abc123");

        let mut custom = entry("custom");
        set_provider_field_value(&mut custom, "https://speech.example.test/v1".to_owned());
        assert_eq!(
            custom.endpoint.as_deref(),
            Some("https://speech.example.test/v1")
        );
        assert!(custom.account.is_none(), "a custom endpoint has no account");
    }

    #[test]
    fn clearing_the_field_removes_it_rather_than_storing_an_empty_string() {
        let mut azure = entry("azure");
        set_provider_field_value(&mut azure, "westeurope".to_owned());
        set_provider_field_value(&mut azure, "   ".to_owned());

        assert_eq!(azure.account, None);
        assert_eq!(provider_field_value(&azure), "");
    }

    #[test]
    fn a_service_this_build_does_not_know_still_shows_its_identifier() {
        assert_eq!(provider_display_name("local"), "This computer");
        assert_eq!(provider_display_name("groq"), "Groq");
        assert_eq!(
            provider_display_name("a-service-from-the-future"),
            "a-service-from-the-future"
        );
    }

    fn chain(rows: &[(&str, bool)]) -> Vec<TranscriptionProviderEntry> {
        rows.iter()
            .map(|(id, enabled)| TranscriptionProviderEntry {
                enabled: *enabled,
                ..entry(id)
            })
            .collect()
    }

    #[test]
    fn a_key_of_nothing_but_spaces_does_not_delete_the_one_already_stored() {
        // The form checked `value == ""`, which spaces pass. Rust then trimmed
        // it to empty and sent `secret: None`, deleting a working key with no
        // question asked — next to a Remove key button that asks one.
        let refused = check_provider_configuration("groq", "   ", "")
            .expect_err("a blank key is not a deletion");

        assert_eq!(refused, SaveRefused::KeyRequired);
    }

    #[test]
    fn an_endpoint_that_is_not_https_stops_the_whole_save() {
        // It used to reject the endpoint and store the key anyway, leaving the
        // provider keyed and misconfigured while the form closed as though it
        // had worked.
        let refused = check_provider_configuration("custom", "sk-live-1234", "http://example.test")
            .expect_err("the key and the audio both travel in this request");

        assert_eq!(refused, SaveRefused::InsecureEndpoint);
    }

    #[test]
    fn a_provider_that_needs_a_second_field_will_not_save_without_it() {
        let refused = check_provider_configuration("azure", "sk-live-1234", "  ")
            .expect_err("Azure answers 403 without a region");

        assert_eq!(refused, SaveRefused::FieldRequired("Region".to_owned()));
    }

    #[test]
    fn a_good_configuration_comes_back_trimmed_and_whole() {
        let (secret, extra) =
            check_provider_configuration("azure", "  sk-live-1234  ", "  westeurope  ")
                .expect("both fields are present");

        assert_eq!(secret, "sk-live-1234");
        assert_eq!(extra.as_deref(), Some("westeurope"));
    }

    #[test]
    fn a_provider_with_no_second_field_saves_with_the_key_alone() {
        let (secret, extra) = check_provider_configuration("groq", "gsk_live_9c07", "")
            .expect("Groq takes no region");

        assert_eq!(secret, "gsk_live_9c07");
        assert_eq!(extra, None);
    }

    #[test]
    fn a_keyed_service_below_the_local_engine_does_not_send_audio_out() {
        // The router stops at the local engine, so Groq here is never asked,
        // and the interface must not say the recording is leaving.
        let rows = chain(&[("local", true), ("groq", true)]);
        assert!(audio_departure(&rows, |id| id == "groq").is_none());
    }

    #[test]
    fn a_keyed_service_above_the_local_engine_does_send_audio_out() {
        let rows = chain(&[("groq", true), ("local", true)]);
        assert!(audio_departure(&rows, |id| id == "groq").is_some());
    }

    #[test]
    fn a_service_without_a_key_is_not_a_service() {
        let rows = chain(&[("groq", true), ("local", true)]);
        assert!(audio_departure(&rows, |_| false).is_none());
    }

    #[test]
    fn a_switched_off_local_engine_does_not_end_the_walk() {
        // Switching the local engine off is how a user says "always use a
        // service", and the row below it is then genuinely reached.
        let rows = chain(&[("local", false), ("groq", true)]);
        assert!(audio_departure(&rows, |id| id == "groq").is_some());
    }

    #[test]
    fn an_empty_or_silent_chain_claims_nothing() {
        assert!(audio_departure(&[], |_| true).is_none());
        let off = chain(&[("groq", false), ("local", false)]);
        assert!(audio_departure(&off, |_| true).is_none());
    }
}

#[cfg(test)]
mod provider_page_tests {
    use std::{cell::RefCell, rc::Rc, time::Duration};

    use i_slint_backend_testing::ElementHandle;
    use slint::{
        ComponentHandle, LogicalPosition, LogicalSize,
        platform::{PointerEventButton, WindowEvent},
    };

    use crate::{SettingsWindow, localization::UiLocale, visual_gallery};

    fn page(index: i32, size: LogicalSize) -> (SettingsWindow, Rc<RefCell<crate::AppState>>) {
        let settings = SettingsWindow::new().unwrap();
        let state = Rc::new(RefCell::new(visual_gallery::state()));
        settings.set_active_page(index);
        settings.show().unwrap();
        settings.window().set_size(size);
        (settings, state)
    }

    #[test]
    fn a_dragged_provider_lands_on_the_row_under_the_pointer() {
        i_slint_backend_testing::init_no_event_loop();
        let (settings, state) = page(4, LogicalSize::new(1000.0, 1400.0));
        slint::select_bundled_translation("ru").unwrap();
        state.borrow_mut().ui_locale = UiLocale::Russian;
        super::sync_providers(&settings.as_weak(), &state);
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        let moves = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&moves);
        settings.on_move_provider(move |from, to| seen.borrow_mut().push((from, to)));
        let label = "Переместить элемент вверх или вниз";
        let centres = ElementHandle::find_by_accessible_label(&settings, label)
            .map(|grip| {
                let (at, size) = (grip.absolute_position(), grip.size());
                LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0)
            })
            .collect::<Vec<_>>();
        let speech = state.borrow().transcription_chain.len();
        assert!(centres.len() > speech, "both lists are on the page");
        let gaps = centres[..speech]
            .windows(2)
            .map(|pair| pair[1].y - pair[0].y)
            .collect::<Vec<_>>();
        assert!(
            gaps.iter().any(|gap| (gap - gaps[0]).abs() > 4.0),
            "the rows of this test differ in height: {gaps:?}"
        );
        let drag = |from: usize, to: LogicalPosition| {
            let send = |event| {
                settings.window().dispatch_event(event);
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
            };
            let start = centres[from];
            let button = PointerEventButton::Left;
            send(WindowEvent::PointerMoved { position: start });
            send(WindowEvent::PointerPressed {
                position: start,
                button,
            });
            for step in 1..=20 {
                let part = step as f32 / 20.0;
                send(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(start.x, start.y + (to.y - start.y) * part),
                });
            }
            send(WindowEvent::PointerReleased {
                position: to,
                button,
            });
        };
        for from in 0..speech {
            for (to, centre) in centres[..speech].iter().enumerate() {
                moves.borrow_mut().clear();
                drag(from, *centre);
                let expected = if from == to {
                    vec![]
                } else {
                    vec![(from as i32, to as i32)]
                };
                assert_eq!(*moves.borrow(), expected, "{from} to {to}");
            }
        }
        // Past the end of its own list the last row counts.
        moves.borrow_mut().clear();
        drag(0, centres[speech]);
        assert_eq!(*moves.borrow(), [(0, speech as i32 - 1)]);

        // A quick hand: the whole gesture arrives before anything is drawn.
        for (from, to, reached) in [
            (0, 3, 3),
            (4, 1, 1),
            (1, speech + 1, speech - 1),
            (speech + 2, 1, speech),
        ] {
            moves.borrow_mut().clear();
            let button = PointerEventButton::Left;
            let (start, end) = (centres[from], centres[to]);
            for event in [
                WindowEvent::PointerMoved { position: start },
                WindowEvent::PointerPressed {
                    position: start,
                    button,
                },
                WindowEvent::PointerMoved { position: end },
                WindowEvent::PointerReleased {
                    position: end,
                    button,
                },
            ] {
                settings.window().dispatch_event(event);
            }
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
            assert_eq!(*moves.borrow(), [(from as i32, reached as i32)]);
        }
        slint::select_bundled_translation("en").unwrap();
    }

    #[test]
    fn the_answers_to_a_deleting_question_stay_inside_the_window() {
        i_slint_backend_testing::init_no_event_loop();
        // The narrowest window that shows a page without panning. A page ends
        // 40 before the window does.
        let (settings, state) = page(2, LogicalSize::new(940.0, 1700.0));
        for locale in UiLocale::ALL {
            if locale == UiLocale::System {
                continue;
            }
            let code = locale.code();
            slint::select_bundled_translation(code).unwrap();
            state.borrow_mut().ui_locale = locale;
            crate::settings_view::sync_action_settings(&settings.as_weak(), &state);
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
            let button = |message: &str| {
                let label = visual_gallery::in_language(code, message);
                ElementHandle::find_by_accessible_label(&settings, &label)
                    .next()
                    .unwrap_or_else(|| panic!("{code}: {label} is not on the page"))
            };
            let right_edge =
                |button: &ElementHandle| button.absolute_position().x + button.size().width;
            let ends = |message| {
                let edge = right_edge(&button(message));
                assert!(
                    (edge - 900.0).abs() < 1.0,
                    "{code}: {message} ends at {edge}"
                );
            };
            ends("Delete now");
            button("Delete now").invoke_accessible_default_action();
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
            ends("No");
            button("Yes");
            button("No").invoke_accessible_default_action();
        }
        slint::select_bundled_translation("en").unwrap();
    }

    #[test]
    fn the_smallest_window_leaves_room_for_every_list() {
        i_slint_backend_testing::init_no_event_loop();
        let (settings, state) = page(4, LogicalSize::new(520.0, 420.0));
        for locale in UiLocale::ALL {
            if locale == UiLocale::System {
                continue;
            }
            slint::select_bundled_translation(locale.code()).unwrap();
            state.borrow_mut().ui_locale = locale;
            crate::settings_view::sync_models(&settings.as_weak(), &state);
            crate::settings_view::sync_history(&settings.as_weak(), &state);
            crate::settings_view::sync_action_settings(&settings.as_weak(), &state);
            super::sync_providers(&settings.as_weak(), &state);
            for (index, shown) in [
                (
                    3,
                    SettingsWindow::get_models_scroll_shown_height as fn(&_) -> f32,
                ),
                (4, SettingsWindow::get_providers_scroll_shown_height),
                (6, SettingsWindow::get_history_scroll_shown_height),
                (8, SettingsWindow::get_hotkeys_scroll_shown_height),
            ] {
                settings.set_active_page(index);
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
                let height = shown(&settings);
                // Topline, footer and the space above a page take 196.
                assert!(
                    (36.0..=224.0).contains(&height),
                    "{} page {index}: {height}",
                    locale.code()
                );
            }
        }
        slint::select_bundled_translation("en").unwrap();
    }
}
