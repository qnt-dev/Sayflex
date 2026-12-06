//! Curated Compact screen terminology and guarded corrections of known model output.
//!
//! The lexicon is local data compiled into the worker. It is not sent to a provider.
use std::{
    collections::{BTreeMap, HashSet},
    ops::Range,
    sync::OnceLock,
};

use rust_protocol::TranslationLanguage;
use serde::Deserialize;

const BUILT_IN_LEXICON: &str = include_str!("../models/compact-screen-lexicon.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactScreenLexicon {
    repairs: Vec<Repair>,
    control_labels: Vec<ControlLabel>,
    percentage_roles: BTreeMap<PercentageRole, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Repair {
    id: String,
    #[serde(rename = "match")]
    scope: MatchScope,
    source_language: TranslationLanguage,
    target_language: TranslationLanguage,
    source: String,
    rejected: String,
    replacement: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MatchScope {
    WholeBlock,
    PercentageSuffix,
    UniqueFragment,
    WiredPart,
    AppraisalSentence,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlLabel {
    source_language: TranslationLanguage,
    target_language: TranslationLanguage,
    source: String,
    translation: String,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PercentageRole {
    Damage,
    DamageTaken,
    Armor,
    Speed,
    DebuffDuration,
    SpellAmplification,
}

fn parse_lexicon() -> Result<CompactScreenLexicon, String> {
    let lexicon: CompactScreenLexicon =
        serde_json::from_str(BUILT_IN_LEXICON).map_err(|error| error.to_string())?;
    let mut ids = HashSet::new();
    let mut rules = HashSet::new();
    for rule in &lexicon.repairs {
        if [&rule.id, &rule.source, &rule.rejected, &rule.replacement]
            .iter()
            .any(|value| value.trim().is_empty())
            || rule.source_language == rule.target_language
            || rule.rejected == rule.replacement
            || !ids.insert(&rule.id)
            || !rules.insert((
                rule.source_language,
                rule.target_language,
                rule.scope,
                &rule.source,
                &rule.rejected,
            ))
        {
            return Err(format!("invalid or duplicate repair {}", rule.id));
        }
    }
    let mut controls = HashSet::new();
    if lexicon.control_labels.iter().any(|label| {
        label.source.is_empty()
            || !label.source.bytes().all(|byte| byte.is_ascii_uppercase())
            || label.translation.trim().is_empty()
            || label.source_language == label.target_language
            || !controls.insert((label.source_language, label.target_language, &label.source))
    }) {
        return Err("invalid or duplicate control label".into());
    }
    let mut aliases = HashSet::new();
    if lexicon.percentage_roles.values().flatten().any(|label| {
        label.trim().is_empty() || label.to_lowercase() != *label || !aliases.insert(label)
    }) {
        return Err("invalid or duplicate percentage label".into());
    }
    Ok(lexicon)
}

fn lexicon() -> Option<&'static CompactScreenLexicon> {
    static LEXICON: OnceLock<Option<CompactScreenLexicon>> = OnceLock::new();
    LEXICON
        .get_or_init(|| match parse_lexicon() {
            Ok(lexicon) => Some(lexicon),
            Err(error) => {
                eprintln!("compact screen lexicon is unavailable: {error}");
                None
            }
        })
        .as_ref()
}

fn repairs(
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> impl Iterator<Item = &'static Repair> {
    lexicon()
        .into_iter()
        .flat_map(|data| &data.repairs)
        .filter(move |rule| rule.source_language == source && rule.target_language == target)
}

pub(crate) fn whole_block_or_percentage_edit(
    source_text: &str,
    decoded: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<(Range<usize>, &'static str)> {
    repairs(source, target).find_map(|rule| {
        let start = match rule.scope {
            MatchScope::WholeBlock
                if source_text == rule.source.as_str() && decoded == rule.rejected.as_str() =>
            {
                0
            }
            MatchScope::PercentageSuffix => {
                let amount = source_text.strip_suffix(rule.source.as_str())?;
                if decoded.strip_suffix(rule.rejected.as_str())? != amount
                    || !amount.ends_with('%')
                    || crate::protected_values::protected_value_spans(amount) != [(0, amount.len())]
                {
                    return None;
                }
                amount.len()
            }
            _ => return None,
        };
        Some((start..decoded.len(), rule.replacement.as_str()))
    })
}

pub(crate) fn fragment_edit(
    source_text: &str,
    decoded: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<(Range<usize>, &'static str)> {
    repairs(source, target)
        .filter(|rule| rule.scope == MatchScope::UniqueFragment)
        .find_map(|rule| {
            let source_range = unique_phrase(source_text, &rule.source)?;
            let target_range = unique_phrase(decoded, &rule.rejected)?;
            aligned_fragment(source_text, source_range, decoded, &target_range)
                .then_some((target_range, rule.replacement.as_str()))
        })
}

fn unique_match(text: &str, phrase: &str) -> Option<usize> {
    let mut matches = text.match_indices(phrase);
    let (start, _) = matches.next()?;
    matches.next().is_none().then_some(start)
}

fn unique_phrase(text: &str, phrase: &str) -> Option<Range<usize>> {
    let start = unique_match(text, phrase)?;
    let end = start + phrase.len();
    let word_character = |character: char| character.is_alphanumeric() || character == '_';
    if (phrase.starts_with(word_character) && text[..start].ends_with(word_character))
        || (phrase.ends_with(word_character) && text[end..].starts_with(word_character))
    {
        return None;
    }
    Some(start..end)
}

fn aligned_fragment(
    source: &str,
    source_range: Range<usize>,
    target: &str,
    target_range: &Range<usize>,
) -> bool {
    // A source rule may use earlier sentences as context. Its final
    // non-whitespace byte identifies the sentence whose output may change.
    let source_anchor = source_range.start
        + source[source_range.start..source_range.end]
            .trim_end()
            .len()
        - 1;
    let target_anchor = target_range.start
        + target[target_range.start..target_range.end]
            .trim_end()
            .len()
        - 1;
    crate::compact_aligned_sentence_ranges(source, target)
        .into_iter()
        .any(|(source_span, target_span)| {
            (source_span.start..source_span.end).contains(&source_anchor)
                && target_span.start <= target_range.start
                && target_anchor < target_span.end
                && crate::protected_values::protected_values_match(
                    &source[source_span],
                    &target[target_span],
                )
        })
}

pub(crate) fn wired_model_part(
    source_text: &str,
    decoded: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<&'static str> {
    repairs(source, target)
        .find(|rule| {
            rule.scope == MatchScope::WiredPart
                && source_text == rule.source.as_str()
                && decoded == rule.rejected.as_str()
        })
        .map(|rule| rule.replacement.as_str())
}

/// Returns a uniquely occurring attested appraisal and its corrected wording.
/// The caller checks sentence alignment, quotation and appraisal context.
pub fn compact_screen_appraisal_candidate(
    source_text: &str,
    decoded: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<(&'static str, &'static str, &'static str)> {
    repairs(source, target)
        .filter(|rule| rule.scope == MatchScope::AppraisalSentence)
        .find_map(|rule| {
            unique_match(source_text, &rule.source)?;
            unique_match(decoded, &rule.rejected)?;
            Some((
                rule.source.as_str(),
                rule.rejected.as_str(),
                rule.replacement.as_str(),
            ))
        })
}

pub(crate) fn control_label(
    source_text: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<&'static str> {
    lexicon()?
        .control_labels
        .iter()
        .find(|label| {
            label.source_language == source
                && label.target_language == target
                && label.source.as_str() == source_text
        })
        .map(|label| label.translation.as_str())
}

pub(crate) fn percentage_role(label: &str) -> Option<PercentageRole> {
    lexicon()?
        .percentage_roles
        .iter()
        .find_map(|(role, names)| {
            names
                .iter()
                .any(|name| label == name.as_str())
                .then_some(*role)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_lexicon_has_distinct_guards_and_numeric_roles() {
        let lexicon = parse_lexicon().expect("the embedded corrections are validated data");
        assert_eq!(lexicon.percentage_roles.len(), 6);
        assert!(
            lexicon
                .repairs
                .iter()
                .any(|rule| rule.scope == MatchScope::AppraisalSentence)
        );
        assert!(
            lexicon
                .repairs
                .iter()
                .any(|rule| rule.scope == MatchScope::UniqueFragment)
        );
    }
}
