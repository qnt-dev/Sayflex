//! Turns the transcript of a file into a readable text or into subtitles.

use rust_protocol::FileSegment;

/// A pause this long after a finished sentence starts a new paragraph.
const PARAGRAPH_PAUSE_MS: u64 = 2_000;
/// Two lines of 42 characters, the usual limit for one subtitle.
const SUBTITLE_CHARS: usize = 84;

#[must_use]
pub fn plain_text(segments: &[FileSegment]) -> String {
    let mut text = String::new();
    let mut previous_end = 0;
    for segment in segments {
        let part = segment.text.trim();
        if part.is_empty() {
            continue;
        }
        if !text.is_empty() {
            let new_paragraph = segment.start_ms >= previous_end + PARAGRAPH_PAUSE_MS
                && text.ends_with(['.', '!', '?', '…', '。', '！', '？']);
            text.push_str(if new_paragraph { "\n\n" } else { " " });
        }
        text.push_str(part);
        previous_end = segment.end_ms;
    }
    text
}

/// The SubRip format that video players and editors read.
#[must_use]
pub fn subtitles(segments: &[FileSegment]) -> String {
    let mut output = String::new();
    let mut number = 0;
    for segment in segments {
        let cues = cues(segment.text.trim());
        let total: usize = cues.iter().map(|cue| cue.chars().count()).sum();
        let duration = segment.end_ms.saturating_sub(segment.start_ms);
        let mut spoken = 0;
        for cue in cues {
            number += 1;
            let at = |chars: usize| segment.start_ms + duration * chars as u64 / total as u64;
            let start = at(spoken);
            spoken += cue.chars().count();
            output.push_str(&format!(
                "{number}\r\n{} --> {}\r\n{}\r\n\r\n",
                clock(start),
                clock(at(spoken)),
                two_lines(&cue)
            ));
        }
    }
    output
}

fn clock(milliseconds: u64) -> String {
    let seconds = milliseconds / 1_000;
    format!(
        "{:02}:{:02}:{:02},{:03}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60,
        milliseconds % 1_000
    )
}

/// Pieces of nearly equal length, cut between words. A text without spaces is
/// cut between characters.
fn cues(text: &str) -> Vec<String> {
    let length = text.chars().count();
    if length == 0 {
        return Vec::new();
    }
    let wanted = length.div_ceil(length.div_ceil(SUBTITLE_CHARS));
    let mut cues = Vec::new();
    let mut cue = String::new();
    for word in text.split_whitespace() {
        let mut word = word;
        let used = cue.chars().count();
        if used > 0 && used + 1 + word.chars().count() > wanted.max(SUBTITLE_CHARS / 2) {
            cues.push(std::mem::take(&mut cue));
        }
        while let Some((end, _)) = word.char_indices().nth(SUBTITLE_CHARS) {
            cues.push(word[..end].to_owned());
            word = &word[end..];
        }
        if !cue.is_empty() {
            cue.push(' ');
        }
        cue.push_str(word);
    }
    if !cue.is_empty() {
        cues.push(cue);
    }
    cues
}

fn two_lines(cue: &str) -> String {
    let length = cue.chars().count();
    if length <= SUBTITLE_CHARS / 2 {
        return cue.to_owned();
    }
    let middle = cue
        .char_indices()
        .nth(length / 2)
        .map_or(cue.len(), |(index, _)| index);
    let nearest = cue
        .match_indices(' ')
        .map(|(index, _)| index)
        .min_by_key(|index| index.abs_diff(middle));
    match nearest {
        Some(space) => format!("{}\r\n{}", &cue[..space], &cue[space + 1..]),
        None => cue.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use rust_protocol::FileSegment;

    use super::{SUBTITLE_CHARS, plain_text, subtitles};

    fn segment(start_ms: u64, end_ms: u64, text: &str) -> FileSegment {
        FileSegment {
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    #[test]
    fn a_long_pause_after_a_sentence_starts_a_paragraph() {
        assert_eq!(
            plain_text(&[
                segment(0, 1_000, " Первая фраза."),
                segment(1_200, 2_000, "Вторая"),
                segment(9_000, 9_500, "без паузы в предложении."),
                segment(9_600, 9_700, " "),
                segment(12_000, 13_000, "Новая мысль."),
            ]),
            "Первая фраза. Вторая без паузы в предложении.\n\nНовая мысль."
        );
        assert_eq!(plain_text(&[]), "");
    }

    #[test]
    fn subtitles_carry_their_times() {
        assert_eq!(
            subtitles(&[
                segment(0, 1_500, "One."),
                segment(3_661_002, 3_662_000, "Two.")
            ]),
            "1\r\n00:00:00,000 --> 00:00:01,500\r\nOne.\r\n\r\n\
2\r\n01:01:01,002 --> 01:01:02,000\r\nTwo.\r\n\r\n"
        );
    }

    #[test]
    fn a_long_segment_becomes_several_subtitles() {
        let text = "слово ".repeat(40);
        let result = subtitles(&[segment(0, 30_000, &text)]);
        let blocks: Vec<_> = result.trim().split("\r\n\r\n").collect();
        assert!(blocks.len() >= 3);
        for block in &blocks {
            let lines: Vec<_> = block.split("\r\n").skip(2).collect();
            assert!(lines.len() <= 2);
            assert!(lines.concat().chars().count() <= SUBTITLE_CHARS);
        }
        assert_eq!(result.matches("слово").count(), 40);
        assert!(result.contains("--> 00:00:30,000"));
        // Chinese has no spaces to cut at.
        let result = subtitles(&[segment(0, 30_000, &"字".repeat(200))]);
        assert_eq!(result.matches('字').count(), 200);
        assert_eq!(subtitles(&[segment(0, 10, "  ")]), "");
    }
}
