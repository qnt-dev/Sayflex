use std::ops::Range;

use rust_protocol::TranslationLanguage;
use rust_translation_engine::compact_sentence_ranges;

const KEY_NAMES: &[&str] = &[
    "Enter",
    "Tab",
    "Esc",
    "Escape",
    "Shift",
    "Backspace",
    "Delete",
    "Home",
    "End",
    "Space",
    "Page Up",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Press,
    PressNamedKey,
    NotYet,
}

pub(super) struct KeyPress {
    pub(super) source_sentence: Range<usize>,
    index: usize,
    count: usize,
    key: &'static str,
    action: Action,
    punctuation: &'static str,
}

impl KeyPress {
    pub(super) fn recognize(text: &str, language: TranslationLanguage) -> Option<Self> {
        let may_match = match language {
            TranslationLanguage::English => {
                text.contains("Press ") || text.contains("Do not press ")
            }
            TranslationLanguage::Spanish => {
                text.contains("Pulsa ") || text.contains("Pulse ") || text.contains("No pulses ")
            }
            _ => false,
        };
        if !may_match {
            return None;
        }
        let spans = compact_sentence_ranges(text);
        let mut found = None;
        for (index, span) in spans.iter().enumerate() {
            let sentence = &text[span.clone()];
            let (body, punctuation) = if let Some(body) = sentence.strip_suffix('.') {
                (body, ".")
            } else if let Some(body) = sentence.strip_suffix('!') {
                (body, "!")
            } else {
                (sentence, "")
            };
            let Some((action, key)) = parse(body, language) else {
                continue;
            };
            if spans.len() == 1 && text.trim() != sentence {
                return None;
            }
            let before = &text[..span.start];
            if ['"', '`']
                .iter()
                .any(|&quote| before.matches(quote).count() % 2 != 0)
                || before.rfind('«') > before.rfind('»')
                || before.rfind('“') > before.rfind('”')
            {
                continue;
            }
            if found.is_some() {
                return None;
            }
            found = Some(Self {
                source_sentence: span.clone(),
                index,
                count: spans.len(),
                action,
                key,
                punctuation,
            });
        }
        found
    }

    pub(super) fn restore(&self, russian: &str) -> Option<String> {
        if self.count == 1 {
            // A single, fully parsed instruction determines all of its meaning,
            // even when the model split its output (e.g. "Вкл. Пресс-пресс.").
            let formulations: &[&str] = match self.action {
                Action::Press => &["Нажмите ", "Нажми ", "Нажмите клавишу ", "Нажми клавишу "],
                Action::PressNamedKey => &["Нажмите клавишу ", "Нажми клавишу "],
                Action::NotYet => &[
                    "Пока не нажимайте ",
                    "Пока не нажимай ",
                    "Ещё не нажимайте ",
                    "Ещё не нажимай ",
                ],
            };
            let model = russian.trim().trim_end_matches(['.', '!']);
            if formulations
                .iter()
                .any(|form| model.strip_prefix(*form) == Some(self.key))
            {
                return None;
            }
            return Some(format!(
                "{}{}{}",
                formulations[0], self.key, self.punctuation
            ));
        }
        // In prose, only change the name in a separately aligned press action.
        if self.action != Action::Press {
            return None;
        }
        let spans = compact_sentence_ranges(russian);
        if spans.len() != self.count {
            return None;
        }
        let span = &spans[self.index];
        let sentence = russian[span.clone()].strip_suffix(self.punctuation)?;
        let translated = sentence
            .strip_prefix("Нажмите ")
            .or_else(|| sentence.strip_prefix("Нажми "))?;
        if !matches!(
            (self.key, translated),
            ("Enter", "Войти")
                | ("Esc", "Эск")
                | ("Home", "Домой")
                | ("Page Up", "Страницу Вверх")
                | ("Delete", "Удалить")
        ) {
            return None;
        }
        let end = span.start + sentence.len();
        let mut result = russian.to_owned();
        result.replace_range(end - translated.len()..end, self.key);
        Some(result)
    }
}

fn parse(body: &str, language: TranslationLanguage) -> Option<(Action, &'static str)> {
    let (action, key) = match language {
        TranslationLanguage::English => {
            if let Some(key) = body
                .strip_prefix("Do not press ")
                .and_then(|key| key.strip_suffix(" yet"))
            {
                (Action::NotYet, key)
            } else if let Some(key) = body
                .strip_prefix("Press the ")
                .and_then(|key| key.strip_suffix(" key"))
            {
                (Action::PressNamedKey, key)
            } else {
                (Action::Press, body.strip_prefix("Press ")?)
            }
        }
        TranslationLanguage::Spanish => {
            if let Some(key) = body
                .strip_prefix("No pulses ")
                .and_then(|key| key.strip_suffix(" todavía"))
            {
                (Action::NotYet, key)
            } else {
                let key = body
                    .strip_prefix("Pulsa ")
                    .or_else(|| body.strip_prefix("Pulse "))?;
                match key.strip_prefix("la tecla ") {
                    Some(key) => (Action::PressNamedKey, key),
                    None => (Action::Press, key),
                }
            }
        }
        _ => return None,
    };
    Some((action, *KEY_NAMES.iter().find(|&&known| known == key)?))
}
