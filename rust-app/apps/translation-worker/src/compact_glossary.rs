use rust_protocol::{
    BlockCompletion, GlossaryEntry, ScreenTextBlock, TranslatedScreenBlock, TranslationLanguage,
};
use rust_translation_engine::protected_values_match;

use super::glossary::phrase_ranges;
use std::ops::Range;

mod command_label;
mod key_press;

#[cfg(test)]
#[path = "compact_glossary/sentence_tests.rs"]
mod sentence_tests;

#[cfg(test)]
#[path = "compact_glossary/key_press_tests.rs"]
mod key_press_tests;

pub(super) enum CompactRow {
    Plain,
    Fixed(TranslatedScreenBlock),
    Masked(MaskedTerm),
    Sentences(SentencePlan),
}

pub(super) struct MaskedTerm {
    pub(super) input: String,
    source: String,
    replacements: Vec<Replacement>,
    localized_command: Option<ProgramCommand>,
    key_press: Option<key_press::KeyPress>,
}

struct Replacement {
    marker: String,
    target: String,
    source_span: Range<usize>,
}

struct ProgramCommand {
    filename: String,
    label: String,
    keyboard_transfer: bool,
}

fn reject(mut row: TranslatedScreenBlock) -> TranslatedScreenBlock {
    row.translated_text.clear();
    row.completion = BlockCompletion::Failed;
    row.failure_message = Some("protected_values_changed".into());
    row
}

impl MaskedTerm {
    pub(super) fn restore(&self, mut row: TranslatedScreenBlock) -> TranslatedScreenBlock {
        if row.completion != BlockCompletion::Completed {
            row.translated_text.clear();
            return row;
        }
        if let Some(text) = self.restore_text(std::mem::take(&mut row.translated_text)) {
            row.translated_text = text;
            row
        } else {
            reject(row)
        }
    }

    pub(super) fn restore_text(&self, mut translated: String) -> Option<String> {
        // Braced placeholders are exact protected values. Both Compact legs already
        // validate them before passing text to the next leg, including multiplicity.
        if !protected_values_match(&self.input, &translated) {
            return None;
        }
        for replacement in &self.replacements {
            let marker = &replacement.marker;
            let mut hits = translated.match_indices(marker.as_str());
            let Some((start, _)) = hits.next() else {
                return None;
            };
            let end = start + marker.len();
            let word_neighbor = |c: char| c.is_alphanumeric() || c == '_';
            if hits.next().is_some()
                || translated[..start].ends_with(word_neighbor)
                || translated[end..].starts_with(word_neighbor)
            {
                return None;
            }
            if replacement.target == "ПО"
                && matches!(
                    &self.source[replacement.source_span.clone()],
                    "el soft" | "el software"
                )
            {
                restore_neuter_software_predicate(&mut translated, end);
            }
            translated.replace_range(start..end, &replacement.target);
        }
        if !protected_values_match(&self.source, &translated) {
            return None;
        }
        if let Some(press) = &self.key_press
            && let Some(candidate) = press.restore(&translated)
            && protected_values_match(&self.source, &candidate)
        {
            translated = candidate;
        }
        if let Some(command) = &self.localized_command
            && let Some(span) =
                command_label::localized_label_range(&translated, &command.filename, &command.label)
        {
            let mut candidate = translated.clone();
            const DEVICE_GLOSS: &str = " (скачать на клавиатуру)";
            if command.keyboard_transfer && candidate[span.end..].starts_with(DEVICE_GLOSS) {
                candidate.replace_range(
                    span.end..span.end + DEVICE_GLOSS.len(),
                    " (передать на клавиатуру)",
                );
            }
            candidate.replace_range(span, &command.label);
            if protected_values_match(&self.source, &candidate) {
                translated = candidate;
            }
        }
        Some(translated)
    }
}

// A masked noun can make Compact choose a masculine predicate. In this
// construction the subject is the software abbreviation being restored.
fn restore_neuter_software_predicate(text: &mut String, marker_end: usize) {
    let suffix = &text[marker_end..];
    let predicate = suffix.strip_prefix(" и").unwrap_or(suffix);
    let predicate = predicate.strip_prefix(" несколько").unwrap_or(predicate);
    if let Some(after) = predicate.strip_prefix(" ограничен")
        && (after.is_empty() || after.starts_with(['.', ',', '!', '?', ';', ':']))
    {
        let predicate_end = text.len() - after.len();
        text.insert(predicate_end, 'о');
    }
}

fn checked(block: &ScreenTextBlock, text: String) -> TranslatedScreenBlock {
    if protected_values_match(&block.source_text, &text) {
        TranslatedScreenBlock {
            block_id: block.block_id.clone(),
            translated_text: text,
            completion: BlockCompletion::Completed,
            failure_message: None,
        }
    } else {
        failed_values(block)
    }
}

fn failed_values(block: &ScreenTextBlock) -> TranslatedScreenBlock {
    TranslatedScreenBlock {
        block_id: block.block_id.clone(),
        translated_text: String::new(),
        completion: BlockCompletion::Failed,
        failure_message: Some("protected_values_changed".into()),
    }
}

enum SentencePiece {
    Approved(String),
    Translate(Option<MaskedTerm>),
}

pub(super) struct SentencePlan {
    pieces: Vec<(Range<usize>, SentencePiece)>,
}

impl SentencePlan {
    pub(super) fn translate(
        &self,
        block: &ScreenTextBlock,
        mut translate: impl FnMut(&str) -> anyhow::Result<TranslatedScreenBlock>,
    ) -> anyhow::Result<TranslatedScreenBlock> {
        let source = &block.source_text;
        let mut assembled = String::new();
        let mut cursor = 0;
        for (span, piece) in &self.pieces {
            assembled.push_str(&source[cursor..span.start]);
            match piece {
                SentencePiece::Approved(target) => assembled.push_str(target),
                SentencePiece::Translate(mask) => {
                    let original = &source[span.clone()];
                    let mut row = if let Some(mask) = mask {
                        mask.restore(translate(&mask.input)?)
                    } else {
                        translate(original)?
                    };
                    anyhow::ensure!(
                        row.block_id == block.block_id,
                        "translation returned an unknown screen block id"
                    );
                    if row.completion != BlockCompletion::Completed {
                        row.translated_text.clear();
                        return Ok(row);
                    }
                    if row.translated_text.trim().is_empty() {
                        row.completion = BlockCompletion::Failed;
                        row.failure_message = Some("empty_response".into());
                        row.translated_text.clear();
                        return Ok(row);
                    }
                    if !protected_values_match(original, &row.translated_text) {
                        return Ok(reject(row));
                    }
                    assembled.push_str(row.translated_text.trim());
                }
            }
            cursor = span.end;
        }
        assembled.push_str(&source[cursor..]);
        Ok(checked(block, assembled))
    }
}

fn has_terminator(text: &str) -> bool {
    let content = text.trim_end_matches(['"', '\'', '»', '”', '’', ')', ']', '」', '』']);
    !content.ends_with("...") && content.ends_with(['.', '?', '!', '。', '！', '？'])
}

fn sentence_plan(
    block: &ScreenTextBlock,
    entries: &[&GlossaryEntry],
    label_source: Option<TranslationLanguage>,
) -> Option<CompactRow> {
    let lookup: std::collections::HashMap<_, _> = entries
        .iter()
        .copied()
        .filter(|entry| {
            has_terminator(&entry.source_phrase) && has_terminator(&entry.approved_translation)
        })
        .map(|entry| (entry.source_phrase.as_str(), entry))
        .collect();
    if lookup.is_empty() {
        return None;
    }
    let source = block.source_text.as_str();
    let mut pieces = Vec::new();
    let mut cursor = 0;
    let mut has_pending = false;
    let mut approved_text = String::new();
    let push_gap = |range: Range<usize>, pieces: &mut Vec<_>| {
        let gap = &source[range.clone()];
        let body = gap.trim();
        if body.is_empty() {
            return false;
        }
        let start = range.start + gap.len() - gap.trim_start().len();
        pieces.push((
            start..start + body.len(),
            SentencePiece::Translate(mask_for(body, entries, label_source)),
        ));
        true
    };
    for span in rust_translation_engine::compact_sentence_ranges(source) {
        let sentence = &source[span.clone()];
        let Some(entry) = lookup.get(sentence) else {
            continue;
        };
        // A bare initial or short title such as "Dr." is not an independent
        // clause even if the language-invariant segmenter finds a break.
        if sentence.ends_with('.')
            && !sentence.contains(char::is_whitespace)
            && sentence.trim_end_matches('.').chars().count() <= 3
        {
            continue;
        }
        if !protected_values_match(sentence, &entry.approved_translation) {
            return Some(CompactRow::Fixed(failed_values(block)));
        }
        has_pending |= push_gap(cursor..span.start, &mut pieces);
        if !has_pending {
            approved_text.push_str(&source[cursor..span.start]);
            approved_text.push_str(&entry.approved_translation);
        }
        cursor = span.end;
        pieces.push((
            span,
            SentencePiece::Approved(entry.approved_translation.clone()),
        ));
    }
    if pieces.is_empty() {
        return None;
    }
    has_pending |= push_gap(cursor..source.len(), &mut pieces);
    if has_pending {
        Some(CompactRow::Sentences(SentencePlan { pieces }))
    } else {
        approved_text.push_str(&source[cursor..]);
        Some(CompactRow::Fixed(checked(block, approved_text)))
    }
}

/// Candidates come from this block's lookup for the final language pair and scope,
/// most specific first. Exact replacement uses original bytes, including case.
pub(super) fn prepare_row_for_pair<'a>(
    block: &ScreenTextBlock,
    candidates: impl IntoIterator<Item = &'a GlossaryEntry>,
    from: TranslationLanguage,
    to: TranslationLanguage,
) -> CompactRow {
    let source = block.source_text.as_str();
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for entry in candidates {
        // Different scopes may define the same source phrase. Its first entry wins,
        // even when the winning translation is unsuitable for verbatim insertion.
        if !seen.insert(entry.source_phrase.to_lowercase()) {
            continue;
        }
        if source.trim() == entry.source_phrase.as_str() {
            return CompactRow::Fixed(checked(block, entry.approved_translation.clone()));
        }
        entries.push(entry);
    }
    let label_source = (to == TranslationLanguage::Russian).then_some(from);
    sentence_plan(block, &entries, label_source).unwrap_or_else(|| {
        mask_for(source, &entries, label_source).map_or(CompactRow::Plain, CompactRow::Masked)
    })
}

fn glossary_spans<'a>(
    source: &str,
    entries: impl IntoIterator<Item = &'a GlossaryEntry>,
    can_insert: impl Fn(&GlossaryEntry) -> bool,
) -> Vec<(Range<usize>, &'a str)> {
    // Overlapping entries own their ranges even when they cannot be inserted
    // verbatim. Bound the total number of placeholders and overlap checks.
    const MAX_MATCHES: usize = 128;
    let mut claims = entries
        .into_iter()
        .flat_map(|entry| {
            phrase_ranges(source, &entry.source_phrase).map(move |span| (span, entry))
        })
        .take(MAX_MATCHES + 1)
        .collect::<Vec<_>>();
    if claims.is_empty() || claims.len() > MAX_MATCHES {
        return Vec::new();
    }
    claims.sort_unstable_by_key(|(span, _)| span.start);
    let literals = rust_app_core::text_values::technical_literal_spans(source);
    let mut previous_end = 0;
    let mut spans = Vec::new();
    for (index, (span, entry)) in claims.iter().enumerate() {
        let overlaps = span.start < previous_end
            || claims
                .get(index + 1)
                .is_some_and(|(next, _)| next.start < span.end);
        previous_end = previous_end.max(span.end);
        if !overlaps
            && can_insert(entry)
            && entry
                .source_phrase
                .chars()
                .all(|c| c.is_alphabetic() || c == ' ')
            && !literals
                .iter()
                .any(|&(start, end)| span.start < end && start < span.end)
        {
            spans.push((span.clone(), entry.approved_translation.as_str()));
        }
    }
    spans
}

/// Text selections have no OCR layout or application scope. Reuse the same
/// inline glossary rules, without applying screen-specific command repairs.
pub(super) fn mask_selection(source: &str, entries: &[GlossaryEntry]) -> Option<MaskedTerm> {
    let spans = glossary_spans(source, entries, |entry| {
        let target = entry.approved_translation.as_str();
        (2..=10).contains(&target.chars().count()) && target.chars().all(char::is_uppercase)
    });
    let mask = make_mask(source, spans, None, None)?;
    // Reject a change to protected source values before sending it to a model.
    mask.restore_text(mask.input.clone()).map(|_| mask)
}
fn mask_for(
    source: &str,
    entries: &[&GlossaryEntry],
    label_source: Option<TranslationLanguage>,
) -> Option<MaskedTerm> {
    // Only confirmed indeclinable Russian abbreviations can be inserted
    // verbatim inside a machine-translated screen sentence.
    let mut spans = glossary_spans(source, entries.iter().copied(), |entry| {
        entry.target_language == TranslationLanguage::Russian
            && matches!(
                entry.approved_translation.as_str(),
                "ПО" | "ОЗУ" | "ПЗУ" | "МФУ" | "ЧПУ" | "ЭБУ"
            )
    });
    if !spans.is_empty() {
        let mut probe = source.to_owned();
        for (span, target) in spans.iter().rev() {
            probe.replace_range(span.clone(), target);
        }
        if !protected_values_match(source, &probe) {
            spans.clear();
        }
    }
    let key_press = label_source
        .and_then(|lang| key_press::KeyPress::recognize(source, lang))
        .filter(|press| {
            !entries.iter().any(|entry| {
                phrase_ranges(source, &entry.source_phrase).any(|span| {
                    span.start < press.source_sentence.end && press.source_sentence.start < span.end
                })
            })
        });
    let mut localized_command = None;
    if label_source == Some(TranslationLanguage::Spanish)
        && let Some(command) = command_label::command_label(source)
    {
        let span = command.word;
        let label = &source[span.clone()];
        let claimed = entries.iter().any(|entry| {
            entry.source_phrase.eq_ignore_ascii_case(label)
                || phrase_ranges(source, &entry.source_phrase)
                    .any(|matched| matched.start < span.end && span.start < matched.end)
        });
        if !claimed {
            // Do not insert a marker in an existing filename, URL or braced placeholder.
            let mut probe = source.to_owned();
            probe.replace_range(span.clone(), "");
            if protected_values_match(source, &probe) {
                if let Some(filename) = command.executable {
                    if phrase_ranges(source, label).count() == 1 {
                        let keyboard_transfer = command_label::keyboard_transfer_range(
                            source, &span,
                        )
                        .is_some_and(|phrase| {
                            !entries.iter().any(|entry| {
                                phrase_ranges(source, &entry.source_phrase).any(|matched| {
                                    matched.start < phrase.end && phrase.start < matched.end
                                })
                            })
                        });
                        localized_command = Some(ProgramCommand {
                            filename,
                            label: label.to_owned(),
                            keyboard_transfer,
                        });
                    }
                } else {
                    spans.push((span, label));
                }
            }
        }
    }
    make_mask(source, spans, localized_command, key_press)
}

fn make_mask(
    source: &str,
    mut spans: Vec<(Range<usize>, &str)>,
    localized_command: Option<ProgramCommand>,
    key_press: Option<key_press::KeyPress>,
) -> Option<MaskedTerm> {
    if spans.is_empty() && localized_command.is_none() && key_press.is_none() {
        return None;
    }
    spans.sort_unstable_by_key(|(span, _)| span.start);
    // Skip every numbered marker already present in the user's source.
    let mut markers = (0..)
        .map(|i: usize| format!("{{{i}}}"))
        .filter(|m| !source.contains(m.as_str()));
    let mut input = String::with_capacity(source.len());
    let mut cursor = 0;
    let mut replacements = Vec::with_capacity(spans.len());
    for (span, target) in spans {
        let marker = markers
            .next()
            .expect("finite source cannot occupy all markers");
        input.push_str(&source[cursor..span.start]);
        input.push_str(&marker);
        cursor = span.end;
        replacements.push(Replacement {
            marker,
            target: target.to_owned(),
            source_span: span,
        });
    }
    input.push_str(&source[cursor..]);
    Some(MaskedTerm {
        input,
        source: source.to_owned(),
        replacements,
        localized_command,
        key_press,
    })
}

#[cfg(test)]
fn prepare_row<'a>(
    block: &ScreenTextBlock,
    candidates: impl IntoIterator<Item = &'a GlossaryEntry>,
) -> CompactRow {
    prepare_row_for_pair(
        block,
        candidates,
        TranslationLanguage::Spanish,
        TranslationLanguage::Russian,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glossary::GlossaryStore;
    use rust_protocol::{
        GlossaryEntryDraft, GlossaryOrigin, PhysicalRect, SourceContext, TranslationLanguage,
    };

    pub(super) fn row(text: &str) -> ScreenTextBlock {
        ScreenTextBlock {
            block_id: "review".into(),
            source_text: text.into(),
            bounds: PhysicalRect {
                x: 1,
                y: 1,
                width: 90,
                height: 20,
            },
            quad: None,
            fragments: vec![],
            fragment_quads: vec![],
            confidence_milli: 990,
            ocr_readings_disagree: false,
        }
    }

    pub(super) fn draft(phrase: &str, approved: &str, document: &str) -> GlossaryEntryDraft {
        GlossaryEntryDraft {
            source_phrase: phrase.into(),
            approved_translation: approved.into(),
            source_language: TranslationLanguage::Spanish,
            target_language: TranslationLanguage::Russian,
            context: SourceContext {
                document_name: Some(document.into()),
                ..Default::default()
            },
            example: "Aunque el soft algo limitado.".into(),
            origin: GlossaryOrigin::Corrected,
        }
    }

    pub(super) fn completed(text: &str) -> TranslatedScreenBlock {
        TranslatedScreenBlock {
            block_id: "review".into(),
            translated_text: text.into(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        }
    }

    #[test]
    fn selection_restores_multiple_terms_without_touching_original_values() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let entries = [
            store.save(draft("el soft", "ПО", ""), 1).unwrap(),
            store.save(draft("memoria", "ОЗУ", ""), 2).unwrap(),
        ];
        let mask = mask_selection("el soft y memoria. el soft usa 25 MB. {0}", &entries).unwrap();
        assert_eq!(mask.input, "{1} y {2}. {3} usa 25 MB. {0}");
        assert_eq!(
            mask.restore_text("{1} и {2}. {3} использует 25 MB. {0}".into())
                .as_deref(),
            Some("ПО и ОЗУ. ПО использует 25 MB. {0}"),
        );
        assert!(
            mask.restore_text(mask.input.replace("{3}", "{2}"))
                .is_none()
        );
        assert!(
            mask.restore_text(mask.input.replace("25 MB", "52 MB"))
                .is_none()
        );
    }

    #[test]
    fn scoped_review_term_survives_two_legs_and_only_the_final_russian_is_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let entry = store
            .save(draft("el soft", "ПО", "GGBEE keyboard"), 1)
            .unwrap();
        let source = row(r#"Aunque el soft algo limitado. 25% en \Release."#);
        let lookup = |language, context: &SourceContext| {
            store.lookup(
                &source.source_text,
                TranslationLanguage::Spanish,
                language,
                context,
                9,
            )
        };
        let candidates = lookup(TranslationLanguage::Russian, &entry.context);
        let CompactRow::Masked(mask) = prepare_row(&source, &candidates) else {
            panic!("expected term")
        };
        let marker = mask.replacements[0].marker.as_str();
        let english = format!(
            r#"Although {} is somewhat limited. 25% in \Release."#,
            marker
        );
        let russian = format!(r#"Хотя возможности {} ограничены. 25% в \Release."#, marker);
        assert!(protected_values_match(&mask.input, &english));
        assert!(protected_values_match(&english, &russian));
        assert_eq!(
            mask.restore(completed(&russian)).translated_text,
            r#"Хотя возможности ПО ограничены. 25% в \Release."#
        );
        for damaged in [
            russian.replace(marker, ""),
            russian.replace("25%", "52%"),
            russian.replace(marker, &format!("{marker}то")),
            russian.replace(marker, &format!("{marker} {marker}")),
        ] {
            let bad = mask.restore(completed(&damaged));
            assert_eq!(bad.completion, BlockCompletion::Failed);
            assert!(bad.translated_text.is_empty());
        }
        for candidates in [
            lookup(TranslationLanguage::English, &entry.context),
            lookup(TranslationLanguage::Russian, &SourceContext::default()),
        ] {
            assert!(matches!(
                prepare_row(&source, &candidates),
                CompactRow::Plain
            ));
        }
    }

    #[test]
    fn software_abbreviation_keeps_predicate_in_neuter_when_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let entry = store.save(draft("el soft", "ПО", "keyboard"), 1).unwrap();
        let source = row("Aunque el soft algo limitado. 25%, 10%.");
        let CompactRow::Masked(mask) = prepare_row(&source, [&entry]) else {
            panic!("the approved abbreviation must survive both model legs");
        };
        for (model, expected) in [
            (
                "Хотя {0} и несколько ограничен. 25%, 10%.",
                "Хотя ПО и несколько ограничено. 25%, 10%.",
            ),
            (
                "Хотя {0} несколько ограничено. 25%, 10%.",
                "Хотя ПО несколько ограничено. 25%, 10%.",
            ),
            (
                "Из-за {0} ограничен доступ. 25%, 10%.",
                "Из-за ПО ограничен доступ. 25%, 10%.",
            ),
            (
                "Хотя возможности {0} ограничены. 25%, 10%.",
                "Хотя возможности ПО ограничены. 25%, 10%.",
            ),
        ] {
            let restored = mask.restore(completed(model));
            assert_eq!(restored.completion, BlockCompletion::Completed);
            assert_eq!(restored.translated_text, expected);
        }
    }

    #[test]
    fn compact_command_label_coexists_with_scoped_glossary_numbers_and_braces() {
        use TranslationLanguage::{English, Russian, Spanish};
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let entry = store.save(draft("el soft", "ПО", "keyboard"), 1).unwrap();
        let original = r#"Usar el soft {0} al 25%. Ejecutar "config.exe", asignar tecla y Download (bajar al teclado)."#;
        let block = row(original);
        let CompactRow::Masked(mask) = prepare_row_for_pair(&block, [&entry], Spanish, Russian)
        else {
            panic!()
        };
        assert_eq!(
            mask.input,
            r#"Usar {1} {0} al 25%. Ejecutar "config.exe", asignar tecla y Download (bajar al teclado)."#
        );
        let translated = r#"Используйте {1} {0} на 25%. Запустите "config.exe", назначьте клавишу и Скачать (скачать на клавиатуру)."#;
        assert_eq!(
            mask.restore(completed(translated)).translated_text,
            translated
                .replace("{1}", "ПО")
                .replace("Скачать", "Download")
        );
        for invalid in [
            translated.replace("{1}", ""),
            translated.replace("{1}", "{1} {1}"),
            translated.replace("{0}", "{9}"),
            translated.replace("25%", "52%"),
        ] {
            let row = mask.restore(completed(&invalid));
            assert_eq!(row.completion, BlockCompletion::Failed);
            assert!(row.translated_text.is_empty());
        }
        let ambiguous = translated.replace("скачать на клавиатуру", "вниз к клавиатуре");
        assert_eq!(
            mask.restore(completed(&ambiguous)).translated_text,
            ambiguous.replace("{1}", "ПО")
        );
        let plain = row(r#"Ejecutar "config.exe", asignar tecla y Download (bajar al teclado)."#);
        let CompactRow::Masked(unmarked) = prepare_row_for_pair(&plain, [], Spanish, Russian)
        else {
            panic!()
        };
        assert_eq!(unmarked.input, plain.source_text);
        assert!(matches!(
            prepare_row_for_pair(&block, [], Spanish, English),
            CompactRow::Plain
        ));
        assert!(matches!(
            prepare_row_for_pair(&block, [], English, Russian),
            CompactRow::Plain
        ));
        // An overlapping user entry takes priority even if its target cannot be
        // inserted by the limited model without knowing its grammatical form.
        let override_entry = store
            .save(draft("Download", "Скачать", "keyboard"), 2)
            .unwrap();
        assert!(matches!(
            prepare_row_for_pair(&block, [&override_entry], Spanish, Russian),
            CompactRow::Plain
        ));
    }

    #[test]
    fn keyboard_transfer_gloss_preserves_the_command_and_approved_wording() {
        let source = r#"25%. Ejecutar "layout.exe" en \Release, asignar tecla por tecla y Download (bajar al teclado)."#;
        let block = row(source);
        let CompactRow::Masked(mask) = prepare_row(&block, []) else {
            panic!("expected an unquoted program command")
        };
        let raw = r#"25%. Запустить "layout.exe" в \Release, назначить каждую клавишу и Скачать (скачать на клавиатуру)."#;
        let expected = raw.replace("Скачать (скачать", "Download (передать");
        for output in [raw.to_owned(), raw.replace("Скачать", "Download")] {
            assert_eq!(mask.restore(completed(&output)).translated_text, expected);
        }
        for output in [
            raw.replace("Скачать", "Backup"),
            raw.replace("скачать на", "загрузить с"),
            raw.replace(", назначить", ". Назначить"),
            raw.replace("25%.", "Download 25%."),
        ] {
            let result = mask.restore(completed(&output));
            assert!(!result.translated_text.contains("передать"), "{output}");
        }
        let changed = mask.restore(completed(&raw.replace("25%", "52%")));
        assert_eq!(changed.completion, BlockCompletion::Failed);
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let entry = store
            .save(
                draft("bajar al teclado", "выгрузить на устройство", "keyboard"),
                1,
            )
            .unwrap();
        let CompactRow::Masked(mask) = prepare_row(&block, [&entry]) else {
            panic!("the separately recognized command still needs restoration")
        };
        assert_eq!(
            mask.restore(completed(raw)).translated_text,
            raw.replace("Скачать", "Download")
        );
    }

    #[test]
    fn keyboard_transfer_gloss_requires_assignment_and_the_device_destination() {
        let raw = r#"Запустить "layout.exe", назначить каждую клавишу и Скачать (скачать на клавиатуру)."#;
        for source in [
            r#"Ejecutar "layout.exe", revisar el enlace y Download (bajar al teclado)."#,
            r#"Ejecutar "layout.exe", asignar tecla por tecla y Download (bajar al servidor)."#,
            r#"Ejecutar "layout.exe", asignar tecla por tecla y Download (bajar del teclado)."#,
            r#"Ejecutar "layout.exe". Asignar tecla por tecla y Download (bajar al teclado)."#,
        ] {
            if let CompactRow::Masked(mask) = prepare_row(&row(source), []) {
                assert!(
                    !mask
                        .restore(completed(raw))
                        .translated_text
                        .contains("передать"),
                    "{source}"
                );
            }
        }
    }

    #[test]
    fn approved_review_sentence_takes_precedence_over_the_enclosed_term() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let phrase = "Aunque el soft algo limitado.";
        let target = "Хотя возможности ПО несколько ограничены.";
        let term = store.save(draft("el soft", "ПО", "keyboard"), 1).unwrap();
        store.save(draft(phrase, target, "keyboard"), 2).unwrap();
        let block = row("Y más por este precio. Aunque el soft algo limitado. USB");
        let matches = store.ranked_matches(
            &block.source_text,
            TranslationLanguage::Spanish,
            TranslationLanguage::Russian,
            &term.context,
        );
        let CompactRow::Sentences(plan) = prepare_row(&block, matches) else {
            panic!()
        };
        let result = plan
            .translate(&block, |fragment| match fragment {
                "Y más por este precio." => {
                    let decoded = "И больше по этой цене.";
                    let repaired = crate::compact_spanish::repair_screen_translation(
                        fragment,
                        decoded,
                        TranslationLanguage::Spanish,
                        TranslationLanguage::Russian,
                        Some(&block.source_text),
                    );
                    Ok(completed(repaired.as_deref().unwrap_or(decoded)))
                }
                "USB" => Ok(completed("USB")),
                _ => panic!("unexpected model input {fragment}"),
            })
            .unwrap();
        assert_eq!(
            result.translated_text,
            format!("Особенно за такую цену. {target} USB")
        );
    }

    #[test]
    fn price_emphasis_uses_the_preceding_approved_sentence() {
        use TranslationLanguage::{Russian, Spanish};

        let directory = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(directory.path().join("glossary.json"));
        let fragment = "Y más por este precio.";
        let decoded = "И больше по этой цене.";
        for (preceding, approved, expected) in [
            ("Cuesta 25 euros.", "Цена 25 евро.", decoded),
            ("Me gusta.", "Мне нравится.", "Особенно за такую цену."),
        ] {
            let entry = store.save(draft(preceding, approved, "review"), 1).unwrap();
            let block = row(&format!("{preceding} {fragment}"));
            let CompactRow::Sentences(plan) = prepare_row(&block, [&entry]) else {
                panic!("the glossary must split the block at the approved sentence");
            };
            let result = plan
                .translate(&block, |text| {
                    assert_eq!(text, fragment);
                    let repaired = crate::compact_spanish::repair_screen_translation(
                        text,
                        decoded,
                        Spanish,
                        Russian,
                        Some(&block.source_text),
                    );
                    Ok(completed(repaired.as_deref().unwrap_or(decoded)))
                })
                .unwrap();
            assert_eq!(result.completion, BlockCompletion::Completed);
            assert_eq!(result.translated_text, format!("{approved} {expected}"));
        }
    }

    #[test]
    fn compact_term_survives_an_unrelated_ineligible_glossary_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let term = store.save(draft("el soft", "ПО", "keyboard"), 1).unwrap();
        let unrelated = store.save(draft("archivo", "файл", "keyboard"), 2).unwrap();
        let overlap = store
            .save(draft("soft", "программа", "keyboard"), 3)
            .unwrap();
        let source = row("Use el soft para abrir el archivo con 25%.");
        for candidates in [[&term, &unrelated], [&unrelated, &term]] {
            let CompactRow::Masked(mask) = prepare_row(&source, candidates) else {
                panic!("unrelated glossary entry suppressed the approved abbreviation");
            };
            assert_eq!(mask.input, "Use {0} para abrir el archivo con 25%.");
            assert_eq!(
                mask.restore(completed("Используйте {0}, чтобы открыть файл с 25%."))
                    .translated_text,
                "Используйте ПО, чтобы открыть файл с 25%."
            );
        }
        assert!(matches!(
            prepare_row(&source, [&term, &overlap]),
            CompactRow::Plain
        ));
    }

    #[test]
    fn screen_glossary_restores_each_disjoint_occurrence_and_rejects_lost_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let software = store.save(draft("el soft", "ПО", "keyboard"), 1).unwrap();
        let memory = store.save(draft("memoria", "ОЗУ", "keyboard"), 2).unwrap();
        let overlap = store
            .save(draft("soft", "программа", "keyboard"), 3)
            .unwrap();
        let block = row("Consulte el soft, memoria y el soft con {0} al 25%.");

        let CompactRow::Masked(mask) = prepare_row(&block, [&memory, &software]) else {
            panic!("disjoint glossary matches should not suppress each other");
        };
        assert_eq!(mask.input, "Consulte {1}, {2} y {3} con {0} al 25%.");
        assert_eq!(
            mask.restore(completed("Смотрите {1}, {2} и {3} с {0} при 25%."))
                .translated_text,
            "Смотрите ПО, ОЗУ и ПО с {0} при 25%."
        );
        for broken in [
            "Смотрите {1}, {2} с {0} при 25%.",
            "Смотрите {1}, {2}, {3} и {3} с {0} при 25%.",
            "Смотрите {1}, {2} и {3} с {0} при 50%.",
        ] {
            let rejected = mask.restore(completed(broken));
            assert_eq!(rejected.completion, BlockCompletion::Failed);
            assert!(rejected.translated_text.is_empty());
            assert_eq!(
                rejected.failure_message.as_deref(),
                Some("protected_values_changed")
            );
        }

        let CompactRow::Masked(mask) = prepare_row(&block, [&software, &memory, &overlap]) else {
            panic!("only the overlapping terms should be excluded");
        };
        assert_eq!(
            mask.input,
            "Consulte el soft, {1} y el soft con {0} al 25%."
        );
    }

    #[test]
    fn whole_block_checks_its_numbers_and_term_matching_skips_ambiguous_or_protected_text() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = GlossaryStore::empty(tmp.path().join("glossary.json"));
        let term = store.save(draft("soft", "ПО", "keyboard"), 1).unwrap();
        let CompactRow::Masked(mask) =
            prepare_row(&row("Use soft on {0}"), std::slice::from_ref(&term))
        else {
            panic!()
        };
        assert_eq!(mask.input, "Use {1} on {0}");
        assert_eq!(
            mask.restore(completed("Используйте {1} на {0}"))
                .translated_text,
            "Используйте ПО на {0}"
        );
        for text in ["Microsoft", "soft.exe", "Read /soft/setup", "Use {soft}"] {
            assert!(
                matches!(
                    prepare_row(&row(text), std::slice::from_ref(&term)),
                    CompactRow::Plain
                ),
                "{text}"
            );
        }
        let variable = store
            .save(draft("soft", "программа", "keyboard"), 2)
            .unwrap();
        assert!(matches!(
            prepare_row(&row("el soft limitado"), &[variable]),
            CompactRow::Plain
        ));
        let approved = store
            .save(draft("25% disponible", "Доступно 25%", "keyboard"), 3)
            .unwrap();
        let CompactRow::Fixed(complete) = prepare_row(&row("25% disponible"), &[approved]) else {
            panic!()
        };
        assert_eq!(complete.translated_text, "Доступно 25%");
        let bad = store
            .save(draft("25% disponible", "Доступно 50%", "keyboard"), 4)
            .unwrap();
        let CompactRow::Fixed(rejected) = prepare_row(&row("25% disponible"), &[bad]) else {
            panic!()
        };
        assert_eq!(rejected.completion, BlockCompletion::Failed);
        assert_eq!(
            rejected.failure_message.as_deref(),
            Some("protected_values_changed")
        );
    }
}
