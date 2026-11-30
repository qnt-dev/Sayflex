use super::*;
use crate::glossary::GlossaryStore;
use rust_protocol::{GlossaryEntryDraft, GlossaryOrigin, PhysicalRect, SourceContext};

const DOCUMENT: &str = "GGBEE keyboard";
const APPROVED: &str = "El teclado responde.";
const RUSSIAN: &str = "Клавиатура откликается.";

fn context(document: &str) -> SourceContext {
    SourceContext {
        document_name: Some(document.into()),
        ..Default::default()
    }
}

fn glossary(entries: &[(&str, &str)]) -> (tempfile::TempDir, GlossaryStore) {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
    for &(phrase, translation) in entries {
        let draft = GlossaryEntryDraft {
            source_phrase: phrase.into(),
            approved_translation: translation.into(),
            source_language: TranslationLanguage::Spanish,
            target_language: TranslationLanguage::Russian,
            context: context(DOCUMENT),
            example: phrase.into(),
            origin: GlossaryOrigin::Corrected,
        };
        store.save(draft, 1).unwrap();
    }
    (tmp, store)
}

fn block(text: &str) -> ScreenTextBlock {
    ScreenTextBlock {
        block_id: "ocr-review".into(),
        source_text: text.into(),
        bounds: PhysicalRect {
            x: 0,
            y: 0,
            width: 640,
            height: 40,
        },
        quad: None,
        fragments: vec![],
        fragment_quads: vec![],
        confidence_milli: 990,
        ocr_readings_disagree: false,
    }
}

fn completed(text: &str) -> TranslatedScreenBlock {
    TranslatedScreenBlock {
        block_id: "ocr-review".into(),
        translated_text: text.into(),
        completion: BlockCompletion::Completed,
        failure_message: None,
    }
}

fn prepare(store: &GlossaryStore, block: &ScreenTextBlock) -> CompactRow {
    let matches = store.ranked_matches(
        &block.source_text,
        TranslationLanguage::Spanish,
        TranslationLanguage::Russian,
        &context(DOCUMENT),
    );
    prepare_row(block, matches)
}

#[test]
fn translates_only_neighbors_and_preserves_separators_and_block_id() {
    let (_tmp, store) = glossary(&[(APPROVED, RUSSIAN)]);
    let block = block("Todo funciona.  El teclado responde.\nFaltan 2 teclas.");
    let CompactRow::Sentences(plan) = prepare(&store, &block) else {
        panic!("expected an approved sentence between two untranslated neighbors")
    };
    let mut calls = Vec::new();
    let result = plan
        .translate(&block, |fragment| {
            calls.push(fragment.to_owned());
            Ok(completed(match fragment {
                "Todo funciona." => "Всё работает.",
                "Faltan 2 teclas." => "Не хватает 2 клавиш.",
                _ => panic!("unexpected model input {fragment:?}"),
            }))
        })
        .unwrap();
    assert_eq!(calls, ["Todo funciona.", "Faltan 2 teclas."]);
    assert_eq!(result.block_id, block.block_id);
    assert_eq!(result.completion, BlockCompletion::Completed);
    assert_eq!(
        result.translated_text,
        "Всё работает.  Клавиатура откликается.\nНе хватает 2 клавиш."
    );
}

#[test]
fn rejects_a_changed_number_or_path_in_an_approved_sentence() {
    let phrase = "Guarda 25 archivos en /tmp/build ahora.";
    let block = block(&format!("Todo funciona. {phrase}"));
    for translation in [
        "Сохрани 52 файла в /tmp/build сейчас.",
        "Сохрани 25 файлов в /tmp/test сейчас.",
    ] {
        let (_tmp, store) = glossary(&[(phrase, translation)]);
        let CompactRow::Fixed(result) = prepare(&store, &block) else {
            panic!("expected immediate rejection of {translation:?}")
        };
        assert_eq!(result.block_id, block.block_id);
        assert_eq!(result.completion, BlockCompletion::Failed);
        assert!(result.translated_text.is_empty());
        assert_eq!(
            result.failure_message.as_deref(),
            Some("protected_values_changed")
        );
    }
}

#[test]
fn ignores_entries_for_other_contexts_language_pairs_and_partial_sentences() {
    use TranslationLanguage::{English, Russian, Spanish};

    let (_tmp, store) = glossary(&[(APPROVED, RUSSIAN)]);
    for (source, document, from, to) in [
        (
            "Bien. El teclado responde.",
            "Other document",
            Spanish,
            Russian,
        ),
        ("Bien. El teclado responde.", DOCUMENT, Spanish, English),
        ("Bien. El teclado responde.", DOCUMENT, English, Russian),
        (
            "Bien. Dicen que El teclado responde.",
            DOCUMENT,
            Spanish,
            Russian,
        ),
        (
            "Bien. El teclado responde tarde.",
            DOCUMENT,
            Spanish,
            Russian,
        ),
    ] {
        let block = block(source);
        let matches = store.ranked_matches(source, from, to, &context(document));
        assert!(
            matches!(prepare_row(&block, matches), CompactRow::Plain),
            "{source}"
        );
    }
}

#[test]
fn drops_the_entire_output_if_a_neighbor_loses_a_number() {
    let (_tmp, store) = glossary(&[(APPROVED, RUSSIAN)]);
    let block = block("El teclado responde. Faltan 2 teclas.");
    let CompactRow::Sentences(plan) = prepare(&store, &block) else {
        panic!("expected a mix of approved and untranslated sentences")
    };
    let result = plan
        .translate(&block, |fragment| {
            assert_eq!(fragment, "Faltan 2 teclas.");
            Ok(completed("Не хватает клавиш."))
        })
        .unwrap();
    assert_eq!(result.block_id, block.block_id);
    assert_eq!(result.completion, BlockCompletion::Failed);
    assert!(result.translated_text.is_empty());
}

#[test]
fn assembles_two_approved_sentences_without_calling_the_engine() {
    let (_tmp, store) = glossary(&[(APPROVED, RUSSIAN), ("Todo funciona.", "Всё работает.")]);
    let block = block("El teclado responde.  Todo funciona.");
    let result = match prepare(&store, &block) {
        CompactRow::Fixed(result) => result,
        CompactRow::Sentences(plan) => plan
            .translate(&block, |_| panic!("all sentences are already approved"))
            .unwrap(),
        _ => panic!("expected two approved sentences"),
    };
    assert_eq!(result.block_id, block.block_id);
    assert_eq!(result.completion, BlockCompletion::Completed);
    assert_eq!(
        result.translated_text,
        "Клавиатура откликается.  Всё работает."
    );
}
