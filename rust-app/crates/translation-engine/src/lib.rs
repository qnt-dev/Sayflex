mod catalog;
mod compact_screen_lexicon;
mod engine;
mod firefox;
mod language_detection;
mod protected_values;
mod rewrite;

pub use catalog::{
    FirefoxDirectionDescriptor, TranslationBackendDescriptor, TranslationCatalog,
    TranslationCatalogError, TranslationPackDescriptor, TranslationPromptStyle,
};
pub use compact_screen_lexicon::compact_screen_appraisal_candidate;
pub use engine::{
    BlockTranslationOutput, RewriteRefused, TRANSLATION_OPERATION_TIMEOUT, TranslationCancelled,
    TranslationEngine, TranslationIncomplete, TranslationInputTooLong, TranslationOutput,
    TranslationTimedOut, compact_quoted_spans, translation_operation_timeout,
};
pub use firefox::{FragmentCompletion, compact_aligned_sentence_ranges, compact_sentence_ranges};
pub use language_detection::{
    detect_language, detect_language_with_policy, detect_screen_prose_language,
    latin_function_word_language, reliable_latin_language, same_script,
    screen_has_english_interface_labels, screen_text_already_in_target,
};
pub use protected_values::protected_values_match;
pub use rewrite::{rewrite_from_answer, rewrite_messages};
