//! The dictation that was inserted last, and the window it went into.
//!
//! The rewrite shortcut works right after a dictation without a selection:
//! the input host finds the text it has just inserted and selects it itself.
//! The text stays in memory only and is replaced by the next dictation.

use std::sync::{Mutex, PoisonError};

use rust_protocol::TargetSnapshot;

struct LastInsertion {
    process_id: u32,
    window_handle: u64,
    text: String,
}

static LAST: Mutex<Option<LastInsertion>> = Mutex::new(None);

pub fn remember(target: TargetSnapshot, text: &str) {
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some(LastInsertion {
        process_id: target.process_id,
        window_handle: target.window_handle,
        text: text.to_owned(),
    });
}

/// A new dictation begins. Until its text arrives, no inserted text is the
/// last one: rewriting the one before it would change the wrong words.
pub fn forget() {
    LAST.lock().unwrap_or_else(PoisonError::into_inner).take();
}

pub fn in_window(target: TargetSnapshot) -> Option<String> {
    LAST.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .filter(|last| {
            last.process_id == target.process_id && last.window_handle == target.window_handle
        })
        .map(|last| last.text.clone())
}

#[cfg(test)]
mod tests {
    use rust_protocol::TargetSnapshot;

    #[test]
    fn the_last_dictation_belongs_to_its_window_until_a_new_one_begins() {
        let window = |window_handle| TargetSnapshot {
            process_id: 7,
            window_handle,
            ..TargetSnapshot::default()
        };
        super::remember(window(1), "first ");
        assert_eq!(super::in_window(window(1)).as_deref(), Some("first "));
        assert_eq!(super::in_window(window(2)), None);
        super::remember(window(2), "second ");
        assert_eq!(super::in_window(window(1)), None);
        super::forget();
        assert_eq!(super::in_window(window(2)), None);
    }
}
