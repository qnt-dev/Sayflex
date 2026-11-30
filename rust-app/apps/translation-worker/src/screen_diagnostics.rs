use rust_protocol::{BlockCompletion, RequestId, TranslatedScreenBlock};

use crate::DirectionError;

pub(super) fn direction_failure_diagnostic(request: RequestId, error: &DirectionError) -> String {
    let code = match error {
        DirectionError::PolicyLanguagesSame => "policy_languages_same",
        DirectionError::SourceAndTargetSame => "source_and_target_same",
    };
    format!("screen_translation request={request} stage=direction result=failed code={code}")
}

fn known_code(value: &str) -> Option<&'static str> {
    const CODES: &[&str] = &[
        "protected_values_changed",
        "operation_deadline",
        "empty_response",
        "empty_translation",
        "invalid_json_schema",
        "block_count_mismatch",
        "duplicate_block_id",
        "missing_block_id",
        "unexpected_block_id",
        "mixed_script_token",
        "invalid_source_word_reference",
        "internal",
        "backend_failure",
        "limit_reached",
    ];
    CODES.iter().copied().find(|code| *code == value)
}

fn failure_code(value: &str) -> &'static str {
    if let Some(inner) = value
        .strip_prefix("translation validation failed after 2 retries (initial=")
        .and_then(|v| v.strip_suffix(')'))
        && let Some((initial, retry)) = inner.split_once("; retry=")
        && known_code(initial).is_some()
    {
        return known_code(retry).unwrap_or("unknown");
    }
    let inner = [
        "translation validation failed (",
        "screen translation interrupted (",
    ]
    .into_iter()
    .find_map(|prefix| value.strip_prefix(prefix)?.strip_suffix(')'))
    .unwrap_or(value);
    known_code(inner).unwrap_or("unknown")
}

fn terminal_diagnostic(
    request: RequestId,
    ordinal: usize,
    row: &TranslatedScreenBlock,
) -> Option<String> {
    let (result, code) = match row.completion {
        BlockCompletion::Completed => return None,
        BlockCompletion::Failed => (
            "failed",
            failure_code(row.failure_message.as_deref().unwrap_or("")),
        ),
        BlockCompletion::LimitReached => ("limit_reached", "limit_reached"),
        BlockCompletion::Cancelled => ("cancelled", "cancelled"),
    };
    let block_id = row.block_id.diagnostic_id();
    Some(format!(
        "screen_translation request={request} stage=translation_result ordinal={ordinal} block_id={block_id} result={result} code={code}"
    ))
}

pub(super) fn log_terminal_failures(request: RequestId, blocks: &[TranslatedScreenBlock]) {
    for (index, row) in blocks.iter().enumerate() {
        if let Some(line) = terminal_diagnostic(request, index + 1, row) {
            eprintln!("{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direction_failures_have_only_typed_codes_and_the_request_id() {
        let request = RequestId::new();
        for (failure, code) in [
            (DirectionError::PolicyLanguagesSame, "policy_languages_same"),
            (
                DirectionError::SourceAndTargetSame,
                "source_and_target_same",
            ),
        ] {
            assert_eq!(
                direction_failure_diagnostic(request, &failure),
                format!(
                    "screen_translation request={request} stage=direction result=failed code={code}"
                )
            );
        }
    }

    #[test]
    fn terminal_row_diagnostics_use_only_known_causes_and_generated_ids() {
        let request = RequestId::new();
        let mut row = TranslatedScreenBlock {
            block_id: "screen-block-0003".into(),
            translated_text: "private response text".into(),
            completion: BlockCompletion::Failed,
            failure_message: None,
        };
        for (message, code) in [
            ("protected_values_changed", "protected_values_changed"),
            (
                "translation validation failed (protected_values_changed)",
                "protected_values_changed",
            ),
            ("operation_deadline", "operation_deadline"),
            (
                "translation validation failed after 2 retries (initial=empty_translation; retry=mixed_script_token)",
                "mixed_script_token",
            ),
            (
                "translation validation failed (private case protected_values_changed)",
                "unknown",
            ),
            (
                "translation validation failed after 2 retries (initial=private; retry=operation_deadline)",
                "unknown",
            ),
        ] {
            row.failure_message = Some(message.into());
            assert_eq!(
                terminal_diagnostic(request, 4, &row).unwrap(),
                format!(
                    "screen_translation request={request} stage=translation_result ordinal=4 block_id=screen-block-0003 result=failed code={code}"
                )
            );
        }
        row.block_id = format!("ocr-split-{request}").into();
        assert_eq!(row.block_id.diagnostic_id(), row.block_id.as_str());
        for id in [
            "confidential",
            "screen-block-12345",
            "ocr-split-private",
            "screen-block-0001\nsecret",
        ] {
            row.block_id = id.into();
            assert_eq!(row.block_id.diagnostic_id(), "external");
        }
        row.completion = BlockCompletion::LimitReached;
        assert!(
            terminal_diagnostic(request, 4, &row)
                .unwrap()
                .ends_with("ordinal=4 block_id=external result=limit_reached code=limit_reached")
        );
        row.completion = BlockCompletion::Completed;
        assert!(terminal_diagnostic(request, 4, &row).is_none());
    }
}
