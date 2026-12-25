//! The third list on the Providers page: the services and the local model that
//! rewrite text. What it shares with the other two lists is in
//! `providers_view`.

use std::{cell::RefCell, rc::Rc};

use rust_app_core::rewrite_services::{
    ANTHROPIC, CUSTOM, GEMINI, LOCAL, OPENAI, default_model, first_usable, is_this_computer,
    is_usable, model_of, needs_key, server_name, service_address,
};
use rust_protocol::{
    RequestId, RewriteProviderEntry, RewriteProviderStatus, TranslationFailureKind,
    TranslationWorkerCommand,
};
use slint::{ModelRc, VecModel};

use crate::{
    AppState, MenuOption, ProviderRow, SettingsWindow,
    localization::{UiLocale, UiText, active_locale, render, text},
    providers_view::{Kind, SaveRefused, draft_key, split_row_id, sync_providers},
    settings_projection::{qualified_row_id, row_state_localized},
    settings_view::set_status_problem,
    worker_supervisor::Workers,
};

/// More rows than a person reads. Typing a part of the name narrows the list.
const MENU_LIMIT: usize = 150;

pub(crate) fn display_name(id: &str, locale: UiLocale) -> String {
    match id {
        LOCAL => text(locale, UiText::ThisComputer),
        OPENAI => "OpenAI",
        ANTHROPIC => "Anthropic Claude",
        GEMINI => "Google Gemini",
        CUSTOM => text(locale, UiText::CustomProvider),
        other => other,
    }
    .to_owned()
}

/// The first service on the way of a text that is not on this computer, or
/// `None` when the text stays here. A program on this computer can fail, and
/// then the next row is asked.
pub(crate) fn destination(
    chain: &[RewriteProviderEntry],
    keyed: impl Fn(&str) -> bool,
) -> Option<String> {
    chain
        .iter()
        .filter(|entry| is_usable(entry, &keyed))
        .take_while(|entry| entry.id != LOCAL)
        .find_map(
            |entry| match (entry.id.as_str(), entry.endpoint.as_deref()) {
                (CUSTOM, Some(address)) if is_this_computer(address) => None,
                (CUSTOM, Some(address)) => server_name(address),
                (id, _) => Some(display_name(id, UiLocale::English)),
            },
        )
}

/// The sentence for a failure that names the service.
pub(crate) const fn failure_text(kind: &TranslationFailureKind) -> Option<UiText> {
    Some(match kind {
        TranslationFailureKind::Credential => UiText::TranslationProviderCredential,
        TranslationFailureKind::Misconfigured => UiText::TranslationProviderMisconfigured,
        TranslationFailureKind::QuotaExhausted => UiText::TranslationProviderQuota,
        TranslationFailureKind::RateLimited => UiText::TranslationProviderRateLimited,
        TranslationFailureKind::Timeout => UiText::TranslationProviderTimeout,
        TranslationFailureKind::Unavailable => UiText::TranslationProviderUnavailable,
        TranslationFailureKind::EmptyResponse => UiText::RewriteNoText,
        _ => return None,
    })
}

pub(crate) fn rows(
    chain: &[RewriteProviderEntry],
    statuses: &[RewriteProviderStatus],
    locale: UiLocale,
) -> Vec<ProviderRow> {
    let keyed = |id: &str| {
        statuses
            .iter()
            .any(|status| status.id == id && status.has_credential)
    };
    let local = chain
        .iter()
        .position(|entry| entry.id == LOCAL && entry.enabled);
    let first = first_usable(chain, keyed);
    chain
        .iter()
        .enumerate()
        .map(|(position, entry)| {
            let status = statuses.iter().find(|status| status.id == entry.id);
            row(
                entry,
                status,
                local.is_some_and(|local| position > local),
                first == Some(position),
                locale,
            )
        })
        .collect()
}

fn row(
    entry: &RewriteProviderEntry,
    status: Option<&RewriteProviderStatus>,
    unreachable: bool,
    in_use: bool,
    locale: UiLocale,
) -> ProviderRow {
    let has_key = status.is_some_and(|status| status.has_credential);
    let hint = status
        .and_then(|status| status.credential_hint.clone())
        .unwrap_or_default();
    let failure = status.and_then(|status| status.failure.as_ref());
    // `row_state_localized` tells the classes apart by the words of a worker.
    let trouble = match failure {
        Some(TranslationFailureKind::Credential) => "Key refused",
        Some(_) => "Unavailable",
        None => "",
    };
    let (state, tone) = row_state_localized(
        entry.enabled,
        &entry.id,
        has_key || !needs_key(entry),
        trouble,
        unreachable,
        in_use,
        locale,
    );
    let about = match entry.id.as_str() {
        LOCAL => text(locale, UiText::RunsOnComputer),
        OPENAI | ANTHROPIC | GEMINI => text(locale, UiText::RewriteServiceAbout),
        CUSTOM => text(locale, UiText::RewriteOwnServerAbout),
        _ => text(locale, UiText::UnknownService),
    };
    let server = entry.endpoint.as_deref().and_then(server_name);
    let detail = match failure.and_then(failure_text) {
        Some(sentence) => render(
            locale,
            sentence,
            &[("provider", &display_name(&entry.id, locale))],
        ),
        None if has_key => {
            let server = server.map_or_else(String::new, |server| format!(" · {server}"));
            render(
                locale,
                UiText::KeyDetail,
                &[
                    ("hint", &hint),
                    ("extra", &server),
                    ("about", model_of(entry)),
                ],
            )
        }
        None => match server {
            Some(server) if !needs_key(entry) => format!("{server} · {}", model_of(entry)),
            _ => about.to_owned(),
        },
    };
    ProviderRow {
        id: qualified_row_id("rewrite", &entry.id).into(),
        section: "REWRITE".into(),
        title: display_name(&entry.id, locale).into(),
        detail: detail.into(),
        enabled: entry.enabled,
        available: is_usable(entry, |_| has_key),
        needs_key: needs_key(entry),
        key_hint: hint.into(),
        field_label: if entry.id == CUSTOM {
            text(locale, UiText::Endpoint)
        } else {
            ""
        }
        .into(),
        field_value: entry.endpoint.clone().unwrap_or_default().into(),
        state: state.into(),
        tone: tone.into(),
        unreachable,
    }
}

/// The form of one service, checked and ready to be stored.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Checked {
    /// `None` keeps the stored key.
    pub secret: Option<String>,
    pub address: Option<String>,
    /// `None` follows the default model of this version.
    pub model: Option<String>,
}

/// Whether an empty key field will do for this address. `has_key` says that a
/// key is stored, not that the row can do without one.
fn key_for(
    stored: &RewriteProviderEntry,
    has_key: bool,
    address: Option<&str>,
) -> Result<(), SaveRefused> {
    let here = stored.id == CUSTOM && address.is_some_and(is_this_computer);
    // A key stored for a program on this computer says that the program asks
    // for one, and the new address would silently go without it.
    let program_wants_key = has_key && !needs_key(stored);
    if (has_key && address == stored.endpoint.as_deref()) || (here && !program_wants_key) {
        Ok(())
    } else if has_key {
        // A stored key goes only to the server it was entered for.
        Err(SaveRefused::KeyForNewAddress)
    } else {
        Err(SaveRefused::KeyRequired)
    }
}

pub(crate) fn check(
    stored: &RewriteProviderEntry,
    has_key: bool,
    secret: &str,
    address: &str,
    model: &str,
) -> Result<Checked, SaveRefused> {
    let own_server = stored.id == CUSTOM;
    let address = own_server
        .then(|| service_address(address).ok_or(SaveRefused::InvalidAddress))
        .transpose()?;
    let secret = secret.trim();
    if secret.is_empty() {
        key_for(stored, has_key, address.as_deref())?;
    }
    let model = model.trim();
    if own_server && model.is_empty() {
        return Err(SaveRefused::FieldRequired("Model".to_owned()));
    }
    Ok(Checked {
        secret: (!secret.is_empty()).then(|| secret.to_owned()),
        address,
        model: (!model.is_empty() && model != default_model(&stored.id)).then(|| model.to_owned()),
    })
}

/// Reads the open form. `key_stored` says that this form has already stored its
/// key and only the settings were not saved.
pub(crate) fn check_form(
    state: &AppState,
    id: &str,
    key_stored: bool,
) -> Result<Checked, SaveRefused> {
    let (Some(stored), Some(draft)) = (
        entry(state, id),
        state.provider_drafts.get(&draft_key(Kind::Rewrite, id)),
    ) else {
        return Err(SaveRefused::KeyRequired);
    };
    let mut stored = stored.clone();
    if key_stored {
        stored.endpoint = service_address(&draft.extra);
    }
    check(
        &stored,
        key_stored || has_stored_key(state, id),
        &draft.secret,
        &draft.extra,
        &draft.model,
    )
}

fn has_stored_key(state: &AppState, id: &str) -> bool {
    state
        .rewrite_providers
        .iter()
        .any(|status| status.id == id && status.has_credential)
}

fn entry<'a>(state: &'a AppState, id: &str) -> Option<&'a RewriteProviderEntry> {
    state.rewrite_chain.iter().find(|entry| entry.id == id)
}

/// The key and the address to ask for the list of models with.
fn list_source(state: &AppState, id: &str) -> Result<(Option<String>, Option<String>), UiText> {
    let Some(stored) = entry(state, id) else {
        return Err(UiText::ProviderKeyRequired);
    };
    let Some(draft) = state.provider_drafts.get(&draft_key(Kind::Rewrite, id)) else {
        // The form has just been saved, and the key with it.
        return Ok((None, stored.endpoint.clone()));
    };
    let address = if id == CUSTOM {
        Some(service_address(&draft.extra).ok_or(UiText::RewriteAddressInvalid)?)
    } else {
        stored.endpoint.clone()
    };
    let typed = draft.secret.trim();
    if typed.is_empty() {
        key_for(stored, has_stored_key(state, id), address.as_deref()).map_err(|refused| {
            match refused {
                SaveRefused::KeyForNewAddress => UiText::RewriteKeyForNewAddress,
                _ => UiText::ProviderKeyRequired,
            }
        })?;
    }
    Ok(((!typed.is_empty()).then(|| typed.to_owned()), address))
}

/// Asks a service which models the key can use. No text is sent.
pub(crate) fn request_models(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    row_id: &str,
) {
    let Some((Kind::Rewrite, id)) = split_row_id(row_id) else {
        return;
    };
    let source = list_source(&state.borrow(), id);
    let problem = match source {
        Ok((secret, endpoint)) => {
            let operation_id = RequestId::new();
            let sent = workers
                .translation
                .send(&TranslationWorkerCommand::ListRewriteModels {
                    operation_id,
                    provider_id: id.to_owned(),
                    endpoint,
                    secret,
                });
            state.borrow_mut().rewrite_models_request =
                sent.is_ok().then(|| (operation_id, id.to_owned()));
            sent.is_err().then_some(UiText::RewriteModelsFailed)
        }
        Err(problem) => Some(problem),
    };
    show_models(settings, state);
    if let Some(problem) = problem {
        show_form_problem(settings, state, id, problem);
    }
}

/// Takes the answer to `request_models`.
pub(crate) fn settle_models(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    operation_id: RequestId,
    id: &str,
    models: Vec<String>,
    failure: Option<&TranslationFailureKind>,
) {
    {
        let mut app = state.borrow_mut();
        if app
            .rewrite_models_request
            .as_ref()
            .is_none_or(|(expected, _)| *expected != operation_id)
        {
            return;
        }
        app.rewrite_models_request = None;
        app.rewrite_models.insert(id.to_owned(), models);
    }
    show_models(settings, state);
    let nothing = state.borrow().rewrite_models[id].is_empty();
    let problem = match failure {
        Some(TranslationFailureKind::Misconfigured) => Some(UiText::RewriteModelsFailed),
        Some(kind) => Some(failure_text(kind).unwrap_or(UiText::RewriteModelsFailed)),
        None => nothing.then_some(UiText::RewriteModelsFailed),
    };
    let form_is_open =
        problem.is_some_and(|problem| show_form_problem(settings, state, id, problem));
    // The key has just been stored and the form is closed. A list that an own
    // server does not have is no reason to worry anyone.
    if !form_is_open && failure == Some(&TranslationFailureKind::Credential) {
        let locale = active_locale(state.borrow().ui_locale);
        set_status_problem(
            settings,
            &render(
                locale,
                UiText::TranslationProviderCredential,
                &[("provider", &display_name(id, locale))],
            ),
        );
    }
}

/// The program that was asked for the list has ended.
pub(crate) fn abandon_models(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    let waiting = state.borrow_mut().rewrite_models_request.take();
    if let Some((_, id)) = waiting {
        show_models(settings, state);
        show_form_problem(settings, state, &id, UiText::RewriteModelsFailed);
    }
}

/// False when the form of this service is not open. An answer without a problem
/// leaves the form alone, which may show what saving it ran into.
fn show_form_problem(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    id: &str,
    problem: UiText,
) -> bool {
    let row_id = qualified_row_id("rewrite", id);
    let Some(settings) = settings
        .upgrade()
        .filter(|settings| settings.get_provider_editing().as_str() == row_id)
    else {
        return false;
    };
    let locale = active_locale(state.borrow().ui_locale);
    settings.set_provider_problem(
        render(locale, problem, &[("provider", &display_name(id, locale))]).into(),
    );
    settings.set_provider_problem_for(row_id.into());
    true
}

/// Fills the list of models of the open form.
pub(crate) fn show_models(settings: &slint::Weak<SettingsWindow>, state: &Rc<RefCell<AppState>>) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let editing = settings.get_provider_editing();
    let state = state.borrow();
    let Some((Kind::Rewrite, id)) = split_row_id(&editing) else {
        return;
    };
    let typed = state
        .provider_drafts
        .get(&draft_key(Kind::Rewrite, id))
        .map_or("", |draft| draft.model.trim());
    let known = state.rewrite_models.get(id).map_or(&[][..], Vec::as_slice);
    let options: Vec<_> = matching(known, typed)
        .into_iter()
        .map(|model| MenuOption {
            value: model.into(),
            label: model.into(),
            ..MenuOption::default()
        })
        .collect();
    settings.set_provider_models(ModelRc::new(VecModel::from(options)));
    settings.set_provider_models_loading(
        state
            .rewrite_models_request
            .as_ref()
            .is_some_and(|(_, waiting)| waiting == id),
    );
}

/// A part of a name narrows the list. A whole name does not: the user opens the
/// list to choose another one.
fn matching<'a>(models: &'a [String], typed: &str) -> Vec<&'a str> {
    let typed = typed.to_lowercase();
    let whole = models.iter().any(|model| model.to_lowercase() == typed);
    let narrowed: Vec<&str> = models
        .iter()
        .map(String::as_str)
        .filter(|model| whole || model.to_lowercase().contains(&typed))
        .take(MENU_LIMIT)
        .collect();
    if narrowed.is_empty() {
        return models.iter().map(String::as_str).take(MENU_LIMIT).collect();
    }
    narrowed
}

/// The models of one server mean nothing at another address.
pub(crate) fn forget_models_of_other_address(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    row_id: &str,
    address: &str,
) {
    if split_row_id(row_id) != Some((Kind::Rewrite, CUSTOM)) {
        return;
    }
    {
        let mut app = state.borrow_mut();
        let same = app
            .provider_drafts
            .get(&draft_key(Kind::Rewrite, CUSTOM))
            .is_none_or(|draft| service_address(&draft.extra) == service_address(address));
        if same {
            return;
        }
        app.rewrite_models.remove(CUSTOM);
        app.rewrite_models_request
            .take_if(|(_, waiting)| waiting == CUSTOM);
    }
    show_models(settings, state);
}

/// Keeps the typed name of the model.
pub(crate) fn edit_model(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    row_id: &str,
    model: &str,
) {
    if let Some((Kind::Rewrite, id)) = split_row_id(row_id) {
        state
            .borrow_mut()
            .provider_drafts
            .edit_model(draft_key(Kind::Rewrite, id), model);
        show_models(settings, state);
    }
}

/// Sends the arranged list to the worker. The worker answers with the keys.
pub(crate) fn send_chain(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) -> bool {
    let providers = state.borrow().rewrite_chain.clone();
    let sent = workers
        .translation
        .send(&TranslationWorkerCommand::SetRewriteProviders { providers });
    if let Err(error) = &sent {
        set_status_problem(
            settings,
            &render(
                active_locale(state.borrow().ui_locale),
                UiText::RewriteOrderFailed,
                &[("error", &error.to_string())],
            ),
        );
    }
    sent.is_ok()
}

/// Takes the keys and the last failures. A failure that is new is said aloud:
/// the local model may have done the work, and then nothing else tells the user
/// that the service did not.
pub(crate) fn set_statuses(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    statuses: Vec<RewriteProviderStatus>,
) {
    let locale = active_locale(state.borrow().ui_locale);
    let problem = statuses.iter().find_map(|status| {
        let known = state
            .borrow()
            .rewrite_providers
            .iter()
            .any(|known| known.id == status.id && known.failure == status.failure);
        let sentence = status.failure.as_ref().and_then(failure_text)?;
        (!known).then(|| {
            render(
                locale,
                sentence,
                &[("provider", &display_name(&status.id, locale))],
            )
        })
    });
    state.borrow_mut().rewrite_providers = statuses;
    sync_providers(settings, state);
    if let Some(problem) = problem {
        set_status_problem(settings, &problem);
    }
}

#[cfg(test)]
mod tests {
    use rust_app_core::rewrite_services::complete_chain;

    use super::*;

    fn stored(id: &str, endpoint: Option<&str>) -> RewriteProviderEntry {
        RewriteProviderEntry {
            id: id.to_owned(),
            enabled: true,
            model: None,
            endpoint: endpoint.map(str::to_owned),
        }
    }

    #[test]
    fn a_stored_key_may_stay_but_not_for_another_server() {
        let openai = stored(OPENAI, None);
        assert_eq!(
            check(&openai, true, " ", "", "gpt-6.3-astra"),
            Ok(Checked {
                secret: None,
                address: None,
                model: Some("gpt-6.3-astra".to_owned()),
            })
        );
        assert_eq!(
            check(&openai, false, " ", "", "gpt-6.3-astra"),
            Err(SaveRefused::KeyRequired)
        );
        let own = stored(CUSTOM, Some("https://openrouter.ai/api/v1"));
        assert!(check(&own, true, "", "https://openrouter.ai/api/v1/", "a/b").is_ok());
        assert_eq!(
            check(&own, true, "", "https://example.com/v1", "a/b"),
            Err(SaveRefused::KeyForNewAddress)
        );
    }

    #[test]
    fn a_program_on_this_computer_needs_no_key() {
        let new = stored(CUSTOM, None);
        let ollama = "http://localhost:11434";
        let checked = check(&new, false, "", ollama, "qwen").unwrap();
        assert_eq!(checked.secret, None);
        assert_eq!(
            checked.address.as_deref(),
            Some("http://localhost:11434/v1")
        );
        let mut own = stored(CUSTOM, checked.address.as_deref());
        own.model = checked.model;
        let shown = row(&own, None, false, true, UiLocale::English);
        assert!(shown.available && !shown.needs_key);
        assert_eq!(shown.detail, "localhost · qwen");
        assert_eq!(shown.state, "In use");
        // Away from this computer it needs one like every other service.
        assert_eq!(
            check(&own, false, "", "https://openrouter.ai/api/v1", "qwen"),
            Err(SaveRefused::KeyRequired)
        );
        // Another port is another program, and the first one had a key.
        let moved = "http://localhost:4001/v1";
        assert!(check(&own, false, "", moved, "qwen").is_ok());
        assert!(check(&own, true, "", ollama, "qwen").is_ok());
        assert_eq!(
            check(&own, true, "", moved, "qwen"),
            Err(SaveRefused::KeyForNewAddress)
        );
        assert!(check(&own, true, "key", moved, "qwen").is_ok());
    }

    #[test]
    fn an_own_server_needs_a_safe_address_and_a_model() {
        let own = stored(CUSTOM, None);
        assert_eq!(
            check(&own, false, "key", "http://example.com/v1", "m"),
            Err(SaveRefused::InvalidAddress)
        );
        assert_eq!(
            check(&own, false, "key", "https://example.com/v1", " "),
            Err(SaveRefused::FieldRequired("Model".to_owned()))
        );
        // The default model of a known service is not written down, so a newer
        // version can offer a newer one.
        let checked = check(&stored(OPENAI, None), false, "key", "", "gpt-6.2-sol").unwrap();
        assert_eq!(checked.model, None);
    }

    #[test]
    fn the_privacy_line_names_the_real_receiver() {
        let chain = |entry: RewriteProviderEntry| {
            let mut chain = vec![entry];
            chain.extend(complete_chain(&[]));
            chain
        };
        let to = |entry, keyed: bool| destination(&chain(entry), |_| keyed);
        assert_eq!(
            to(stored(ANTHROPIC, None), true).as_deref(),
            Some("Anthropic Claude")
        );
        assert_eq!(to(stored(ANTHROPIC, None), false), None);
        let own = |address| RewriteProviderEntry {
            model: Some("m".to_owned()),
            ..stored(CUSTOM, Some(address))
        };
        assert_eq!(
            to(own("https://openrouter.ai/api/v1"), true).as_deref(),
            Some("openrouter.ai")
        );
        assert_eq!(to(own("http://127.0.0.1:1234/v1"), true), None);
        // A program on this computer can fail, and the next row is a service.
        let mut mixed = vec![own("http://127.0.0.1:1234/v1"), stored(OPENAI, None)];
        mixed.push(stored(LOCAL, None));
        assert_eq!(destination(&mixed, |_| true).as_deref(), Some("OpenAI"));
        mixed.swap(1, 2);
        assert_eq!(destination(&mixed, |_| true), None);
    }

    #[test]
    fn a_part_of_a_name_narrows_the_list_and_a_whole_name_does_not() {
        let models = ["gpt-6.3-astra", "gpt-6.2-sol", "o3"].map(str::to_owned);
        assert_eq!(matching(&models, "Astra"), ["gpt-6.3-astra"]);
        assert_eq!(matching(&models, "o3").len(), 3);
        assert_eq!(matching(&models, "").len(), 3);
        assert_eq!(matching(&models, "unknown").len(), 3);
    }
}
