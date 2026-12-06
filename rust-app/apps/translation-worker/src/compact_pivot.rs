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

/// These engines belong to this request. A screen request reuses each engine across its rows.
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

fn validate_leg(input: &str, output: &TranslationOutput) -> Result<()> {
    if output.text.trim().is_empty() {
        return Err(BlockContentError::Empty.into());
    }
    if output.protected_values_changed || !protected_values_match(input, &output.text) {
        return Err(BlockContentError::ProtectedValuesChanged.into());
    }
    Ok(())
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
    validate_leg(input, &first)?;
    check_active(deadline, is_current)?;
    let second = translate_leg(&first.text, english, target, deadline);
    check_active(deadline, is_current)?;
    let mut second = second?;
    validate_leg(&first.text, &second)?;
    if !protected_values_match(input, &second.text) {
        return Err(BlockContentError::ProtectedValuesChanged.into());
    }
    check_active(deadline, is_current)?;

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
    fn each_leg_rejects_changed_numbers_and_paths_before_their_output_can_escape() {
        for (intermediate, final_text, calls_expected) in [
            (r"Damage 16% in \Release", r"Урон 15% в \Release", 1),
            (r"Damage 15% in \release", r"Урон 15% в \Release", 1),
            (r"Damage 15% in \Release", r"Урон 16% в \Release", 2),
            (r"Damage 15% in \Release", r"Урон 15% в \release", 2),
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
                    Ok(output(
                        if src == Spanish {
                            intermediate
                        } else {
                            final_text
                        },
                        src,
                        dst,
                    ))
                },
            );
            assert!(matches!(
                result.err().unwrap().downcast_ref::<BlockContentError>(),
                Some(BlockContentError::ProtectedValuesChanged)
            ));
            assert_eq!(calls, calls_expected);
        }
    }

    #[test]
    fn checks_original_again_when_intermediate_terms_do_not_bind_percentages_to_roles() {
        let result = translate_via_english(
            PivotInput::Text("15% Damage, 10% Speed"),
            Spanish,
            Russian,
            deadline(),
            &|| true,
            |_, src, dst, _| {
                Ok(output(
                    if src == Spanish {
                        "15% A, 10% B"
                    } else {
                        "10% урона, 15% скорости"
                    },
                    src,
                    dst,
                ))
            },
        );
        assert!(matches!(
            result.err().unwrap().downcast_ref::<BlockContentError>(),
            Some(BlockContentError::ProtectedValuesChanged)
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
                        "Daño 7%" => Ok(output("Damage 8%", src, dst)),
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
