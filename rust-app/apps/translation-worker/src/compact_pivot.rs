use std::time::Instant;

use anyhow::Result;
use rust_protocol::{
    BlockCompletion, ScreenTextBlock, TranslatedScreenBlock, TranslationBackendCapabilities,
    TranslationLanguage,
};
use rust_translation_engine::{
    BlockTranslationOutput, TranslationCancelled, TranslationEngine, TranslationIncomplete,
    TranslationInputTooLong, TranslationOutput, protected_values_match,
};

use super::block_translation::BlockContentError;

/// The two Compact engines on one route via English. Each leg loads on demand.
pub(super) struct CompactPivot {
    first: TranslationEngine,
    second: TranslationEngine,
    source: TranslationLanguage,
    target: TranslationLanguage,
}

#[derive(Debug, thiserror::Error)]
#[error("compact translation exceeded its operation deadline")]
pub(super) struct PivotDeadline;

#[derive(Clone, Copy)]
enum PivotInput<'a> {
    Text(&'a str),
    ScreenBlock(&'a str),
}

impl CompactPivot {
    pub(super) fn new(
        first: TranslationEngine,
        second: TranslationEngine,
        source: TranslationLanguage,
        target: TranslationLanguage,
    ) -> Self {
        Self {
            first,
            second,
            source,
            target,
        }
    }

    pub(super) fn matches(
        &self,
        source: TranslationLanguage,
        target: TranslationLanguage,
        first_id: &str,
        second_id: &str,
    ) -> bool {
        self.source == source
            && self.target == target
            && self.first.catalog_id() == first_id
            && self.second.catalog_id() == second_id
    }

    pub(super) fn uses_pack(&self, catalog_id: &str) -> bool {
        self.first.catalog_id() == catalog_id || self.second.catalog_id() == catalog_id
    }

    pub(super) fn has_resident_runtime(&self) -> bool {
        self.first.has_resident_runtime() || self.second.has_resident_runtime()
    }

    pub(super) fn translate(
        &mut self,
        text: &str,
        deadline: Instant,
        is_current: &impl Fn() -> bool,
    ) -> Result<TranslationOutput> {
        self.translate_input(PivotInput::Text(text), deadline, is_current)
    }

    fn translate_input(
        &mut self,
        input: PivotInput<'_>,
        deadline: Instant,
        is_current: &impl Fn() -> bool,
    ) -> Result<TranslationOutput> {
        translate_via_english(
            input,
            self.source,
            self.target,
            deadline,
            is_current,
            |input, src, dst, deadline| {
                let engine = if dst == TranslationLanguage::English {
                    &mut self.first
                } else {
                    &mut self.second
                };
                engine.translate_streaming_until(
                    input,
                    Some(src),
                    Some(dst),
                    deadline,
                    is_current,
                    |_, _| is_current(),
                )
            },
        )
    }

    pub(super) fn translate_blocks(
        &mut self,
        blocks: &[ScreenTextBlock],
        deadline: Instant,
        is_current: &impl Fn() -> bool,
        on_block: impl FnMut(&TranslatedScreenBlock) -> bool,
    ) -> Result<BlockTranslationOutput> {
        translate_screen_rows(
            blocks,
            self.source,
            self.target,
            deadline,
            is_current,
            on_block,
            |input| self.translate_input(PivotInput::ScreenBlock(input), deadline, is_current),
        )
    }
}

pub(super) fn check_active(deadline: Instant, is_current: &impl Fn() -> bool) -> Result<()> {
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    if Instant::now() >= deadline {
        return Err(PivotDeadline.into());
    }
    Ok(())
}

fn leg_changed_protected_values(input: &str, output: &TranslationOutput) -> Result<bool> {
    if output.text.trim().is_empty() {
        return Err(BlockContentError::Empty.into());
    }
    Ok(output.protected_values_changed || !protected_values_match(input, &output.text))
}

fn translate_via_english(
    content: PivotInput<'_>,
    source: TranslationLanguage,
    target: TranslationLanguage,
    deadline: Instant,
    is_current: &impl Fn() -> bool,
    mut translate_leg: impl FnMut(
        &str,
        TranslationLanguage,
        TranslationLanguage,
        Instant,
    ) -> Result<TranslationOutput>,
) -> Result<TranslationOutput> {
    let started = Instant::now();
    let english = TranslationLanguage::English;
    let input = match content {
        PivotInput::Text(text) | PivotInput::ScreenBlock(text) => text,
    };
    check_active(deadline, is_current)?;
    let first = translate_leg(input, source, english, deadline);
    // An engine may report cancellation when its continuation also watches the clock.
    // Distinguish a superseded request from an expired deadline before exposing the result.
    check_active(deadline, is_current)?;
    let first = first?;
    if leg_changed_protected_values(input, &first)? {
        return Err(BlockContentError::ProtectedValuesChanged.into());
    }
    check_active(deadline, is_current)?;
    let second = translate_leg(&first.text, english, target, deadline);
    if second.is_err() {
        check_active(deadline, is_current)?;
    }
    // A finished translation is worth more than its time limit.
    let mut second = second?;
    second.protected_values_changed = leg_changed_protected_values(&first.text, &second)?
        || !protected_values_match(input, &second.text);
    if second.protected_values_changed && matches!(content, PivotInput::ScreenBlock(_)) {
        return Err(BlockContentError::ProtectedValuesChanged.into());
    }
    if !is_current() {
        return Err(TranslationCancelled.into());
    }

    second.source_language = source;
    second.target_language = target;
    // Neither intermediate English nor unvalidated target tokens have been published.
    second.first_token_duration_ms = super::elapsed_ms(started);
    second.backend_request_count = first
        .backend_request_count
        .saturating_add(second.backend_request_count);
    second.chunk_count = first.chunk_count.saturating_add(second.chunk_count);
    second.tokenize_duration_ms = first
        .tokenize_duration_ms
        .saturating_add(second.tokenize_duration_ms);
    Ok(second)
}

fn translate_screen_rows(
    blocks: &[ScreenTextBlock],
    source: TranslationLanguage,
    target: TranslationLanguage,
    deadline: Instant,
    is_current: &impl Fn() -> bool,
    mut on_block: impl FnMut(&TranslatedScreenBlock) -> bool,
    mut translate: impl FnMut(&str) -> Result<TranslationOutput>,
) -> Result<BlockTranslationOutput> {
    let mut translated = Vec::with_capacity(blocks.len());
    for block in blocks {
        let result = check_active(deadline, is_current).and_then(|()| {
            if rust_app_core::text_values::is_numeric_only_text(&block.source_text) {
                Ok(block.source_text.clone())
            } else {
                translate(&block.source_text).map(|output| output.text)
            }
        });
        let (text, completion, failure_message) = match result {
            Ok(text) => (text, BlockCompletion::Completed, None),
            Err(error) if error.is::<TranslationCancelled>() => return Err(error),
            Err(error)
                if error.is::<TranslationIncomplete>() || error.is::<TranslationInputTooLong>() =>
            {
                (
                    String::new(),
                    BlockCompletion::LimitReached,
                    Some("limit_reached".into()),
                )
            }
            Err(error) => {
                let code = if let Some(content) = error.downcast_ref::<BlockContentError>() {
                    content.code()
                } else if error.is::<PivotDeadline>() {
                    "operation_deadline"
                } else {
                    "internal"
                };
                (String::new(), BlockCompletion::Failed, Some(code.into()))
            }
        };
        let row = TranslatedScreenBlock {
            block_id: block.block_id.clone(),
            translated_text: text,
            completion,
            failure_message,
        };
        if !is_current() || (completion == BlockCompletion::Completed && !on_block(&row)) {
            return Err(TranslationCancelled.into());
        }
        translated.push(row);
    }
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    Ok(BlockTranslationOutput {
        blocks: translated,
        source_language: source,
        target_language: target,
        capabilities: TranslationBackendCapabilities::limited(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use TranslationLanguage::{English, Russian, Spanish};
    use rust_protocol::PhysicalRect;
    use std::{cell::Cell, time::Duration};

    fn output(
        text: &str,
        source: TranslationLanguage,
        target: TranslationLanguage,
    ) -> TranslationOutput {
        TranslationOutput {
            text: text.into(),
            source_language: source,
            target_language: target,
            first_token_duration_ms: 3,
            tokenize_duration_ms: 2,
            backend_request_count: 1,
            chunk_count: 1,
            protected_values_changed: false,
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn validated_spanish_english_russian_route_keeps_one_deadline_and_counts_both_legs() {
        let end = deadline();
        let mut calls = Vec::new();
        let result = translate_via_english(
            PivotInput::Text("Daño 15%"),
            Spanish,
            Russian,
            end,
            &|| true,
            |text, src, dst, budget| {
                calls.push((text.to_owned(), src, dst, budget));
                Ok(output(
                    if src == Spanish {
                        "Damage 15%"
                    } else {
                        "Урон 15%"
                    },
                    src,
                    dst,
                ))
            },
        )
        .unwrap();
        assert_eq!(
            calls,
            vec![
                ("Daño 15%".into(), Spanish, English, end),
                ("Damage 15%".into(), English, Russian, end)
            ]
        );
        assert_eq!(
            (result.source_language, result.target_language),
            (Spanish, Russian)
        );
        assert_eq!(result.text, "Урон 15%");
        assert!(!result.protected_values_changed);
        assert_eq!(result.chunk_count, 2);
        assert_eq!(result.backend_request_count, 2);
        assert_eq!(result.tokenize_duration_ms, 4);
    }

    #[test]
    fn glossary_placeholder_must_survive_both_legs_before_russian_substitution() {
        for (en, ru, expected_calls, accepted) in [
            ("Although {0} is limited", "Хотя {0} ограничено", 2, true),
            ("Although it is limited", "Хотя {0} ограничено", 1, false),
            ("Although {0} is limited", "Хотя это ограничено", 2, false),
            (
                "Although {0} is limited",
                "Хотя {0} и {0} ограничены",
                2,
                false,
            ),
        ] {
            let mut calls = 0;
            let result = translate_via_english(
                PivotInput::ScreenBlock("Aunque {0} algo limitado"),
                Spanish,
                Russian,
                deadline(),
                &|| true,
                |_, from, to, _| {
                    calls += 1;
                    Ok(output(if from == Spanish { en } else { ru }, from, to))
                },
            );
            assert_eq!(calls, expected_calls);
            assert_eq!(result.is_ok(), accepted);
            if let Err(error) = result {
                assert!(matches!(
                    error.downcast_ref::<BlockContentError>(),
                    Some(BlockContentError::ProtectedValuesChanged)
                ));
            }
        }
    }

    #[test]
    fn the_first_leg_rejects_changed_values_before_starting_the_second_leg() {
        for (intermediate, backend_warning) in [
            (r"Damage 16% in \Release", false),
            (r"Damage 15% in \release", false),
            (r"Damage 15% in \Release", true),
        ] {
            let mut calls = 0;
            let result = translate_via_english(
                PivotInput::Text(r"Daño 15% en \Release"),
                Spanish,
                Russian,
                deadline(),
                &|| true,
                |_, src, dst, _| {
                    calls += 1;
                    assert_eq!((src, dst), (Spanish, English));
                    let mut leg = output(intermediate, src, dst);
                    leg.protected_values_changed = backend_warning;
                    Ok(leg)
                },
            );
            assert!(matches!(
                result.err().unwrap().downcast_ref::<BlockContentError>(),
                Some(BlockContentError::ProtectedValuesChanged)
            ));
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn a_final_leg_value_mismatch_requires_text_review_and_rejects_screen_rows() {
        let original = r"Daño 15% en \Release";
        for (final_text, backend_warning) in [
            (r"Урон 16% в \Release", false),
            (r"Урон 15% в \release", false),
            (r"Урон 15% в \Release", true),
        ] {
            for input in [
                PivotInput::Text(original),
                PivotInput::ScreenBlock(original),
            ] {
                let result = translate_via_english(
                    input,
                    Spanish,
                    Russian,
                    deadline(),
                    &|| true,
                    |_, src, dst, _| {
                        if src == Spanish {
                            Ok(output(r"Damage 15% in \Release", src, dst))
                        } else {
                            let mut leg = output(final_text, src, dst);
                            leg.protected_values_changed = backend_warning;
                            Ok(leg)
                        }
                    },
                );
                match input {
                    PivotInput::Text(_) => {
                        let result = result.unwrap();
                        assert_eq!(result.text, final_text);
                        assert_eq!(
                            (result.source_language, result.target_language),
                            (Spanish, Russian)
                        );
                        assert!(result.protected_values_changed);
                    }
                    PivotInput::ScreenBlock(_) => assert!(matches!(
                        result.err().unwrap().downcast_ref::<BlockContentError>(),
                        Some(BlockContentError::ProtectedValuesChanged)
                    )),
                }
            }
        }
    }

    #[test]
    fn checks_original_again_when_intermediate_terms_do_not_bind_percentages_to_roles() {
        let original = "15% Damage, 10% Speed";
        let intermediate = "15% A, 10% B";
        let final_text = "10% урона, 15% скорости";
        assert!(protected_values_match(original, intermediate));
        assert!(protected_values_match(intermediate, final_text));
        assert!(!protected_values_match(original, final_text));

        for input in [
            PivotInput::Text(original),
            PivotInput::ScreenBlock(original),
        ] {
            let result = translate_via_english(
                input,
                Spanish,
                Russian,
                deadline(),
                &|| true,
                |_, src, dst, _| {
                    let text = if src == Spanish {
                        intermediate
                    } else {
                        final_text
                    };
                    Ok(output(text, src, dst))
                },
            );
            match input {
                PivotInput::Text(_) => {
                    let result = result.unwrap();
                    assert_eq!(result.text, final_text);
                    assert!(result.protected_values_changed);
                }
                PivotInput::ScreenBlock(_) => assert!(matches!(
                    result.err().unwrap().downcast_ref::<BlockContentError>(),
                    Some(BlockContentError::ProtectedValuesChanged)
                )),
            }
        }
    }

    #[test]
    fn an_empty_final_leg_is_rejected_for_text() {
        let result = translate_via_english(
            PivotInput::Text("Daño 15%"),
            Spanish,
            Russian,
            deadline(),
            &|| true,
            |_, src, dst, _| {
                Ok(output(
                    if src == Spanish { "Damage 15%" } else { " " },
                    src,
                    dst,
                ))
            },
        );
        assert!(matches!(
            result.err().unwrap().downcast_ref::<BlockContentError>(),
            Some(BlockContentError::Empty)
        ));
    }

    #[test]
    fn cancellation_between_legs_and_an_expired_budget_do_not_start_another_model() {
        let current = Cell::new(true);
        let mut calls = 0;
        let result = translate_via_english(
            PivotInput::Text("Hola"),
            Spanish,
            Russian,
            deadline(),
            &|| current.get(),
            |_, src, dst, _| {
                calls += 1;
                current.set(false);
                Ok(output("Hello", src, dst))
            },
        );
        assert!(result.err().unwrap().is::<TranslationCancelled>());
        assert_eq!(calls, 1);
        let result = translate_via_english(
            PivotInput::Text("Hola"),
            Spanish,
            Russian,
            Instant::now(),
            &|| true,
            |_, _, _, _| panic!("an expired request cannot open a model"),
        );
        assert!(result.err().unwrap().is::<PivotDeadline>());
    }

    #[test]
    fn a_finished_translation_outlives_the_deadline_but_not_a_cancellation() {
        for cancelled in [false, true] {
            let end = Instant::now() + Duration::from_millis(200);
            let current = Cell::new(true);
            let result = translate_via_english(
                PivotInput::Text("Hola"),
                Spanish,
                Russian,
                end,
                &|| current.get(),
                |_, src, dst, _| {
                    if dst == Russian {
                        while Instant::now() < end {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        current.set(!cancelled);
                    }
                    Ok(output("Hello", src, dst))
                },
            );
            match result {
                Ok(output) => assert!(!cancelled && output.text == "Hello"),
                Err(error) => assert!(cancelled && error.is::<TranslationCancelled>()),
            }
        }
    }

    fn block(id: &str, text: &str) -> ScreenTextBlock {
        ScreenTextBlock {
            block_id: id.into(),
            source_text: text.into(),
            bounds: PhysicalRect {
                x: 0,
                y: 0,
                width: 50,
                height: 10,
            },
            quad: None,
            fragments: Vec::new(),
            fragment_quads: Vec::new(),
            confidence_milli: 900,
            ocr_readings_disagree: false,
        }
    }

    #[test]
    fn expired_screen_budget_marks_all_remaining_ids_without_publishing_or_translating() {
        let blocks = [block("first", "Hola"), block("second", "Adiós")];
        let result = translate_screen_rows(
            &blocks,
            Spanish,
            Russian,
            Instant::now(),
            &|| true,
            |_| panic!("an expired row cannot be published"),
            |_| panic!("an expired row cannot start a model"),
        )
        .unwrap();
        assert_eq!(result.blocks.len(), blocks.len());
        for (translated, original) in result.blocks.iter().zip(&blocks) {
            assert_eq!(translated.block_id, original.block_id);
            assert_eq!(translated.completion, BlockCompletion::Failed);
            assert_eq!(
                translated.failure_message.as_deref(),
                Some("operation_deadline")
            );
            assert!(translated.translated_text.is_empty());
        }
    }

    #[test]
    fn screen_publishes_only_valid_final_rows_and_continues_after_a_bad_or_truncated_row() {
        let blocks = [
            block("bad", "Daño 7%"),
            block("limit", "Largo"),
            block("expanded", "Ampliado"),
            block("ok", "Hola"),
            block("number", "15%"),
        ];
        let end = deadline();
        let mut published = Vec::new();
        let result = translate_screen_rows(
            &blocks,
            Spanish,
            Russian,
            end,
            &|| true,
            |row| {
                published.push(row.translated_text.clone());
                true
            },
            |text| {
                translate_via_english(
                    PivotInput::ScreenBlock(text),
                    Spanish,
                    Russian,
                    end,
                    &|| true,
                    |text, src, dst, _| match text {
                        "Daño 7%" => Ok(output("Damage 7%", src, dst)),
                        "Damage 7%" => Ok(output("Урон 8%", src, dst)),
                        "Largo" => Err(TranslationIncomplete.into()),
                        "Ampliado" => Ok(output("Expanded", src, dst)),
                        "Expanded" => Err(TranslationInputTooLong.into()),
                        "Hola" => Ok(output("Hello", src, dst)),
                        "Hello" => Ok(output("Привет", src, dst)),
                        _ => panic!("unexpected model input {text}"),
                    },
                )
            },
        )
        .unwrap();
        assert_eq!(published, ["Привет", "15%"]);
        assert_eq!(result.blocks[0].completion, BlockCompletion::Failed);
        assert_eq!(
            result.blocks[0].failure_message.as_deref(),
            Some("protected_values_changed")
        );
        assert_eq!(result.blocks[1].completion, BlockCompletion::LimitReached);
        assert_eq!(result.blocks[2].completion, BlockCompletion::LimitReached);
        assert!(
            result.blocks[..3]
                .iter()
                .all(|b| b.translated_text.is_empty())
        );
        assert_eq!(result.blocks[3].block_id.as_str(), "ok");
        assert_eq!(
            (result.source_language, result.target_language),
            (Spanish, Russian)
        );
        assert_eq!(
            result.capabilities,
            TranslationBackendCapabilities::limited()
        );
    }
}
