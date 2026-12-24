//! The Words page: names and terms the user teaches the dictation.

use std::{cell::RefCell, rc::Rc};

use rust_app_core::dictation_words::{MAX_WORDS, normalized};
use rust_protocol::{DictationWord, FillerCleanup, SpeechWorkerCommand};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    AppState, SettingsWindow, WordRow, Workers,
    localization::{UiText, text},
    settings_document::save_settings,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordProblem {
    NoText,
    AlreadyListed,
    ListFull,
}

/// Puts a word into the list: at the top, or in place of the edited one.
fn place_word(
    words: &mut Vec<DictationWord>,
    editing: Option<usize>,
    word: DictationWord,
) -> Result<(), WordProblem> {
    let taken = words
        .iter()
        .enumerate()
        .any(|(index, known)| Some(index) != editing && known.written == word.written);
    if taken {
        return Err(WordProblem::AlreadyListed);
    }
    if let Some(known) = editing.and_then(|index| words.get_mut(index)) {
        *known = word;
        return Ok(());
    }
    if words.len() >= MAX_WORDS {
        return Err(WordProblem::ListFull);
    }
    words.insert(0, word);
    Ok(())
}

pub(crate) fn rows(words: &[DictationWord]) -> ModelRc<WordRow> {
    ModelRc::new(VecModel::from(
        words
            .iter()
            .map(|word| WordRow {
                written: word.written.as_str().into(),
                heard: word.heard.join(", ").into(),
            })
            .collect::<Vec<_>>(),
    ))
}

const fn cleanup_key(level: FillerCleanup) -> &'static str {
    match level {
        FillerCleanup::Off => "off",
        FillerCleanup::Sounds => "sounds",
        FillerCleanup::Phrases => "phrases",
    }
}

pub(crate) fn install(
    settings: &SettingsWindow,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    settings.set_word_rows(rows(&state.borrow().dictation_words));
    settings.set_filler_cleanup(cleanup_key(state.borrow().filler_cleanup).into());
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_filler_cleanup(move |value| {
            let level = match value.as_str() {
                "off" => FillerCleanup::Off,
                "phrases" => FillerCleanup::Phrases,
                _ => FillerCleanup::Sounds,
            };
            state.borrow_mut().filler_cleanup = level;
            if let Some(settings) = settings_weak.upgrade() {
                settings.set_filler_cleanup(cleanup_key(level).into());
            }
            let _ = save_settings(&state.borrow());
            // A worker that is restarting gets the choice again when it starts.
            let _ = workers
                .speech
                .send(&SpeechWorkerCommand::SetFillerCleanup { level });
        });
    }

    let commit = {
        let settings = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        move |editing: Option<usize>, written: &str, heard: &str| {
            let Some(settings) = settings.upgrade() else {
                return;
            };
            let placed = normalized(written, heard)
                .ok_or(WordProblem::NoText)
                .and_then(|word| {
                    place_word(&mut state.borrow_mut().dictation_words, editing, word)
                });
            if let Err(problem) = placed {
                let message = match problem {
                    WordProblem::NoText => UiText::WordNeedsText,
                    WordProblem::AlreadyListed => UiText::WordAlreadyListed,
                    WordProblem::ListFull => UiText::WordListFull,
                };
                settings.set_word_problem_row(
                    editing
                        .and_then(|index| i32::try_from(index).ok())
                        .unwrap_or(-1),
                );
                settings.set_word_problem(text(state.borrow().ui_locale, message).into());
                return;
            }
            if editing.is_none() {
                settings.set_word_draft_written("".into());
                settings.set_word_draft_heard("".into());
            }
            publish(&settings, &state, &workers);
        }
    };
    let add = commit.clone();
    settings.on_add_word(move |written, heard| add(None, &written, &heard));
    settings.on_save_word(move |index, written, heard| {
        if let Ok(index) = usize::try_from(index) {
            commit(Some(index), &written, &heard);
        }
    });

    let settings_weak = settings.as_weak();
    let state = Rc::clone(state);
    let workers = Rc::clone(workers);
    settings.on_remove_word(move |index| {
        let (Some(settings), Ok(index)) = (settings_weak.upgrade(), usize::try_from(index)) else {
            return;
        };
        if index < state.borrow().dictation_words.len() {
            state.borrow_mut().dictation_words.remove(index);
            publish(&settings, &state, &workers);
        }
    });
}

fn publish(settings: &SettingsWindow, state: &Rc<RefCell<AppState>>, workers: &Workers) {
    let words = state.borrow().dictation_words.clone();
    settings.set_word_problem("".into());
    settings.set_word_editing(-1);
    settings.set_word_rows(rows(&words));
    let _ = save_settings(&state.borrow());
    // A worker that is restarting gets the list again when it starts.
    let _ = workers
        .speech
        .send(&SpeechWorkerCommand::SetDictationWords { words });
}

#[cfg(test)]
mod tests {
    use rust_app_core::dictation_words::{MAX_WORDS, normalized};
    use rust_protocol::DictationWord;

    use super::{WordProblem, place_word};

    fn word(written: &str) -> DictationWord {
        normalized(written, "").expect("a word")
    }

    #[test]
    fn a_new_word_goes_first_and_an_edited_one_keeps_its_place() {
        let mut words = vec![word("Qwen"), word("Slint")];
        assert_eq!(place_word(&mut words, None, word("SayFlex")), Ok(()));
        assert_eq!(place_word(&mut words, Some(1), word("Qwen 3.5")), Ok(()));
        assert_eq!(words, [word("SayFlex"), word("Qwen 3.5"), word("Slint")]);
    }

    #[test]
    fn a_word_is_listed_once_and_the_list_has_an_end() {
        let mut words = vec![word("Qwen"), word("Slint")];
        assert_eq!(
            place_word(&mut words, None, word("Slint")),
            Err(WordProblem::AlreadyListed)
        );
        assert_eq!(place_word(&mut words, Some(1), word("Slint")), Ok(()));

        let mut full = (0..MAX_WORDS)
            .map(|index| word(&format!("word {index}")))
            .collect::<Vec<_>>();
        assert_eq!(
            place_word(&mut full, None, word("one more")),
            Err(WordProblem::ListFull)
        );
        assert_eq!(full.len(), MAX_WORDS);
    }
}
