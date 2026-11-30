use super::tests::{completed, draft, row};
use super::*;
use crate::glossary::GlossaryStore;
use TranslationLanguage::{English, Russian, Spanish};
use rust_protocol::{GlossaryEntryDraft, GlossaryOrigin};

#[test]
fn physical_key_press_restores_only_the_translated_key_in_both_screen_routes() {
    let model = "Откройте настройки и сохраните профиль. Нажмите Войти.";
    let expected = "Откройте настройки и сохраните профиль. Нажмите Enter.";
    for (from, source) in [
        (Spanish, "Abre Settings y guarda el perfil. Pulsa Enter."),
        (English, "Open Settings and save the profile. Press Enter."),
    ] {
        let block = row(source);
        let CompactRow::Masked(plan) = prepare_row_for_pair(&block, [], from, Russian) else {
            panic!("expected to restore the key after translating {source:?}");
        };
        assert_eq!(plan.input, source);
        let result = plan.restore(completed(model));
        assert_eq!(result.block_id, block.block_id);
        assert_eq!(result.completion, BlockCompletion::Completed);
        assert_eq!(result.translated_text, expected);
        assert_eq!(plan.restore(completed(expected)).translated_text, expected);
    }
}

#[test]
fn physical_key_press_skips_verbs_buttons_chords_and_other_language_routes() {
    for (from, to, source) in [
        (English, Russian, "Enter your PIN."),
        (English, Russian, "Press to enter your PIN."),
        (English, Russian, "Press the Enter button."),
        (English, Russian, "Press Ctrl+Enter."),
        (English, Russian, "Press Enter.exe."),
        (Spanish, Russian, "Pulsa el botón Entrar."),
        (Spanish, Russian, "Pulsa Ctrl+Enter."),
        (Spanish, English, "Pulsa Enter."),
        (TranslationLanguage::French, Russian, "Press Enter."),
    ] {
        assert!(
            matches!(
                prepare_row_for_pair(&row(source), [], from, to),
                CompactRow::Plain
            ),
            "{source} ({from:?} to {to:?})"
        );
    }
}

#[test]
fn physical_key_press_keeps_both_neighbors_and_requires_corresponding_sentences() {
    let source = "Open the dialog. Press Enter. Save the profile.";
    let CompactRow::Masked(plan) = prepare_row_for_pair(&row(source), [], English, Russian) else {
        panic!("expected the separate key instruction");
    };
    let model = "Откройте диалог. Нажмите Войти. Сохраните профиль.";
    assert_eq!(
        plan.restore(completed(model)).translated_text,
        "Откройте диалог. Нажмите Enter. Сохраните профиль."
    );
    let merged = "Откройте диалог и нажмите Войти. Сохраните профиль.";
    assert_eq!(plan.restore(completed(merged)).translated_text, merged);
}

#[test]
fn physical_key_press_recovers_a_complete_instruction_when_its_russian_output_is_corrupted() {
    for (from, source, model, expected) in [
        (English, "Press Tab.", "Вкл. Пресс-пресс.", "Нажмите Tab."),
        (Spanish, "Pulsa Tab.", "Вкл. Пресс-пресс.", "Нажмите Tab."),
        (English, "Press Shift.", "Пресс-моеть.", "Нажмите Shift."),
        (
            English,
            "Press Page Up.",
            "Нажмите Страницу Вверх.",
            "Нажмите Page Up.",
        ),
        (
            Spanish,
            "No pulses Enter todavía.",
            "Не нажимай Войти.",
            "Пока не нажимайте Enter.",
        ),
        (
            English,
            "Do not press Enter yet.",
            "Не нажимайте Введите еще.",
            "Пока не нажимайте Enter.",
        ),
    ] {
        let block = row(source);
        let CompactRow::Masked(plan) = prepare_row_for_pair(&block, [], from, Russian) else {
            panic!("expected to repair the observed model output for {source:?}");
        };
        assert_eq!(plan.input, source);
        let result = plan.restore(completed(model));
        assert_eq!(result.block_id, block.block_id);
        assert_eq!(result.completion, BlockCompletion::Completed);
        assert_eq!(result.translated_text, expected, "{source}");
    }
}

#[test]
fn physical_key_press_keeps_correctly_translated_key_names_and_their_purpose() {
    for (from, source, expected) in [
        (Spanish, "Pulsa la tecla Enter.", "Нажмите клавишу Enter."),
        (
            English,
            "Press Enter to continue.",
            "Нажмите Enter, чтобы продолжить.",
        ),
        (English, "Press Escape.", "Нажмите Escape."),
    ] {
        let output = match prepare_row_for_pair(&row(source), [], from, Russian) {
            CompactRow::Masked(plan) => {
                assert_eq!(plan.input, source);
                plan.restore(completed(expected))
            }
            CompactRow::Plain => completed(expected),
            _ => panic!("unexpected transformation before translating {source:?}"),
        };
        assert_eq!(output.completion, BlockCompletion::Completed);
        assert_eq!(output.translated_text, expected, "{source}");
    }
}

#[test]
fn physical_key_press_cannot_accept_changed_numbers_or_paths_in_the_neighbor() {
    let block = row(r"Open 12 files in C:\Tools. Press Enter.");
    let CompactRow::Masked(plan) = prepare_row_for_pair(&block, [], English, Russian) else {
        panic!("expected the physical key instruction");
    };
    for changed in [
        r"Откройте 21 файл в C:\Tools. Нажмите Войти.",
        r"Откройте 12 файлов в C:\Other. Нажмите Войти.",
    ] {
        let result = plan.restore(completed(changed));
        assert_eq!(result.completion, BlockCompletion::Failed);
        assert_eq!(
            result.failure_message.as_deref(),
            Some("protected_values_changed")
        );
        assert!(result.translated_text.is_empty());
    }
}

#[test]
fn physical_key_press_preserves_a_confirmed_sentence_in_the_same_block() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
    let entry = store
        .save(
            GlossaryEntryDraft {
                origin: GlossaryOrigin::Confirmed,
                ..draft(
                    "Pulsa Enter.",
                    "Подтвердите выбор клавишей ввода.",
                    "keyboard",
                )
            },
            1,
        )
        .unwrap();
    let block = row("Guarda el perfil. Pulsa Enter.");
    let matches = store.ranked_matches(&block.source_text, Spanish, Russian, &entry.context);
    let CompactRow::Sentences(plan) = prepare_row_for_pair(&block, matches, Spanish, Russian)
    else {
        panic!("the approved sentence must bypass the model");
    };
    let result = plan
        .translate(&block, |fragment| {
            assert_eq!(fragment, "Guarda el perfil.");
            Ok(completed("Сохраните профиль."))
        })
        .unwrap();
    assert_eq!(result.completion, BlockCompletion::Completed);
    assert_eq!(
        result.translated_text,
        "Сохраните профиль. Подтвердите выбор клавишей ввода."
    );
}
